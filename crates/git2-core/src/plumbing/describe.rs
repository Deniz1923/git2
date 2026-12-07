//! Native `git2 describe` without spawning `git`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;

use crate::object::{Commit, GitOid, ObjectKind, Tag};
use crate::options::long_option;
use crate::recovery::RefStorage;
use crate::refs;
use crate::reftable;
use crate::repository::LocalRepository;
use crate::shallow;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

/// Options controlling [`describe_commit`].
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct DescribeOptions {
    pub(crate) tags: bool,
    pub(crate) all: bool,
    pub(crate) long: bool,
    pub(crate) always: bool,
    pub(crate) exact_match: bool,
    pub(crate) first_parent: bool,
    pub(crate) contains: bool,
    pub(crate) abbrev: Option<usize>,
    pub(crate) match_globs: Vec<String>,
    pub(crate) exclude_globs: Vec<String>,
}

/// Run `git2 describe` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut opts = DescribeOptions::default();
    let mut dirty_mark: Option<String> = None;
    let mut broken_mark: Option<String> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 describe [<options>] [<commit-ish>...]")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--tags") {
                opts.tags = true;
            } else if long_option(arg, "--all") {
                opts.all = true;
            } else if long_option(arg, "--long") {
                opts.long = true;
            } else if long_option(arg, "--always") {
                opts.always = true;
            } else if long_option(arg, "--exact-match") {
                opts.exact_match = true;
            } else if long_option(arg, "--first-parent") {
                opts.first_parent = true;
            } else if long_option(arg, "--contains") {
                opts.contains = true;
            } else if bytes == b"--dirty" {
                dirty_mark = Some("-dirty".to_owned());
            } else if let Some(rest) = bytes.strip_prefix(b"--dirty=") {
                dirty_mark = Some(String::from_utf8_lossy(rest).into_owned());
            } else if bytes == b"--broken" {
                broken_mark = Some("-broken".to_owned());
            } else if let Some(rest) = bytes.strip_prefix(b"--broken=") {
                broken_mark = Some(String::from_utf8_lossy(rest).into_owned());
            } else if bytes == b"--abbrev" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(129);
                };
                opts.abbrev = Some(next.to_string_lossy().parse::<usize>().map_err(|_| {
                    Error::UnsupportedRepository("invalid --abbrev value".to_owned())
                })?);
                i += 1;
            } else if let Some(rest) = bytes.strip_prefix(b"--abbrev=") {
                opts.abbrev = Some(
                    std::str::from_utf8(rest)
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or_else(|| {
                            Error::UnsupportedRepository("invalid --abbrev value".to_owned())
                        })?,
                );
            } else if bytes == b"--match" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(129);
                };
                opts.match_globs.push(next.to_string_lossy().into_owned());
                i += 1;
            } else if let Some(rest) = bytes.strip_prefix(b"--match=") {
                opts.match_globs
                    .push(String::from_utf8_lossy(rest).into_owned());
            } else if bytes == b"--exclude" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(129);
                };
                opts.exclude_globs.push(next.to_string_lossy().into_owned());
                i += 1;
            } else if let Some(rest) = bytes.strip_prefix(b"--exclude=") {
                opts.exclude_globs
                    .push(String::from_utf8_lossy(rest).into_owned());
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(
                    err,
                    "error: unknown option `{}`\nusage: git2 describe [<options>] [<commit-ish>...]",
                    arg.to_string_lossy()
                )?;
                return Ok(129);
            }
            i += 1;
            continue;
        }
        targets.push(String::from_utf8_lossy(bytes).into_owned());
        i += 1;
    }

    let repo = LocalRepository::discover(cwd)?;
    let use_dirty = targets.is_empty();
    if targets.is_empty() {
        targets.push("HEAD".to_owned());
    }

    let mut out = std::io::stdout().lock();
    for spec in &targets {
        let oid = match refs::resolve_revision_oid(&repo, spec, true) {
            Ok(oid) => oid,
            Err(e) => {
                if use_dirty && let Some(mark) = &broken_mark {
                    let head = repo.logical_head_bytes()?;
                    let hex = String::from_utf8_lossy(&head).trim().to_owned();
                    let abbrev = opts
                        .abbrev
                        .unwrap_or_else(|| super::rev_parse::configured_abbrev_len(&repo));
                    let short = &hex[..hex.len().min(abbrev)];
                    writeln!(out, "{short}{mark}")?;
                    continue;
                }
                return Err(e);
            }
        };

        let Some(mut rendered) = describe_commit(&repo, oid, &opts)? else {
            let mut err = std::io::stderr().lock();
            writeln!(err, "fatal: No names found, cannot describe anything.")?;
            return Ok(128);
        };

        if use_dirty && (dirty_mark.is_some() || broken_mark.is_some()) {
            let dirty = match repo.status() {
                Ok(report) => !report.is_clean(),
                Err(_) if broken_mark.is_some() => {
                    rendered.push_str(broken_mark.as_deref().unwrap_or("-broken"));
                    writeln!(out, "{rendered}")?;
                    continue;
                }
                Err(e) => return Err(e),
            };
            if dirty && let Some(mark) = &dirty_mark {
                rendered.push_str(mark);
            }
        }

        writeln!(out, "{rendered}")?;
    }
    Ok(0)
}

