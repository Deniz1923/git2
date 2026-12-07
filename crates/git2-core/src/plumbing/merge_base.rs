//! Native `git2 merge-base` (`--all`, `--is-ancestor`, `--independent`, `--octopus`, `--fork-point`).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::object::{Commit, GitOid};
use crate::options::long_option;
use crate::reflog;
use crate::refs;
use crate::repository::LocalRepository;
use crate::shallow;
use crate::store::BoundedReader;
use crate::{Error, Result};

const PARENT1: u8 = 1 << 0;
const PARENT2: u8 = 1 << 1;
const STALE: u8 = 1 << 2;
const RESULT: u8 = 1 << 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct QueueEntry {
    commit_time: i64,
    seq: u64,
    oid: GitOid,
}

/// Return true if `ancestor` is an ancestor of `descendant`, honoring shallow grafts.
pub(crate) fn is_ancestor(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    ancestor: GitOid,
    descendant: GitOid,
) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let bases = merge_bases(reader, shallow_set, &[ancestor, descendant])?;
    Ok(bases.contains(&ancestor))
}

/// Compute lowest common ancestors of two or more commits using Git's `paint_down_to_common`.
pub(crate) fn merge_bases(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    commits: &[GitOid],
) -> Result<Vec<GitOid>> {
    if commits.is_empty() {
        return Ok(Vec::new());
    }
    if commits.len() == 1 {
        return Ok(vec![commits[0]]);
    }
    let mut acc = vec![commits[0]];
    for &next in &commits[1..] {
        let mut next_bases = Vec::new();
        for &a in &acc {
            for b in paint_down_to_common(reader, shallow_set, a, &[next])? {
                if !next_bases.contains(&b) {
                    next_bases.push(b);
                }
            }
        }
        acc = remove_redundant(reader, shallow_set, &next_bases)?;
        if acc.is_empty() {
            return Ok(Vec::new());
        }
    }
    Ok(acc)
}

/// Compute octopus merge bases across `commits` (common ancestors of ALL commits simultaneously).
pub(crate) fn merge_base_octopus(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    commits: &[GitOid],
) -> Result<Vec<GitOid>> {
    if commits.len() < 2 {
        return Ok(commits.to_vec());
    }
    let mut current = vec![commits[0]];
    for &c in &commits[1..] {
        let mut next = Vec::new();
        for &b in &current {
            for candidate in paint_down_to_common(reader, shallow_set, b, &[c])? {
                if !next.contains(&candidate) {
                    next.push(candidate);
                }
            }
        }
        current = remove_redundant(reader, shallow_set, &next)?;
        if current.is_empty() {
            return Ok(Vec::new());
        }
    }
    Ok(current)
}

fn commit_time_and_parents(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    oid: GitOid,
    cache: &mut BTreeMap<GitOid, (i64, Vec<GitOid>)>,
) -> Result<(i64, Vec<GitOid>)> {
    if let Some(entry) = cache.get(&oid) {
        return Ok(entry.clone());
    }
    let raw = reader.read_expected(oid, crate::object::ObjectKind::Commit)?;
    let commit = Commit::parse(&raw)?;
    let parents = shallow::effective_parents(oid, &commit, shallow_set).to_vec();
    let val = (commit.committer.timestamp, parents);
    cache.insert(oid, val.clone());
    Ok(val)
}

