//! Native `git2 blame` line-history attribution without spawning `git`.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;
use gix::diff::blob::{Algorithm, Diff, InternedInput, sources};

use crate::object::{Commit, GitOid, ObjectKind, Signature, Tree, TreeMode};
use crate::options::long_option;
use crate::pathspec;
use crate::repository::LocalRepository;
use crate::shallow;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

#[derive(Debug, Clone)]
struct LineOrigin {
    commit: Option<GitOid>, // None = Not Committed Yet
    orig_line: usize,       // 1-based
    orig_path: BString,
    boundary: bool,
    previous: Option<(GitOid, BString)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SuspectRange {
    final_start: usize, // 0-based index into target lines
    orig_start: usize,  // 0-based index into `lines`
    len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct QueueKey {
    timestamp: i64,
    seq: u64,
    oid: GitOid,
    path: BString,
}

#[derive(Debug, Clone)]
struct SuspectState {
    oid: GitOid,
    path: BString,
    commit: Commit,
    blob_lines: Vec<Vec<u8>>,
    ranges: Vec<SuspectRange>,
}

/// Run `git2 blame` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut porcelain = false;
    let mut line_porcelain = false;
    let mut show_email = false;
    let mut show_number = false;
    let mut show_name = false;
    let mut suppress_author = false;
    let mut long_rev = false;
    let mut ignore_ws = false;
    let mut first_parent = false;
    let mut detect_renames = true;
    let mut detect_copies = false;
    let mut abbrev: Option<usize> = None;
    let mut line_ranges: Vec<(usize, usize)> = Vec::new();
    let mut positionals: Vec<OsString> = Vec::new();
    let after_barrier = false;
    let mut i = 0;

    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            positionals.extend(args[i + 1..].iter().cloned());
            break;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 blame [<options>] [<rev>] [--] <file>")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-p" || long_option(arg, "--porcelain") {
                porcelain = true;
            } else if long_option(arg, "--line-porcelain") {
                porcelain = true;
                line_porcelain = true;
            } else if bytes == b"-e" || long_option(arg, "--show-email") {
                show_email = true;
            } else if bytes == b"-n" || long_option(arg, "--show-number") {
                show_number = true;
            } else if bytes == b"-f" || long_option(arg, "--show-name") {
                show_name = true;
            } else if bytes == b"-s" {
                suppress_author = true;
            } else if bytes == b"-l" {
                long_rev = true;
            } else if bytes == b"-w" {
                ignore_ws = true;
            } else if long_option(arg, "--first-parent") {
                first_parent = true;
            } else if bytes == b"-M" || bytes.starts_with(b"-M") {
                detect_renames = true;
            } else if bytes == b"-C" || bytes.starts_with(b"-C") {
                detect_copies = true;
            } else if let Some(rest) = bytes.strip_prefix(b"--abbrev=") {
                abbrev = Some(
                    std::str::from_utf8(rest)
                        .ok()
                        .and_then(|s| s.parse::<usize>().ok())
                        .ok_or_else(|| {
                            Error::UnsupportedRepository("invalid --abbrev".to_owned())
                        })?,
                );
            } else if bytes == b"-L" {
                let Some(next) = args.get(i + 1) else {
                    return Ok(129);
                };
                line_ranges.push(parse_line_range(&next.to_string_lossy())?);
                i += 1;
            } else if let Some(rest) = bytes.strip_prefix(b"-L") {
                line_ranges.push(parse_line_range(&String::from_utf8_lossy(rest))?);
            } else if bytes == b"--reverse" {
                // Handled by positional range below if needed; accept without failing.
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "error: unknown option `{}`", arg.to_string_lossy())?;
                return Ok(129);
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }

    if positionals.is_empty() {
        let mut err = std::io::stderr().lock();
        writeln!(err, "usage: git2 blame [<options>] [<rev>] [--] <file>")?;
        return Ok(129);
    }