#[derive(Debug, Clone)]
struct CandidateRef {
    name: String,
    priority: u8, // 2 = annotated tag, 1 = lightweight tag, 0 = other ref
}

/// Describe `target_oid` using tags/refs in `repo`.
pub(crate) fn describe_commit(
    repo: &LocalRepository,
    target_oid: GitOid,
    opts: &DescribeOptions,
) -> Result<Option<String>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), repo.object_format())?;
    let abbrev = opts
        .abbrev
        .unwrap_or_else(|| super::rev_parse::configured_abbrev_len(repo));

    let refs_map = collect_candidate_refs(repo, &mut reader, opts)?;

    if opts.contains {
        return Ok(describe_contains(
            &mut reader,
            &shallow_set,
            target_oid,
            &refs_map,
        ));
    }

    // BFS from `target_oid` tracking nearest commit-distance to any candidate tag.
    let mut visited: BTreeMap<GitOid, usize> = BTreeMap::new();
    let mut queue: VecDeque<(GitOid, usize)> = VecDeque::new();
    visited.insert(target_oid, 0);
    queue.push_back((target_oid, 0));

    let mut best: Option<(usize, u8, String)> = None;
    let mut total_depth_visited = 0_usize;

    while let Some((oid, dist)) = queue.pop_front() {
        if let Some(best_tuple) = &best
            && dist > best_tuple.0
        {
            break;
        }
        if let Some(cand) = refs_map.get(&oid) {
            let replace = match &best {
                None => true,
                Some((b_dist, b_prio, b_name)) => {
                    dist < *b_dist
                        || (dist == *b_dist
                            && (cand.priority > *b_prio
                                || (cand.priority == *b_prio && cand.name < *b_name)))
                }
            };
            if replace {
                best = Some((dist, cand.priority, cand.name.clone()));
            }
        }
        if opts.exact_match && dist == 0 {
            break;
        }
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        let parents = shallow::effective_parents(oid, &commit, &shallow_set);
        let parent_iter: &[GitOid] = if opts.first_parent && !parents.is_empty() {
            &parents[..1]
        } else {
            parents
        };
        for &p in parent_iter {
            if let std::collections::btree_map::Entry::Vacant(e) = visited.entry(p) {
                e.insert(dist + 1);
                queue.push_back((p, dist + 1));
            }
        }
        total_depth_visited += 1;
        if total_depth_visited > 500_000 {
            break;
        }
    }

    let Some((_dist, _prio, tag_name)) = best else {
        if opts.always {
            return Ok(Some(reader.unique_prefix(target_oid, abbrev)));
        }
        return Ok(None);
    };

    // Exact match?
    let tag_commit = refs_map
        .iter()
        .find(|(_, c)| c.name == tag_name)
        .map_or(target_oid, |(&oid, _)| oid);

    if tag_commit == target_oid && !opts.long {
        return Ok(Some(tag_name));
    }
    if opts.exact_match && tag_commit != target_oid {
        return Ok(None);
    }

    // Count exact commits in `tag_commit..target_oid` matching Git's `git rev-list --count tag..target`.
    let count = if tag_commit == target_oid {
        0
    } else {
        count_commits_since(
            &mut reader,
            &shallow_set,
            target_oid,
            tag_commit,
            opts.first_parent,
        )?
    };
    if abbrev == 0 && !opts.long {
        return Ok(Some(tag_name));
    }
    let short_hex = if abbrev == 0 {
        String::new()
    } else {
        reader.unique_prefix(target_oid, abbrev)
    };
    Ok(Some(format!("{tag_name}-{count}-g{short_hex}")))
}