/// Paint commits reachable from `one` and `twos` to find lowest common ancestors.
fn paint_down_to_common(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    one: GitOid,
    twos: &[GitOid],
) -> Result<Vec<GitOid>> {
    if twos.contains(&one) {
        return Ok(vec![one]);
    }
    let mut cache = BTreeMap::new();
    let mut marks: BTreeMap<GitOid, u8> = BTreeMap::new();
    let mut queue: BinaryHeap<QueueEntry> = BinaryHeap::new();
    let mut seq = 0_u64;

    marks.insert(one, PARENT1);
    let (t1, _) = commit_time_and_parents(reader, shallow_set, one, &mut cache)?;
    queue.push(QueueEntry {
        commit_time: t1,
        seq,
        oid: one,
    });
    seq += 1;

    for &two in twos {
        let entry = marks.entry(two).or_insert(0);
        *entry |= PARENT2;
        let (t2, _) = commit_time_and_parents(reader, shallow_set, two, &mut cache)?;
        queue.push(QueueEntry {
            commit_time: t2,
            seq,
            oid: two,
        });
        seq += 1;
    }

    let mut result = Vec::new();
    while !queue_all_stale(&queue, &marks) {
        let Some(item) = queue.pop() else {
            break;
        };
        let oid = item.oid;
        let mut flags = *marks.get(&oid).unwrap_or(&0);
        if (flags & (PARENT1 | PARENT2)) == (PARENT1 | PARENT2) {
            if (flags & RESULT) == 0 {
                flags |= RESULT;
                marks.insert(oid, flags);
                result.push(oid);
            }
            flags |= STALE;
        }
        let (_, parents) = commit_time_and_parents(reader, shallow_set, oid, &mut cache)?;
        for p in parents {
            let p_flags = marks.entry(p).or_insert(0);
            let new_flags = *p_flags | (flags & (PARENT1 | PARENT2 | STALE));
            if new_flags == *p_flags {
                continue;
            }
            *p_flags = new_flags;
            let (pt, _) = commit_time_and_parents(reader, shallow_set, p, &mut cache)?;
            queue.push(QueueEntry {
                commit_time: pt,
                seq,
                oid: p,
            });
            seq += 1;
        }
    }

    let cleaned: Vec<GitOid> = result
        .into_iter()
        .filter(|oid| (marks.get(oid).copied().unwrap_or(0) & STALE) == 0)
        .collect();
    if cleaned.len() <= 1 {
        return Ok(cleaned);
    }
    remove_redundant(reader, shallow_set, &cleaned)
}

fn queue_all_stale(queue: &BinaryHeap<QueueEntry>, marks: &BTreeMap<GitOid, u8>) -> bool {
    queue
        .iter()
        .all(|e| (marks.get(&e.oid).copied().unwrap_or(0) & STALE) != 0)
}

/// Remove any commit that is an ancestor of another commit in `commits`.
pub(crate) fn remove_redundant(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    commits: &[GitOid],
) -> Result<Vec<GitOid>> {
    if commits.len() <= 1 {
        return Ok(commits.to_vec());
    }
    let mut deduped = Vec::new();
    for &c in commits {
        if !deduped.contains(&c) {
            deduped.push(c);
        }
    }
    if deduped.len() <= 1 {
        return Ok(deduped);
    }

    // Collect ancestors (strictly excluding self) of each commit in deduped.
    let mut cache = BTreeMap::new();
    let mut min_time = i64::MAX;
    for &c in &deduped {
        let (t, _) = commit_time_and_parents(reader, shallow_set, c, &mut cache)?;
        if t < min_time {
            min_time = t;
        }
    }

    let mut is_dominated = BTreeSet::new();
    for &c in &deduped {
        let mut stack = vec![c];
        let mut seen = BTreeSet::new();
        while let Some(cur) = stack.pop() {
            let (t, parents) = commit_time_and_parents(reader, shallow_set, cur, &mut cache)?;
            if t < min_time {
                continue;
            }
            for p in parents {
                if seen.insert(p) {
                    if p != c && deduped.contains(&p) {
                        is_dominated.insert(p);
                    }
                    stack.push(p);
                }
            }
        }
    }

    let mut kept: Vec<(i64, GitOid)> = Vec::new();
    for c in deduped {
        if !is_dominated.contains(&c) {
            let (t, _) = commit_time_and_parents(reader, shallow_set, c, &mut cache)?;
            kept.push((t, c));
        }
    }
    kept.sort_by_key(|&(t, _)| Reverse(t));
    Ok(kept.into_iter().map(|(_, c)| c).collect())
}