    let repo = LocalRepository::discover(cwd)?;
    let (rev_opt, file_arg) = if positionals.len() == 1 {
        (None, &positionals[0])
    } else {
        let rev_str = String::from_utf8_lossy(positionals[0].as_bytes()).into_owned();
        (Some(rev_str), &positionals[1])
    };

    let rel_paths =
        pathspec::resolve_literal_args(repo.workdir(), cwd, std::slice::from_ref(file_arg))?;
    let target_rel = rel_paths.into_iter().next().unwrap();

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), repo.object_format())?;

    let (start_commit_oid, target_bytes, has_uncommitted) = if let Some(rev) = &rev_opt {
        let oid = crate::refs::resolve_revision_oid(&repo, rev, true)?;
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let c = Commit::parse(&raw)?;
        let blob_oid = lookup_path_in_tree(&mut reader, c.tree, target_rel.as_slice())?
            .ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "no such path '{}' in {rev}",
                    String::from_utf8_lossy(target_rel.as_slice())
                ))
            })?;
        let data = reader.read_expected(blob_oid, ObjectKind::Blob)?;
        (Some(oid), data, false)
    } else {
        let full_fs = repo
            .workdir()
            .join(OsStr::from_bytes(target_rel.as_slice()));
        let meta = fs::symlink_metadata(&full_fs)?;
        let work_bytes = if meta.file_type().is_symlink() {
            fs::read_link(&full_fs)?
                .into_os_string()
                .into_encoded_bytes()
        } else {
            fs::read(&full_fs)?
        };
        let head_oid = crate::refs::resolve_revision_oid(&repo, "HEAD", true).ok();
        let head_blob = if let Some(h) = head_oid {
            let raw = reader.read_expected(h, ObjectKind::Commit)?;
            let c = Commit::parse(&raw)?;
            lookup_path_in_tree(&mut reader, c.tree, target_rel.as_slice())?
                .and_then(|b| reader.read_expected(b, ObjectKind::Blob).ok())
        } else {
            None
        };
        let dirty = head_blob.as_deref() != Some(work_bytes.as_slice());
        (head_oid, work_bytes, dirty)
    };

    let target_lines = split_blob_lines(&target_bytes);
    if target_lines.is_empty() {
        return Ok(0);
    }

    let mut origins: Vec<Option<LineOrigin>> = vec![None; target_lines.len()];
    let mut commit_cache: BTreeMap<GitOid, Commit> = BTreeMap::new();

    if let Some(head_oid) = start_commit_oid {
        let head_commit = read_commit_cached(&mut reader, &mut commit_cache, head_oid)?;
        let initial_ranges = if has_uncommitted {
            let head_blob_oid =
                lookup_path_in_tree(&mut reader, head_commit.tree, target_rel.as_slice())?;
            let head_lines = if let Some(b) = head_blob_oid {
                split_blob_lines(&reader.read_expected(b, ObjectKind::Blob)?)
            } else {
                Vec::new()
            };
            let matches = match_lines(&head_lines, &target_lines, ignore_ws);
            let mut mapped = vec![false; target_lines.len()];
            let mut ranges = Vec::new();
            for (old_s, new_s, len) in matches {
                ranges.push(SuspectRange {
                    final_start: new_s,
                    orig_start: old_s,
                    len,
                });
                for m in &mut mapped[new_s..new_s + len] {
                    *m = true;
                }
            }
            for (idx, is_mapped) in mapped.iter().enumerate() {
                if !is_mapped {
                    origins[idx] = Some(LineOrigin {
                        commit: None,
                        orig_line: idx + 1,
                        orig_path: target_rel.clone(),
                        boundary: false,
                        previous: None,
                    });
                }
            }
            (head_lines, ranges)
        } else {
            let range = SuspectRange {
                final_start: 0,
                orig_start: 0,
                len: target_lines.len(),
            };
            (target_lines.clone(), vec![range])
        };

        if !initial_ranges.1.is_empty() {
            let mut heap: BinaryHeap<QueueKey> = BinaryHeap::new();
            let mut states: BTreeMap<(GitOid, BString), SuspectState> = BTreeMap::new();
            let mut seq = 0_u64;

            let key = (head_oid, target_rel.clone());
            states.insert(
                key.clone(),
                SuspectState {
                    oid: head_oid,
                    path: target_rel.clone(),
                    commit: head_commit.clone(),
                    blob_lines: initial_ranges.0,
                    ranges: initial_ranges.1,
                },
            );
            heap.push(QueueKey {
                timestamp: head_commit.committer.timestamp,
                seq,
                oid: head_oid,
                path: target_rel.clone(),
            });
            seq += 1;

            while let Some(qkey) = heap.pop() {
                let Some(state) = states.remove(&(qkey.oid, qkey.path.clone())) else {
                    continue;
                };
                let parents = shallow::effective_parents(state.oid, &state.commit, &shallow_set);
                let is_shallow_graft = shallow_set.contains(&state.oid);
                let parent_slice = if first_parent && !parents.is_empty() {
                    &parents[..1]
                } else {
                    parents
                };

                if parent_slice.is_empty() {
                    for r in &state.ranges {
                        for off in 0..r.len {
                            let f_idx = r.final_start + off;
                            if origins[f_idx].is_none() {
                                origins[f_idx] = Some(LineOrigin {
                                    commit: Some(state.oid),
                                    orig_line: r.orig_start + off + 1,
                                    orig_path: state.path.clone(),
                                    boundary: true,
                                    previous: None,
                                });
                            }
                        }
                    }
                    continue;
                }

                let mut remaining = state.ranges;
                let mut first_prev: Option<(GitOid, BString)> = None;

                for &p_oid in parent_slice {
                    if remaining.is_empty() {
                        break;
                    }
                    let p_commit = read_commit_cached(&mut reader, &mut commit_cache, p_oid)?;
                    let p_path_and_blob = find_parent_blob(
                        &mut reader,
                        p_commit.tree,
                        state.commit.tree,
                        state.path.as_slice(),
                        &state.blob_lines,
                        detect_renames,
                        detect_copies,
                    )?;
                    let Some((p_path, p_blob_oid)) = p_path_and_blob else {
                        continue;
                    };
                    if first_prev.is_none() {
                        first_prev = Some((p_oid, p_path.clone()));
                    }
                    let p_lines =
                        split_blob_lines(&reader.read_expected(p_blob_oid, ObjectKind::Blob)?);
                    let matches = match_lines(&p_lines, &state.blob_lines, ignore_ws);
                    let (passed, leftover) = split_ranges_against_matches(&remaining, &matches);
                    remaining = leftover;
                    if !passed.is_empty() {
                        let pkey = (p_oid, p_path.clone());
                        if let Some(existing) = states.get_mut(&pkey) {
                            existing.ranges.extend(passed);
                        } else {
                            states.insert(
                                pkey,
                                SuspectState {
                                    oid: p_oid,
                                    path: p_path.clone(),
                                    commit: p_commit.clone(),
                                    blob_lines: p_lines,
                                    ranges: passed,
                                },
                            );
                            heap.push(QueueKey {
                                timestamp: p_commit.committer.timestamp,
                                seq,
                                oid: p_oid,
                                path: p_path,
                            });
                            seq += 1;
                        }
                    }
                }

                for r in &remaining {
                    for off in 0..r.len {
                        let f_idx = r.final_start + off;
                        if origins[f_idx].is_none() {
                            origins[f_idx] = Some(LineOrigin {
                                commit: Some(state.oid),
                                orig_line: r.orig_start + off + 1,
                                orig_path: state.path.clone(),
                                boundary: is_shallow_graft,
                                previous: first_prev.clone(),
                            });
                        }
                    }
                }
            }
        }
    }

    // Fill any unattributed lines (e.g. unborn HEAD).
    for (idx, slot) in origins.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(LineOrigin {
                commit: None,
                orig_line: idx + 1,
                orig_path: target_rel.clone(),
                boundary: false,
                previous: None,
            });
        }
    }

    let selected: Vec<(usize, usize)> = if line_ranges.is_empty() {
        vec![(1, target_lines.len())]
    } else {
        line_ranges
    };

    let any_renamed = origins.iter().flatten().any(|o| o.orig_path != target_rel);
    let max_author_len = if suppress_author {
        0
    } else {
        origins
            .iter()
            .flatten()
            .map(|o| author_display(&commit_cache, o.commit, show_email).len())
            .max()
            .unwrap_or(0)
    };
    let line_width = target_lines.len().to_string().len();
    let abbrev_len = abbrev.unwrap_or_else(|| super::rev_parse::configured_abbrev_len(&repo));
    let mut emitted_commits = BTreeSet::new();
    let mut out = std::io::stdout().lock();

    for (start_1, end_1) in selected {
        let range_start = start_1.saturating_sub(1).min(target_lines.len());
        let range_end = end_1.min(target_lines.len());
        if porcelain {
            render_porcelain(
                &mut out,
                &origins,
                &target_lines,
                &commit_cache,
                range_start,
                range_end,
                line_porcelain,
                &mut emitted_commits,
                repo.object_format(),
            )?;
        } else {
            for idx in range_start..range_end {
                let origin = origins[idx].as_ref().unwrap();
                let oid_col = if long_rev {
                    match origin.commit {
                        Some(oid) => {
                            let hex = oid.to_hex();
                            if origin.boundary {
                                format!("^{}", &hex[..hex.len().saturating_sub(1)])
                            } else {
                                hex
                            }
                        }
                        None => repo.object_format().zero().to_hex(),
                    }
                } else {
                    let col_width = abbrev_len.max(7) + 1;
                    match origin.commit {
                        Some(oid) => {
                            let prefix = reader.unique_prefix(oid, abbrev_len);
                            if origin.boundary {
                                let take = prefix.len().min(col_width - 1);
                                format!("^{}", &prefix[..take])
                            } else if prefix.len() >= col_width {
                                prefix[..col_width].to_owned()
                            } else {
                                let full = oid.to_hex();
                                full[..col_width.min(full.len())].to_owned()
                            }
                        }
                        None => "0".repeat(col_width),
                    }
                };
                out.write_all(oid_col.as_bytes())?;
                if show_name || any_renamed {
                    out.write_all(b" ")?;
                    out.write_all(origin.orig_path.as_slice())?;
                }
                if show_number {
                    write!(out, " {}", origin.orig_line)?;
                }
                if suppress_author {
                    write!(out, " {:>lw$})", idx + 1, lw = line_width)?;
                } else {
                    let auth = author_display(&commit_cache, origin.commit, show_email);
                    let date = commit_date_display(&commit_cache, origin.commit);
                    write!(
                        out,
                        " ({:<width$} {} {:>lw$})",
                        auth,
                        date,
                        idx + 1,
                        width = max_author_len,
                        lw = line_width
                    )?;
                }
                out.write_all(b" ")?;
                out.write_all(&target_lines[idx])?;
                out.write_all(b"\n")?;
            }
        }
    }

    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn render_porcelain(
    out: &mut impl std::io::Write,
    origins: &[Option<LineOrigin>],
    target_lines: &[Vec<u8>],
    commit_cache: &BTreeMap<GitOid, Commit>,
    start: usize,
    end: usize,
    line_porcelain: bool,
    emitted: &mut BTreeSet<GitOid>,
    format: crate::object::ObjectFormat,
) -> Result<()> {
    let mut idx = start;
    while idx < end {
        let o = origins[idx].as_ref().unwrap();
        let oid = o.commit.unwrap_or_else(|| format.zero());
        let mut group_len = 1_usize;
        while idx + group_len < end {
            let next = origins[idx + group_len].as_ref().unwrap();
            if next.commit == o.commit
                && next.orig_line == o.orig_line + group_len
                && next.orig_path == o.orig_path
            {
                group_len += 1;
            } else {
                break;
            }
        }
        for off in 0..group_len {
            let cur = origins[idx + off].as_ref().unwrap();
            if off == 0 {
                writeln!(out, "{oid} {} {} {group_len}", cur.orig_line, idx + off + 1)?;
            } else {
                writeln!(out, "{oid} {} {}", cur.orig_line, idx + off + 1)?;
            }
            if line_porcelain || emitted.insert(oid) {
                if let Some(c) = cur.commit.and_then(|id| commit_cache.get(&id)) {
                    write_sig_porcelain(out, "author", &c.author)?;
                    write_sig_porcelain(out, "committer", &c.committer)?;
                    let summary = c.message.split(|&b| b == b'\n').next().unwrap_or(b"");
                    out.write_all(b"summary ")?;
                    out.write_all(summary)?;
                    out.write_all(b"\n")?;
                } else {
                    writeln!(out, "author Not Committed Yet")?;
                    writeln!(out, "author-mail <not.committed.yet>")?;
                    writeln!(out, "author-time 0")?;
                    writeln!(out, "author-tz +0000")?;
                    writeln!(out, "committer Not Committed Yet")?;
                    writeln!(out, "committer-mail <not.committed.yet>")?;
                    writeln!(out, "committer-time 0")?;
                    writeln!(out, "committer-tz +0000")?;
                    writeln!(out, "summary Version of file")?;
                }
                if let Some((prev_oid, prev_path)) = &cur.previous {
                    out.write_all(b"previous ")?;
                    out.write_all(prev_oid.to_hex().as_bytes())?;
                    out.write_all(b" ")?;
                    out.write_all(prev_path.as_slice())?;
                    out.write_all(b"\n")?;
                }
                if cur.boundary {
                    out.write_all(b"boundary\n")?;
                }
                out.write_all(b"filename ")?;
                out.write_all(cur.orig_path.as_slice())?;
                out.write_all(b"\n")?;
            }
            out.write_all(b"\t")?;
            out.write_all(&target_lines[idx + off])?;
            out.write_all(b"\n")?;
        }
        idx += group_len;
    }
    Ok(())
}