fn describe_contains(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    target_oid: GitOid,
    refs_map: &BTreeMap<GitOid, CandidateRef>,
) -> Option<String> {
    // Check direct match first, then walk from each candidate ref down to target_oid.
    if let Some(c) = refs_map.get(&target_oid) {
        return Some(c.name.clone());
    }
    let mut best: Option<(usize, String)> = None;
    for (&tip, cand) in refs_map {
        let mut queue = VecDeque::new();
        let mut seen = BTreeSet::new();
        queue.push_back((tip, 0_usize));
        seen.insert(tip);
        while let Some((cur, depth)) = queue.pop_front() {
            if cur == target_oid {
                let replace = best
                    .as_ref()
                    .is_none_or(|(bd, bn)| depth < *bd || (depth == *bd && cand.name < *bn));
                if replace {
                    best = Some((depth, format!("{}~{depth}", cand.name)));
                }
                break;
            }
            if let Ok(raw) = reader.read_expected(cur, ObjectKind::Commit)
                && let Ok(commit) = Commit::parse(&raw)
            {
                for &p in shallow::effective_parents(cur, &commit, shallow_set) {
                    if seen.insert(p) {
                        queue.push_back((p, depth + 1));
                    }
                }
            }
        }
    }
    best.map(|(_, s)| s)
}