/// Run `git2 merge-base` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut all = false;
    let mut is_anc = false;
    let mut independent = false;
    let mut octopus = false;
    let mut fork_point = false;
    let mut rev_args: Vec<String> = Vec::new();
    let mut after_barrier = false;

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 merge-base [<options>] <commit>...")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-a" || long_option(arg, "--all") {
                all = true;
            } else if long_option(arg, "--is-ancestor") {
                is_anc = true;
            } else if long_option(arg, "--independent") {
                independent = true;
            } else if long_option(arg, "--octopus") {
                octopus = true;
            } else if long_option(arg, "--fork-point") {
                fork_point = true;
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(
                    err,
                    "error: unknown option `{}`\nusage: git2 merge-base [<options>] <commit>...",
                    arg.to_string_lossy()
                )?;
                return Ok(129);
            }
            continue;
        }
        rev_args.push(String::from_utf8_lossy(bytes).into_owned());
    }

    let repo = LocalRepository::discover(cwd)?;
    let objects = crate::store::ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), repo.object_format())?;

    if is_anc {
        if rev_args.len() != 2 {
            let mut err = std::io::stderr().lock();
            writeln!(
                err,
                "usage: git2 merge-base --is-ancestor <commit> <commit>"
            )?;
            return Ok(129);
        }
        let a = refs::resolve_revision_oid(&repo, &rev_args[0], true)?;
        let b = refs::resolve_revision_oid(&repo, &rev_args[1], true)?;
        let ok = is_ancestor(&mut reader, &shallow_set, a, b)?;
        return Ok(i32::from(!ok));
    }

    if independent {
        if rev_args.is_empty() {
            return Ok(129);
        }
        let mut oids = Vec::with_capacity(rev_args.len());
        for spec in &rev_args {
            oids.push(refs::resolve_revision_oid(&repo, spec, true)?);
        }
        let res = remove_redundant(&mut reader, &shallow_set, &oids)?;
        let mut out = std::io::stdout().lock();
        for oid in res {
            writeln!(out, "{oid}")?;
        }
        return Ok(0);
    }

    if fork_point {
        if rev_args.is_empty() || rev_args.len() > 2 {
            return Ok(129);
        }
        let ref_spec = &rev_args[0];
        let commit_oid = if rev_args.len() == 2 {
            refs::resolve_revision_oid(&repo, &rev_args[1], true)?
        } else {
            refs::resolve_revision_oid(&repo, "HEAD", true)?
        };
        let full_ref = resolve_full_ref(&repo, ref_spec.as_bytes())?;
        let mut ref_commits = Vec::new();
        if let Some(entries) = reflog::read_reflog(&repo, full_ref.as_slice())? {
            for e in entries {
                if !e.new_oid.is_zero() && !ref_commits.contains(&e.new_oid) {
                    ref_commits.push(e.new_oid);
                }
            }
        }
        if ref_commits.is_empty() {
            ref_commits.push(refs::resolve_revision_oid(&repo, ref_spec, true)?);
        }
        let bases = merge_base_octopus(
            &mut reader,
            &shallow_set,
            &[vec![commit_oid], ref_commits].concat(),
        )?;
        if bases.is_empty() {
            // Fall back to direct merge-base with tip if reflog commits had no common base.
            let tip = refs::resolve_revision_oid(&repo, ref_spec, true)?;
            let fallback = paint_down_to_common(&mut reader, &shallow_set, tip, &[commit_oid])?;
            if let Some(first) = fallback.first() {
                let mut out = std::io::stdout().lock();
                writeln!(out, "{first}")?;
                return Ok(0);
            }
            return Ok(1);
        }
        let mut out = std::io::stdout().lock();
        for oid in if all { bases } else { vec![bases[0]] } {
            writeln!(out, "{oid}")?;
        }
        return Ok(0);
    }

    if rev_args.len() < 2 {
        let mut err = std::io::stderr().lock();
        writeln!(err, "usage: git2 merge-base [<options>] <commit>...")?;
        return Ok(129);
    }

    let mut oids = Vec::with_capacity(rev_args.len());
    for spec in &rev_args {
        oids.push(refs::resolve_revision_oid(&repo, spec, true)?);
    }

    let bases = if octopus {
        merge_base_octopus(&mut reader, &shallow_set, &oids)?
    } else if oids.len() == 2 {
        paint_down_to_common(&mut reader, &shallow_set, oids[0], &[oids[1]])?
    } else {
        paint_down_to_common(&mut reader, &shallow_set, oids[0], &oids[1..])?
    };

    if bases.is_empty() {
        return Ok(1);
    }
    let mut out = std::io::stdout().lock();
    if all {
        for oid in bases {
            writeln!(out, "{oid}")?;
        }
    } else {
        writeln!(out, "{}", bases[0])?;
    }
    Ok(0)
}

fn resolve_full_ref(repo: &LocalRepository, raw: &[u8]) -> Result<bstr::BString> {
    if raw == b"HEAD" || raw.starts_with(b"refs/") {
        return Ok(bstr::BString::from(raw));
    }
    for prefix in [
        b"refs/heads/".as_slice(),
        b"refs/remotes/".as_slice(),
        b"refs/tags/".as_slice(),
    ] {
        let cand = [prefix, raw].concat();
        if repo.logical_metadata(&cand)?.is_some() {
            return Ok(bstr::BString::from(cand));
        }
    }
    Err(Error::UnsupportedRepository(format!(
        "unknown reference {:?}",
        bstr::BString::from(raw)
    )))
}