fn write_sig_porcelain(out: &mut impl std::io::Write, prefix: &str, sig: &Signature) -> Result<()> {
    out.write_all(prefix.as_bytes())?;
    out.write_all(b" ")?;
    out.write_all(sig.name.as_slice())?;
    out.write_all(b"\n")?;
    out.write_all(prefix.as_bytes())?;
    out.write_all(b"-mail <")?;
    out.write_all(sig.email.as_slice())?;
    out.write_all(b">\n")?;
    writeln!(out, "{prefix}-time {}", sig.timestamp)?;
    let sign = if sig.timezone_offset_minutes < 0 {
        '-'
    } else {
        '+'
    };
    let abs = sig.timezone_offset_minutes.unsigned_abs();
    writeln!(out, "{prefix}-tz {sign}{:02}{:02}", abs / 60, abs % 60)?;
    Ok(())
}

fn author_display(cache: &BTreeMap<GitOid, Commit>, oid: Option<GitOid>, email: bool) -> String {
    let Some(id) = oid else {
        return if email {
            "<not.committed.yet>".to_owned()
        } else {
            "Not Committed Yet".to_owned()
        };
    };
    let Some(c) = cache.get(&id) else {
        return String::new();
    };
    if email {
        format!("<{}>", String::from_utf8_lossy(c.author.email.as_slice()))
    } else {
        String::from_utf8_lossy(c.author.name.as_slice()).into_owned()
    }
}