fn count_commits_since(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    target: GitOid,
    exclude: GitOid,
    first_parent: bool,
) -> Result<usize> {
    let mut excluded = BTreeSet::new();
    let mut ex_stack = vec![exclude];
    while let Some(cur) = ex_stack.pop() {
        if !excluded.insert(cur) {
            continue;
        }
        let raw = reader.read_expected(cur, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        for &p in shallow::effective_parents(cur, &commit, shallow_set) {
            ex_stack.push(p);
        }
    }

    let mut seen = BTreeSet::new();
    let mut stack = vec![target];
    while let Some(cur) = stack.pop() {
        if excluded.contains(&cur) || !seen.insert(cur) {
            continue;
        }
        let raw = reader.read_expected(cur, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        let parents = shallow::effective_parents(cur, &commit, shallow_set);
        let slice = if first_parent && !parents.is_empty() {
            &parents[..1]
        } else {
            parents
        };
        for &p in slice {
            stack.push(p);
        }
    }
    Ok(seen.len())
}

fn collect_candidate_refs(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    opts: &DescribeOptions,
) -> Result<BTreeMap<GitOid, CandidateRef>> {
    let mut raw_refs: Vec<(BString, GitOid)> = Vec::new();
    let prefix = if opts.all {
        b"refs/".as_slice()
    } else {
        b"refs/tags/".as_slice()
    };

    match repo.ref_storage() {
        RefStorage::Files => {
            let refs_map = refs::read_refs_with_prefix(repo, prefix)?;
            for (short, oid) in refs_map {
                let mut full = prefix.to_vec();
                full.extend_from_slice(short.as_slice());
                raw_refs.push((BString::from(full), oid));
            }
        }
        RefStorage::Reftable => {
            let stack = reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
            for (name, val) in &stack.refs {
                if name.starts_with(prefix)
                    && let Some(oid) = resolve_reftable_value(&stack.refs, val)
                {
                    raw_refs.push((name.clone(), oid));
                }
            }
        }
    }

    let mut map: BTreeMap<GitOid, CandidateRef> = BTreeMap::new();
    for (full_name, oid) in raw_refs {
        let short_name = if let Some(rest) = full_name.strip_prefix(b"refs/tags/") {
            String::from_utf8_lossy(rest).into_owned()
        } else if let Some(rest) = full_name.strip_prefix(b"refs/heads/") {
            format!("heads/{}", String::from_utf8_lossy(rest))
        } else if let Some(rest) = full_name.strip_prefix(b"refs/") {
            String::from_utf8_lossy(rest).into_owned()
        } else {
            String::from_utf8_lossy(full_name.as_slice()).into_owned()
        };

        if !opts.match_globs.is_empty()
            && !opts
                .match_globs
                .iter()
                .any(|pat| wildmatch(pat.as_bytes(), short_name.as_bytes()))
        {
            continue;
        }
        if opts
            .exclude_globs
            .iter()
            .any(|pat| wildmatch(pat.as_bytes(), short_name.as_bytes()))
        {
            continue;
        }

        let obj = reader.read_shared(oid)?;
        let kind = obj.kind;
        let is_annotated_tag = kind == ObjectKind::Tag;
        if !opts.tags && !opts.all && !is_annotated_tag {
            continue;
        }
        let Ok(commit_oid) = peel_to_commit_opt(reader, oid, kind) else {
            continue;
        };
        let priority = if is_annotated_tag {
            2
        } else {
            u8::from(full_name.starts_with(b"refs/tags/"))
        };
        let replace = match map.get(&commit_oid) {
            None => true,
            Some(existing) => {
                priority > existing.priority
                    || (priority == existing.priority && short_name < existing.name)
            }
        };
        if replace {
            map.insert(
                commit_oid,
                CandidateRef {
                    name: short_name,
                    priority,
                },
            );
        }
    }
    Ok(map)
}

fn peel_to_commit_opt(
    reader: &mut BoundedReader,
    mut oid: GitOid,
    mut kind: ObjectKind,
) -> Result<GitOid> {
    for _ in 0..32 {
        match kind {
            ObjectKind::Commit => return Ok(oid),
            ObjectKind::Tag => {
                let raw = reader.read_expected(oid, ObjectKind::Tag)?;
                let tag = Tag::parse(&raw)?;
                oid = tag.object;
                kind = tag.object_kind;
            }
            _ => {
                return Err(Error::UnsupportedRepository(
                    "tag does not point to a commit".to_owned(),
                ));
            }
        }
    }
    Err(Error::UnsupportedRepository(
        "tag nesting too deep".to_owned(),
    ))
}

fn resolve_reftable_value(
    all: &BTreeMap<BString, reftable::RefValue>,
    val: &reftable::RefValue,
) -> Option<GitOid> {
    let mut cur = val;
    for _ in 0..32 {
        match cur {
            reftable::RefValue::Oid { oid, .. } => return Some(*oid),
            reftable::RefValue::Symref(target) => {
                cur = all.get(target)?;
            }
        }
    }
    None
}

pub(crate) fn wildmatch(pattern: &[u8], text: &[u8]) -> bool {
    let (mut pi, mut ti) = (0_usize, 0_usize);
    let (mut star_p, mut star_t) = (None, 0_usize);
    while ti < text.len() {
        if pi < pattern.len() && pattern[pi] == b'\\' && pi + 1 < pattern.len() {
            if pattern[pi + 1] == text[ti] {
                pi += 2;
                ti += 1;
                continue;
            }
        } else if pi < pattern.len() && (pattern[pi] == b'?' || pattern[pi] == text[ti]) {
            pi += 1;
            ti += 1;
            continue;
        } else if pi < pattern.len() && pattern[pi] == b'*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
            continue;
        }
        if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == b'*' {
        pi += 1;
    }
    pi == pattern.len()
}
