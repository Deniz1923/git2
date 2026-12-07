//! Native `git2 shortlog` without spawning `git`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::Result;
use crate::object::{Commit, GitOid, ObjectKind};
use crate::options::long_option;
use crate::pathspec::Pathspec;
use crate::refs;
use crate::repository::LocalRepository;
use crate::shallow;
use crate::store::ObjectStore;

/// Run `git2 shortlog` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut summary = false;
    let mut numbered = false;
    let mut email = false;
    let mut use_committer = false;
    let mut trailer_key: Option<String> = None;
    let mut max_count: Option<usize> = None;
    let mut no_merges = false;
    let mut first_parent = false;
    let mut all = false;
    let mut since: Option<i64> = None;
    let mut until: Option<i64> = None;
    let mut wrap_width: Option<(usize, usize, usize)> = None;
    let mut rev_args: Vec<String> = Vec::new();
    let mut path_args: Vec<OsString> = Vec::new();
    let after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            path_args.extend(args[i + 1..].iter().cloned());
            break;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(
                err,
                "usage: git2 shortlog [<options>] [<revision-range>...] [--] [<path>...]"
            )?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-s" || long_option(arg, "--summary") {
                summary = true;
            } else if bytes == b"-n" || long_option(arg, "--numbered") {
                numbered = true;
            } else if bytes == b"-e" || long_option(arg, "--email") {
                email = true;
            } else if bytes == b"-c" || long_option(arg, "--committer") {
                use_committer = true;
            } else if long_option(arg, "--no-merges") {
                no_merges = true;
            } else if long_option(arg, "--first-parent") {
                first_parent = true;
            } else if long_option(arg, "--all") {
                all = true;
            } else if let Some(rest) = bytes.strip_prefix(b"--group=") {
                let g = String::from_utf8_lossy(rest);
                if g == "committer" {
                    use_committer = true;
                } else if let Some(k) = g.strip_prefix("trailer:") {
                    trailer_key = Some(k.to_owned());
                }
            } else if bytes == b"-w" {
                wrap_width = Some((76, 6, 9));
            } else if let Some(rest) = bytes.strip_prefix(b"-w") {
                wrap_width = Some(parse_wrap_spec(&String::from_utf8_lossy(rest)));
            } else if let Some(rest) = bytes.strip_prefix(b"--max-count=") {
                max_count = rest.iter().all(u8::is_ascii_digit).then(|| {
                    std::str::from_utf8(rest)
                        .unwrap_or("0")
                        .parse()
                        .unwrap_or(0)
                });
            } else if bytes == b"--since" || bytes == b"--after" {
                if let Some(next) = args.get(i + 1) {
                    since = Some(crate::log::parse_date(&next.to_string_lossy())?);
                    i += 1;
                }
            } else if bytes == b"--until" || bytes == b"--before" {
                if let Some(next) = args.get(i + 1) {
                    until = Some(crate::log::parse_date(&next.to_string_lossy())?);
                    i += 1;
                }
            } else if bytes.len() > 2 && !bytes.starts_with(b"--") {
                for &ch in &bytes[1..] {
                    match ch {
                        b's' => summary = true,
                        b'n' => numbered = true,
                        b'e' => email = true,
                        b'c' => use_committer = true,
                        _ => {
                            let mut err = std::io::stderr().lock();
                            writeln!(err, "error: unknown option `-{}'", char::from(ch))?;
                            return Ok(129);
                        }
                    }
                }
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "error: unknown option `{}`", arg.to_string_lossy())?;
                return Ok(129);
            }
            i += 1;
            continue;
        }
        rev_args.push(String::from_utf8_lossy(bytes).into_owned());
        i += 1;
    }

    let repo = LocalRepository::discover(cwd)?;
    if rev_args.is_empty() && !all {
        rev_args.push("HEAD".to_owned());
    }

    let spec = Pathspec::parse(repo.workdir(), cwd, &path_args)?;
    let commits = collect_commits(
        &repo,
        &rev_args,
        all,
        max_count,
        no_merges,
        first_parent,
        since,
        until,
        &spec,
    )?;

    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (_oid, commit) in commits {
        let mut keys = Vec::new();
        if let Some(tkey) = &trailer_key {
            for line in commit.message.split(|&b| b == b'\n') {
                let s = String::from_utf8_lossy(line);
                if let Some((k, v)) = s.split_once(':')
                    && k.trim().eq_ignore_ascii_case(tkey)
                {
                    keys.push(v.trim().to_owned());
                }
            }
        } else {
            let sig = if use_committer {
                &commit.committer
            } else {
                &commit.author
            };
            let name = String::from_utf8_lossy(sig.name.as_slice());
            let mail = String::from_utf8_lossy(sig.email.as_slice());
            let key = if email {
                format!("{name} <{mail}>")
            } else {
                name.into_owned()
            };
            keys.push(key);
        }

        let subject = commit
            .message
            .split(|&b| b == b'\n')
            .next()
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .unwrap_or_default();
        for key in keys {
            groups.entry(key).or_default().push(subject.clone());
        }
    }

    let mut ordered: Vec<(String, Vec<String>)> = groups.into_iter().collect();
    if numbered {
        ordered.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    }

    let mut out = std::io::stdout().lock();
    for (author, subjects) in ordered {
        if summary {
            writeln!(out, "{:6}\t{author}", subjects.len())?;
        } else {
            writeln!(out, "{author} ({}):", subjects.len())?;
            for subj in subjects {
                if let Some((w, i1, i2)) = wrap_width {
                    write_wrapped(&mut out, &subj, w, i1, i2)?;
                } else {
                    writeln!(out, "      {subj}")?;
                }
            }
            writeln!(out)?;
        }
    }

    Ok(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct WalkItem {
    time: i64,
    seq: u64,
    oid: GitOid,
}

#[allow(clippy::too_many_arguments)]
fn collect_commits(
    repo: &LocalRepository,
    rev_args: &[String],
    all: bool,
    max_count: Option<usize>,
    no_merges: bool,
    first_parent: bool,
    since: Option<i64>,
    until: Option<i64>,
    spec: &Pathspec,
) -> Result<Vec<(GitOid, Commit)>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), repo.object_format())?;

    let (include, exclude) = if all {
        let mut inc = Vec::new();
        for (_, oid) in refs::read_refs_with_prefix(repo, b"refs/")? {
            if let Ok(c) = refs::peel_to_commit(&mut reader, oid)
                && !inc.contains(&c)
            {
                inc.push(c);
            }
        }
        (inc, Vec::new())
    } else {
        let str_refs: Vec<&str> = rev_args.iter().map(String::as_str).collect();
        let set = refs::resolve_revision_set(repo, &str_refs)?;
        (set.include, set.exclude)
    };

    let mut excluded = BTreeSet::new();
    let mut ex_stack = exclude;
    while let Some(c) = ex_stack.pop() {
        let Ok(c) = refs::peel_to_commit(&mut reader, c) else {
            continue;
        };
        if !excluded.insert(c) {
            continue;
        }
        let raw = reader.read_expected(c, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        for &p in shallow::effective_parents(c, &commit, &shallow_set) {
            ex_stack.push(p);
        }
    }

    let mut heap = BinaryHeap::new();
    let mut seen = BTreeSet::new();
    let mut seq = 0_u64;
    for tip in include {
        let c = refs::peel_to_commit(&mut reader, tip)?;
        if !excluded.contains(&c) && seen.insert(c) {
            let raw = reader.read_expected(c, ObjectKind::Commit)?;
            let commit = Commit::parse(&raw)?;
            heap.push(WalkItem {
                time: commit.committer.timestamp,
                seq,
                oid: c,
            });
            seq += 1;
        }
    }

    let mut results = Vec::new();
    while let Some(item) = heap.pop() {
        if max_count.is_some_and(|limit| results.len() >= limit) {
            break;
        }
        let raw = reader.read_expected(item.oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        let parents = shallow::effective_parents(item.oid, &commit, &shallow_set);
        let parent_slice = if first_parent && !parents.is_empty() {
            &parents[..1]
        } else {
            parents
        };
        for &p in parent_slice {
            if !excluded.contains(&p) && seen.insert(p) {
                let prow = reader.read_expected(p, ObjectKind::Commit)?;
                let pc = Commit::parse(&prow)?;
                heap.push(WalkItem {
                    time: pc.committer.timestamp,
                    seq,
                    oid: p,
                });
                seq += 1;
            }
        }

        if no_merges && commit.parents.len() > 1 {
            continue;
        }
        if since.is_some_and(|s| commit.committer.timestamp < s) {
            continue;
        }
        if until.is_some_and(|u| commit.committer.timestamp > u) {
            continue;
        }
        if !spec.is_empty() {
            let parent_tree = if let Some(&p) = commit.parents.first() {
                let raw = reader.read_expected(p, ObjectKind::Commit)?;
                Some(Commit::parse(&raw)?.tree)
            } else {
                None
            };
            if !commit_touches_specs(&mut reader, parent_tree, commit.tree, spec)? {
                continue;
            }
        }
        results.push((item.oid, commit));
    }
    let _ = Reverse(0_u8);
    Ok(results)
}

fn commit_touches_specs(
    reader: &mut crate::store::BoundedReader,
    parent_tree: Option<GitOid>,
    tree: GitOid,
    spec: &Pathspec,
) -> Result<bool> {
    let cur = crate::diff::tree_path_ids(tree, reader, spec)?;
    let old = match parent_tree {
        Some(t) => crate::diff::tree_path_ids(t, reader, spec)?,
        None => BTreeMap::new(),
    };
    for (p, v) in &cur {
        if spec.matches(p.as_slice(), false) && old.get(p) != Some(v) {
            return Ok(true);
        }
    }
    for p in old.keys() {
        if spec.matches(p.as_slice(), false) && !cur.contains_key(p) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn parse_wrap_spec(s: &str) -> (usize, usize, usize) {
    let parts: Vec<usize> = s.split(',').filter_map(|p| p.parse().ok()).collect();
    match parts.as_slice() {
        [w] => (*w, 6, 9),
        [w, i1] => (*w, *i1, 9),
        [w, i1, i2] => (*w, *i1, *i2),
        _ => (76, 6, 9),
    }
}

fn write_wrapped(
    out: &mut impl std::io::Write,
    subj: &str,
    width: usize,
    indent1: usize,
    indent2: usize,
) -> Result<()> {
    let mut line = " ".repeat(indent1);
    let mut first = true;
    for word in subj.split_whitespace() {
        if !first && line.len() + 1 + word.len() > width {
            writeln!(out, "{line}")?;
            line = " ".repeat(indent2);
            line.push_str(word);
        } else {
            if !first {
                line.push(' ');
            }
            line.push_str(word);
        }
        first = false;
    }
    writeln!(out, "{line}")?;
    Ok(())
}