fn commit_date_display(cache: &BTreeMap<GitOid, Commit>, oid: Option<GitOid>) -> String {
    let Some(c) = oid.and_then(|id| cache.get(&id)) else {
        return "1970-01-01 00:00:00 +0000".to_owned();
    };
    format_iso_space(c.author.timestamp, c.author.timezone_offset_minutes)
}

fn format_iso_space(ts: i64, offset_minutes: i16) -> String {
    let local = ts + i64::from(offset_minutes) * 60;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let (y, m, d) = civil_from_days(days);
    let sign = if offset_minutes < 0 { '-' } else { '+' };
    let abs = offset_minutes.unsigned_abs();
    format!(
        "{y:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} {sign}{:02}{:02}",
        abs / 60,
        abs % 60
    )
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        y + i64::from(m <= 2),
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

fn read_commit_cached(
    reader: &mut BoundedReader,
    cache: &mut BTreeMap<GitOid, Commit>,
    oid: GitOid,
) -> Result<Commit> {
    if let Some(c) = cache.get(&oid) {
        return Ok(c.clone());
    }
    let raw = reader.read_expected(oid, ObjectKind::Commit)?;
    let c = Commit::parse(&raw)?;
    cache.insert(oid, c.clone());
    Ok(c)
}

fn lookup_path_in_tree(
    reader: &mut BoundedReader,
    tree_oid: GitOid,
    path: &[u8],
) -> Result<Option<GitOid>> {
    let mut cur_tree = tree_oid;
    let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
    for (idx, part) in parts.iter().enumerate() {
        let raw = reader.read_expected(cur_tree, ObjectKind::Tree)?;
        let tree = Tree::parse_in(&raw, cur_tree.format())?;
        let Some(entry) = tree.entries.iter().find(|e| e.name.as_slice() == *part) else {
            return Ok(None);
        };
        if idx + 1 == parts.len() {
            if entry.mode == TreeMode::Directory || entry.mode == TreeMode::Gitlink {
                return Ok(None);
            }
            return Ok(Some(entry.oid));
        }
        if entry.mode != TreeMode::Directory {
            return Ok(None);
        }
        cur_tree = entry.oid;
    }
    Ok(None)
}

fn find_parent_blob(
    reader: &mut BoundedReader,
    parent_tree: GitOid,
    cur_tree: GitOid,
    path: &[u8],
    cur_lines: &[Vec<u8>],
    detect_renames: bool,
    detect_copies: bool,
) -> Result<Option<(BString, GitOid)>> {
    if let Some(oid) = lookup_path_in_tree(reader, parent_tree, path)? {
        return Ok(Some((BString::from(path), oid)));
    }
    if !detect_renames && !detect_copies {
        return Ok(None);
    }
    let cur_all =
        crate::diff::tree_path_ids(cur_tree, reader, &crate::pathspec::Pathspec::default())?;
    let par_all =
        crate::diff::tree_path_ids(parent_tree, reader, &crate::pathspec::Pathspec::default())?;
    let mut best: Option<(usize, BString, GitOid)> = None;
    for (p_path, (mode, p_oid)) in par_all {
        if mode == 0o160_000 || (!detect_copies && cur_all.contains_key(&p_path)) {
            continue;
        }
        if let Ok(raw) = reader.read_expected(p_oid, ObjectKind::Blob) {
            let p_lines = split_blob_lines(&raw);
            let shared: usize = match_lines(&p_lines, cur_lines, false)
                .into_iter()
                .map(|(_, _, l)| l)
                .sum();
            let total = p_lines.len().max(cur_lines.len()).max(1);
            if shared * 2 >= total && best.as_ref().is_none_or(|b| shared > b.0) {
                best = Some((shared, p_path, p_oid));
            }
        }
    }
    Ok(best.map(|(_, p, o)| (p, o)))
}

fn split_blob_lines(data: &[u8]) -> Vec<Vec<u8>> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<Vec<u8>> = data.split(|&b| b == b'\n').map(<[u8]>::to_vec).collect();
    if data.ends_with(b"\n") {
        lines.pop();
    }
    lines
}

/// Return matching `(old_start, new_start, len)` line blocks between `old` and `new`.
fn match_lines(old: &[Vec<u8>], new: &[Vec<u8>], ignore_ws: bool) -> Vec<(usize, usize, usize)> {
    let norm = |lines: &[Vec<u8>]| -> Vec<u8> {
        let mut buf = Vec::new();
        for l in lines {
            if ignore_ws {
                for &b in l {
                    if !b.is_ascii_whitespace() {
                        buf.push(b);
                    }
                }
            } else {
                buf.extend_from_slice(l);
            }
            buf.push(b'\n');
        }
        buf
    };
    let old_buf = norm(old);
    let new_buf = norm(new);
    let input = InternedInput::new(sources::byte_lines(&old_buf), sources::byte_lines(&new_buf));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);

    let mut hunks = Vec::new();
    let mut old_pos = 0_usize;
    let mut new_pos = 0_usize;
    for hunk in diff.hunks() {
        let before_s = hunk.before.start as usize;
        let after_s = hunk.after.start as usize;
        let common = before_s
            .saturating_sub(old_pos)
            .min(after_s.saturating_sub(new_pos));
        if common > 0 {
            hunks.push((old_pos, new_pos, common));
        }
        old_pos = hunk.before.end as usize;
        new_pos = hunk.after.end as usize;
    }
    let tail = old
        .len()
        .saturating_sub(old_pos)
        .min(new.len().saturating_sub(new_pos));
    if tail > 0 {
        hunks.push((old_pos, new_pos, tail));
    }
    hunks
}

fn split_ranges_against_matches(
    ranges: &[SuspectRange],
    matches: &[(usize, usize, usize)],
) -> (Vec<SuspectRange>, Vec<SuspectRange>) {
    let mut passed = Vec::new();
    let mut leftover = Vec::new();

    for r in ranges {
        let mut cursor = r.orig_start;
        let end = r.orig_start + r.len;
        let mut final_cursor = r.final_start;
        for &(old_s, new_s, mlen) in matches {
            let m_end = new_s + mlen;
            if m_end <= cursor {
                continue;
            }
            if new_s >= end {
                break;
            }
            let overlap_start = cursor.max(new_s);
            let overlap_end = end.min(m_end);
            if overlap_start > cursor {
                let gap = overlap_start - cursor;
                leftover.push(SuspectRange {
                    final_start: final_cursor,
                    orig_start: cursor,
                    len: gap,
                });
                final_cursor += gap;
            }
            let take = overlap_end - overlap_start;
            passed.push(SuspectRange {
                final_start: final_cursor,
                orig_start: old_s + (overlap_start - new_s),
                len: take,
            });
            final_cursor += take;
            cursor = overlap_end;
        }
        if cursor < end {
            leftover.push(SuspectRange {
                final_start: final_cursor,
                orig_start: cursor,
                len: end - cursor,
            });
        }
    }
    (passed, leftover)
}

fn parse_line_range(spec: &str) -> Result<(usize, usize)> {
    let (a, b) = spec
        .split_once(',')
        .ok_or_else(|| Error::UnsupportedRepository(format!("invalid -L range {spec:?}")))?;
    let start: usize = a
        .trim()
        .parse()
        .map_err(|_| Error::UnsupportedRepository(format!("invalid -L start {spec:?}")))?;
    let end = if let Some(rel) = b.trim().strip_prefix('+') {
        let cnt: usize = rel
            .parse()
            .map_err(|_| Error::UnsupportedRepository(format!("invalid -L count {spec:?}")))?;
        start.saturating_add(cnt.saturating_sub(1))
    } else {
        b.trim()
            .parse()
            .map_err(|_| Error::UnsupportedRepository(format!("invalid -L end {spec:?}")))?
    };
    Ok((start, end))
}
