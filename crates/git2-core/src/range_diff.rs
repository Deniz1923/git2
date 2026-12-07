//! Native `git2 range-diff` without spawning `git`.
//!
//! Compares two commit ranges using normalized patch pairs, minimum-weight bipartite
//! matching (Hungarian algorithm), and diff-of-diffs rendering. Also supports `--op <id>`
//! across `.git/git2/` before/after operation views.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;
use gix::diff::blob::unified_diff::{ConsumeHunk, ContextSize, DiffLineKind, HunkHeader};
use gix::diff::blob::{Algorithm, Diff, InternedInput, UnifiedDiff, sources};

use crate::color::ColorWhen;
use crate::object::{Commit, GitOid, ObjectKind};
use crate::options::long_option;
use crate::recovery::{IdPrefix, RecordKind, View};
use crate::refs::{self, RevisionSet};
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::shallow;
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{RecoveryRepository, escape_path_bytes};
use crate::{Error, Result};

/// Run native `git2 range-diff` with caller arguments (zero `git` subprocess).
///
/// # Errors
///
/// Returns an error if arguments or revisions are invalid or objects cannot be read.
#[allow(clippy::too_many_lines)]
pub fn run_passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    validate_passthrough_args(args)?;

    let mut creation_factor: usize = 60;
    let mut dual_color = true;
    let mut color_when: Option<ColorWhen> = None;
    let mut left_only = false;
    let mut right_only = false;
    let mut no_patch = false;
    let mut revs: Vec<String> = Vec::new();
    let mut after_barrier = false;

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(
                err,
                "usage: git2 range-diff [<options>] <old-base>..<old-tip> <new-base>..<new-tip>"
            )?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if let Some(rest) = bytes.strip_prefix(b"--creation-factor=") {
                creation_factor = std::str::from_utf8(rest)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or_else(|| {
                        Error::UnsupportedRepository("invalid --creation-factor".to_owned())
                    })?;
            } else if long_option(arg, "--no-dual-color") {
                dual_color = false;
            } else if long_option(arg, "--dual-color") {
                dual_color = true;
            } else if bytes == b"--color" {
                color_when = Some(ColorWhen::Always);
            } else if long_option(arg, "--no-color") {
                color_when = Some(ColorWhen::Never);
            } else if let Some(rest) = bytes.strip_prefix(b"--color=") {
                color_when = Some(match rest {
                    b"always" => ColorWhen::Always,
                    b"never" => ColorWhen::Never,
                    _ => ColorWhen::Auto,
                });
            } else if long_option(arg, "--left-only") {
                left_only = true;
            } else if long_option(arg, "--right-only") {
                right_only = true;
            } else if bytes == b"-s" || long_option(arg, "--no-patch") {
                no_patch = true;
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(
                    err,
                    "error: unknown option `{}`\nusage: git2 range-diff [<options>] <range1> <range2>",
                    arg.to_string_lossy()
                )?;
                return Ok(129);
            }
            continue;
        }
        revs.push(String::from_utf8_lossy(bytes).into_owned());
    }

    let repo = LocalRepository::discover(cwd)?;
    let (r1, r2) = match revs.as_slice() {
        [single] => {
            if let Some((a, b)) = single.split_once("...") {
                let left = if a.is_empty() { "HEAD" } else { a };
                let right = if b.is_empty() { "HEAD" } else { b };
                (format!("{right}..{left}"), format!("{left}..{right}"))
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "usage: git2 range-diff [<options>] <range1> <range2>")?;
                return Ok(129);
            }
        }
        [r1, r2] => (r1.clone(), r2.clone()),
        [base, r1, r2] => (format!("{base}..{r1}"), format!("{base}..{r2}")),
        _ => {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 range-diff [<options>] <range1> <range2>")?;
            return Ok(129);
        }
    };

    let use_color = match color_when {
        Some(ColorWhen::Always) => true,
        Some(ColorWhen::Never) => false,
        Some(ColorWhen::Auto) | None => std::io::IsTerminal::is_terminal(&std::io::stdout()),
    };

    let out_bytes = compute_range_diff(
        &repo,
        &r1,
        &r2,
        RangeDiffOptions {
            creation_factor,
            dual_color,
            use_color,
            left_only,
            right_only,
            no_patch,
        },
    )?;
    let mut out = std::io::stdout().lock();
    out.write_all(&out_bytes)?;
    Ok(0)
}

/// Compare the before/after tips of `reference` across one operation natively.
///
/// # Errors
///
/// Returns an error if the operation record or commits cannot be read or diffed.
pub fn run_operation(
    cwd: &Path,
    recovery: &RecoveryRepository,
    operation: &str,
    reference: Option<&OsStr>,
) -> Result<i32> {
    let (before, after) = operation_range(recovery, operation, reference)?;
    let repo = LocalRepository::discover(cwd)?;
    let out_bytes = compute_range_diff(
        &repo,
        &format!("{after}..{before}"),
        &format!("{before}..{after}"),
        RangeDiffOptions::default(),
    )?;
    let mut out = std::io::stdout().lock();
    out.write_all(&out_bytes)?;
    Ok(0)
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct RangeDiffOptions {
    pub(crate) creation_factor: usize,
    pub(crate) dual_color: bool,
    pub(crate) use_color: bool,
    pub(crate) left_only: bool,
    pub(crate) right_only: bool,
    pub(crate) no_patch: bool,
}

impl Default for RangeDiffOptions {
    fn default() -> Self {
        Self {
            creation_factor: 60,
            dual_color: true,
            use_color: false,
            left_only: false,
            right_only: false,
            no_patch: false,
        }
    }
}

#[derive(Debug, Clone)]
struct PatchCommit {
    abbrev: String,
    subject: String,
    lines: Vec<Vec<u8>>,
    patch_cost: usize,
}

#[allow(clippy::too_many_lines)]
pub(crate) fn compute_range_diff(
    repo: &LocalRepository,
    range1: &str,
    range2: &str,
    opts: RangeDiffOptions,
) -> Result<Vec<u8>> {
    const INF: i64 = 1_000_000_000;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let shallow_set = shallow::read_shallow_set(repo.common_dir(), repo.object_format())?;
    let abbrev_len = crate::plumbing::rev_parse::configured_abbrev_len(repo);

    let set1 = refs::resolve_revision_set(repo, &[range1])?;
    let set2 = refs::resolve_revision_set(repo, &[range2])?;
    let commits1 = collect_range_commits(&mut reader, &shallow_set, &set1, abbrev_len)?;
    let commits2 = collect_range_commits(&mut reader, &shallow_set, &set2, abbrev_len)?;

    let n1 = commits1.len();
    let n2 = commits2.len();
    if n1 == 0 && n2 == 0 {
        return Ok(Vec::new());
    }

    let dim = n1 + n2;
    let mut cost = vec![vec![0_i64; dim]; dim];

    for row in &mut cost {
        row.fill(INF);
    }

    for (i, c1) in commits1.iter().enumerate() {
        for (j, c2) in commits2.iter().enumerate() {
            cost[i][j] = i64::try_from(line_diff_distance(&c1.lines, &c2.lines)).unwrap_or(INF);
        }
        let del_cost =
            i64::try_from(((c1.patch_cost * opts.creation_factor) / 100).max(1)).unwrap_or(1);
        cost[i][n2 + i] = del_cost;
    }
    for (j, c2) in commits2.iter().enumerate() {
        let add_cost =
            i64::try_from(((c2.patch_cost * opts.creation_factor) / 100).max(1)).unwrap_or(1);
        cost[n1 + j][j] = add_cost;
    }
    for row in cost.iter_mut().take(dim).skip(n1) {
        for cell in row.iter_mut().take(dim).skip(n2) {
            *cell = 0;
        }
    }

    let assignment = hungarian(&cost);
    let mut matched_to_right = vec![None; n1];
    let mut matched_from_left = vec![None; n2];
    for (i, &j) in assignment.iter().enumerate().take(n1) {
        if j < n2 {
            matched_to_right[i] = Some(j);
            matched_from_left[j] = Some(i);
        }
    }

    let w1 = n1.max(1).to_string().len();
    let w2 = n2.max(1).to_string().len();
    let hash_w = commits1
        .iter()
        .chain(commits2.iter())
        .map(|c| c.abbrev.len())
        .max()
        .unwrap_or(7)
        .max(7);
    let dash_hash = "-".repeat(hash_w);

    let mut out = Vec::new();
    let mut next_left = 0_usize;

    for (j, c2) in commits2.iter().enumerate() {
        if let Some(i) = matched_from_left[j] {
            while next_left < i {
                if matched_to_right[next_left].is_none() && !opts.right_only {
                    let c1 = &commits1[next_left];
                    writeln_bytes(
                        &mut out,
                        &format!(
                            "{:>w1$}:  {:<hash_w$} < {}:  {dash_hash} {}",
                            next_left + 1,
                            c1.abbrev,
                            "-".repeat(w2),
                            c1.subject
                        ),
                        opts.use_color.then_some(b"\x1b[31m".as_slice()),
                    );
                }
                next_left += 1;
            }
            if next_left == i {
                next_left += 1;
            }
            let c1 = &commits1[i];
            let diff_hunks = diff_of_diffs(&c1.lines, &c2.lines);
            let sym = if diff_hunks.is_empty() { '=' } else { '!' };
            let subj = if opts.right_only {
                &c2.subject
            } else {
                &c1.subject
            };
            let line = format!(
                "{:>w1$}:  {:<hash_w$} {sym} {:>w2$}:  {:<hash_w$} {}",
                i + 1,
                c1.abbrev,
                j + 1,
                c2.abbrev,
                subj
            );
            let color = if opts.use_color {
                Some(if sym == '=' {
                    b"\x1b[32m".as_slice()
                } else {
                    b"\x1b[33m".as_slice()
                })
            } else {
                None
            };
            writeln_bytes(&mut out, &line, color);
            if !opts.no_patch && !diff_hunks.is_empty() {
                for hline in diff_hunks {
                    out.extend_from_slice(b"    ");
                    if opts.use_color && opts.dual_color {
                        if hline.starts_with(b"+") {
                            out.extend_from_slice(b"\x1b[32m");
                            out.extend_from_slice(&hline);
                            out.extend_from_slice(b"\x1b[m");
                        } else if hline.starts_with(b"-") {
                            out.extend_from_slice(b"\x1b[31m");
                            out.extend_from_slice(&hline);
                            out.extend_from_slice(b"\x1b[m");
                        } else {
                            out.extend_from_slice(&hline);
                        }
                    } else {
                        out.extend_from_slice(&hline);
                    }
                    out.push(b'\n');
                }
            }
        } else if !opts.left_only {
            let line = format!(
                "{}:  {dash_hash} > {:>w2$}:  {:<hash_w$} {}",
                "-".repeat(w1),
                j + 1,
                c2.abbrev,
                c2.subject
            );
            writeln_bytes(
                &mut out,
                &line,
                opts.use_color.then_some(b"\x1b[32m".as_slice()),
            );
        }
    }

    while next_left < n1 {
        if matched_to_right[next_left].is_none() && !opts.right_only {
            let c1 = &commits1[next_left];
            writeln_bytes(
                &mut out,
                &format!(
                    "{:>w1$}:  {:<hash_w$} < {}:  {dash_hash} {}",
                    next_left + 1,
                    c1.abbrev,
                    "-".repeat(w2),
                    c1.subject
                ),
                opts.use_color.then_some(b"\x1b[31m".as_slice()),
            );
        }
        next_left += 1;
    }

    Ok(out)
}

fn writeln_bytes(out: &mut Vec<u8>, s: &str, color: Option<&[u8]>) {
    if let Some(c) = color {
        out.extend_from_slice(c);
        out.extend_from_slice(s.as_bytes());
        out.extend_from_slice(b"\x1b[m\n");
    } else {
        out.extend_from_slice(s.as_bytes());
        out.push(b'\n');
    }
}

fn collect_range_commits(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    set: &RevisionSet,
    abbrev_len: usize,
) -> Result<Vec<PatchCommit>> {
    let mut excluded = BTreeSet::new();
    let mut stack = set.exclude.clone();
    while let Some(oid) = stack.pop() {
        let Ok(c) = refs::peel_to_commit(reader, oid) else {
            continue;
        };
        if !excluded.insert(c) {
            continue;
        }
        let raw = reader.read_expected(c, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        for &p in shallow::effective_parents(c, &commit, shallow_set) {
            stack.push(p);
        }
    }

    let mut ordered = Vec::new();
    let mut seen = BTreeSet::new();
    for &tip in &set.include {
        let c = refs::peel_to_commit(reader, tip)?;
        dfs_post_order(reader, shallow_set, c, &excluded, &mut seen, &mut ordered)?;
    }

    let mut out = Vec::with_capacity(ordered.len());
    for oid in ordered {
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        if commit.parents.len() > 1 {
            continue;
        }
        let subject = commit
            .message
            .split(|&b| b == b'\n')
            .next()
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .unwrap_or_default();
        let abbrev = reader.unique_prefix(oid, abbrev_len);
        let lines = build_normalized_patch(reader, &commit)?;
        let patch_cost = lines.len().max(1);
        out.push(PatchCommit {
            abbrev,
            subject,
            lines,
            patch_cost,
        });
    }
    Ok(out)
}

fn dfs_post_order(
    reader: &mut BoundedReader,
    shallow_set: &BTreeSet<GitOid>,
    oid: GitOid,
    excluded: &BTreeSet<GitOid>,
    seen: &mut BTreeSet<GitOid>,
    out: &mut Vec<GitOid>,
) -> Result<()> {
    if excluded.contains(&oid) || !seen.insert(oid) {
        return Ok(());
    }
    let raw = reader.read_expected(oid, ObjectKind::Commit)?;
    let commit = Commit::parse(&raw)?;
    for &p in shallow::effective_parents(oid, &commit, shallow_set) {
        dfs_post_order(reader, shallow_set, p, excluded, seen, out)?;
    }
    out.push(oid);
    Ok(())
}

fn build_normalized_patch(reader: &mut BoundedReader, commit: &Commit) -> Result<Vec<Vec<u8>>> {
    let mut lines: Vec<Vec<u8>> = Vec::new();
    let mut author_line = b"## Metadata ##\nAuthor: ".to_vec();
    let _ = &mut author_line;
    lines.push(b"## Metadata ##".to_vec());
    let mut auth = b"Author: ".to_vec();
    auth.extend_from_slice(commit.author.name.as_slice());
    auth.extend_from_slice(b" <");
    auth.extend_from_slice(commit.author.email.as_slice());
    auth.extend_from_slice(b">");
    lines.push(auth);
    lines.push(Vec::new());
    lines.push(b" ## Commit message ##".to_vec());
    let raw_msg = commit
        .message
        .strip_suffix(b"\n")
        .unwrap_or(&commit.message);
    for l in raw_msg.split(|&b| b == b'\n') {
        let mut msg = b"    ".to_vec();
        msg.extend_from_slice(l);
        lines.push(msg);
    }
    lines.push(Vec::new());

    let spec = crate::pathspec::Pathspec::default();
    let new_map = crate::diff::tree_path_ids(commit.tree, reader, &spec)?;
    let old_map = if let Some(&p) = commit.parents.first() {
        let prow = reader.read_expected(p, ObjectKind::Commit)?;
        let pc = Commit::parse(&prow)?;
        crate::diff::tree_path_ids(pc.tree, reader, &spec)?
    } else {
        BTreeMap::new()
    };

    let mut all_paths = BTreeSet::new();
    for k in old_map.keys().chain(new_map.keys()) {
        all_paths.insert(k.clone());
    }

    for path in all_paths {
        let old_entry = old_map.get(&path).copied();
        let new_entry = new_map.get(&path).copied();
        if old_entry == new_entry {
            continue;
        }
        let mut hdr = b" ## ".to_vec();
        hdr.extend_from_slice(path.as_slice());
        if old_entry.is_none() {
            hdr.extend_from_slice(b" (new)");
        } else if new_entry.is_none() {
            hdr.extend_from_slice(b" (deleted)");
        }
        hdr.extend_from_slice(b" ##");
        lines.push(hdr);

        let old_bytes = match old_entry {
            Some((_, oid)) => reader.read_expected(oid, ObjectKind::Blob)?,
            None => Vec::new(),
        };
        let new_bytes = match new_entry {
            Some((_, oid)) => reader.read_expected(oid, ObjectKind::Blob)?,
            None => Vec::new(),
        };
        for hunk in crate::diff::collect_hunks(&old_bytes, &new_bytes)? {
            lines.push(b"@@".to_vec());
            for (kind, content) in hunk.lines {
                let mut l = Vec::with_capacity(content.len() + 1);
                match kind {
                    DiffLineKind::Context => l.push(b' '),
                    DiffLineKind::Add => l.push(b'+'),
                    DiffLineKind::Remove => l.push(b'-'),
                }
                let trimmed = content.strip_suffix(b"\n").unwrap_or(&content);
                l.extend_from_slice(trimmed);
                lines.push(l);
            }
        }
    }
    Ok(lines)
}

fn line_diff_distance(a: &[Vec<u8>], b: &[Vec<u8>]) -> usize {
    let mut a_buf = Vec::new();
    for l in a {
        a_buf.extend_from_slice(l);
        a_buf.push(b'\n');
    }
    let mut b_buf = Vec::new();
    for l in b {
        b_buf.extend_from_slice(l);
        b_buf.push(b'\n');
    }
    let input = InternedInput::new(sources::byte_lines(&a_buf), sources::byte_lines(&b_buf));
    let diff = Diff::compute(Algorithm::Myers, &input);
    (diff.count_additions() + diff.count_removals()) as usize
}

fn diff_of_diffs(a: &[Vec<u8>], b: &[Vec<u8>]) -> Vec<Vec<u8>> {
    struct Collector<'a> {
        a: &'a [Vec<u8>],
        out: Vec<Vec<u8>>,
    }
    impl ConsumeHunk for &mut Collector<'_> {
        type Out = ();
        fn consume_hunk(
            &mut self,
            header: HunkHeader,
            lines: &[(DiffLineKind, &[u8])],
        ) -> std::io::Result<()> {
            let mut cur_header: Option<&[u8]> = None;
            let start = header.before_hunk_start.saturating_sub(1) as usize;
            for line in self.a[..start.min(self.a.len())].iter().rev() {
                if line.trim_ascii_start().starts_with(b"## ") {
                    cur_header = Some(line.as_slice());
                    break;
                }
            }
            if let Some(h) = cur_header {
                let mut hdr = b"@@ ".to_vec();
                let trimmed = h.trim_ascii_start();
                let inner = trimmed
                    .strip_prefix(b"## ")
                    .unwrap_or(trimmed)
                    .strip_suffix(b" ##")
                    .unwrap_or(trimmed);
                hdr.extend_from_slice(inner);
                self.out.push(hdr);
            }
            for (kind, text) in lines {
                let mut row = Vec::with_capacity(text.len() + 1);
                match kind {
                    DiffLineKind::Context => row.push(b' '),
                    DiffLineKind::Add => row.push(b'+'),
                    DiffLineKind::Remove => row.push(b'-'),
                }
                row.extend_from_slice(text.strip_suffix(b"\n").unwrap_or(text));
                self.out.push(row);
            }
            Ok(())
        }
        fn finish(self) {}
    }

    if a == b {
        return Vec::new();
    }
    let mut a_buf = Vec::new();
    for l in a {
        a_buf.extend_from_slice(l);
        a_buf.push(b'\n');
    }
    let mut b_buf = Vec::new();
    for l in b {
        b_buf.extend_from_slice(l);
        b_buf.push(b'\n');
    }
    let input = InternedInput::new(sources::byte_lines(&a_buf), sources::byte_lines(&b_buf));
    let mut diff = Diff::compute(Algorithm::Myers, &input);
    diff.postprocess_lines(&input);

    let mut col = Collector { a, out: Vec::new() };
    let _ = UnifiedDiff::new(&diff, &input, &mut col, ContextSize::symmetrical(3)).consume();
    col.out
}

/// Exact O(N^3) Hungarian minimum-weight assignment for a square cost matrix.
fn hungarian(cost: &[Vec<i64>]) -> Vec<usize> {
    let n = cost.len();
    if n == 0 {
        return Vec::new();
    }
    let mut u = vec![0_i64; n + 1];
    let mut v = vec![0_i64; n + 1];
    let mut p = vec![0_usize; n + 1];
    let mut way = vec![0_usize; n + 1];

    for i in 1..=n {
        p[0] = i;
        let mut j0 = 0_usize;
        let mut minv = vec![i64::MAX; n + 1];
        let mut used = vec![false; n + 1];
        loop {
            used[j0] = true;
            let i0 = p[j0];
            let mut delta = i64::MAX;
            let mut j1 = 0_usize;
            for j in 1..=n {
                if !used[j] {
                    let cur = cost[i0 - 1][j - 1] - u[i0] - v[j];
                    if cur < minv[j] {
                        minv[j] = cur;
                        way[j] = j0;
                    }
                    if minv[j] < delta {
                        delta = minv[j];
                        j1 = j;
                    }
                }
            }
            for j in 0..=n {
                if used[j] {
                    u[p[j]] += delta;
                    v[j] -= delta;
                } else {
                    minv[j] -= delta;
                }
            }
            j0 = j1;
            if p[j0] == 0 {
                break;
            }
        }
        loop {
            let j1 = way[j0];
            p[j0] = p[j1];
            j0 = j1;
            if j0 == 0 {
                break;
            }
        }
    }

    let mut ans = vec![0_usize; n];
    for j in 1..=n {
        if p[j] > 0 {
            ans[p[j] - 1] = j - 1;
        }
    }
    ans
}

fn operation_range(
    recovery: &RecoveryRepository,
    operation: &str,
    reference: Option<&OsStr>,
) -> Result<(GitOid, GitOid)> {
    let store = recovery.store();
    let prefix = IdPrefix::parse(operation.as_bytes())?;
    let operation_id = store.resolve_prefix(RecordKind::Operation, &prefix)?;
    let record = store.read_operation(operation_id)?;
    let before_view = store.read_view(record.before)?;
    let after_view = store.read_view(record.after)?;
    let format = before_view.object_format;
    if after_view.object_format != format {
        return Err(Error::CorruptRecovery(
            "operation links views with different object formats".to_owned(),
        ));
    }

    let full_ref = match reference {
        Some(raw) => resolve_reference_name(&before_view, raw)?,
        None => refs::direct_head_symref(&before_view.head).ok_or_else(|| {
            Error::UnsupportedRepository(format!(
                "operation {operation_id} has a detached HEAD in its before view; specify a <ref>"
            ))
        })?,
    };

    let objects = ObjectStore::open(recovery.git_dir())?;
    if objects.object_format() != format {
        return Err(Error::UnsupportedRepository(format!(
            "operation views use {format} but the repository object database uses {}",
            objects.object_format()
        )));
    }
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;

    let before = reference_commit_in_view(&before_view, &full_ref, "before", &mut reader)?;
    let after = reference_commit_in_view(&after_view, &full_ref, "after", &mut reader)?;
    if before == after {
        return Err(Error::UnsupportedRepository(format!(
            "operation did not change {}",
            escape_path_bytes(full_ref.as_slice())
        )));
    }
    Ok((before, after))
}

fn validate_passthrough_args(args: &[OsString]) -> Result<()> {
    for arg in crate::options::option_segment(args) {
        let bytes = arg.as_bytes();
        let forbidden = contains_ascii_case_insensitive(bytes, b"ext::")
            || crate::options::long_option(arg, "--upload-pack")
            || crate::options::long_option(arg, "--receive-pack")
            || crate::options::long_option(arg, "--exec");
        if forbidden {
            return Err(Error::UnsupportedRepository(format!(
                "range-diff argument {} could execute a program or reach the network; refusing",
                escape_path_bytes(bytes)
            )));
        }
    }
    Ok(())
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn resolve_reference_name(view: &View, raw: &OsStr) -> Result<BString> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(Error::UnsupportedRepository(
            "the range-diff --op reference cannot be empty".to_owned(),
        ));
    }
    if bytes == b"HEAD" {
        return refs::direct_head_symref(&view.head).ok_or_else(|| {
            Error::UnsupportedRepository(
                "HEAD is detached in the operation's before view; specify a branch or tag"
                    .to_owned(),
            )
        });
    }
    if bytes.starts_with(b"refs/") {
        return Ok(BString::from(bytes));
    }

    let branch = prefixed(b"refs/heads/", bytes);
    let tag = prefixed(b"refs/tags/", bytes);
    let branch_present = refs::lookup_ref_in_view(view, branch.as_slice())?
        .resolved_oid
        .is_some();
    let tag_present = refs::lookup_ref_in_view(view, tag.as_slice())?
        .resolved_oid
        .is_some();
    match (branch_present, tag_present) {
        (true, true) => Err(Error::UnsupportedRepository(format!(
            "ambiguous reference {}: matches both a branch and a tag",
            escape_path_bytes(bytes)
        ))),
        (true, false) => Ok(branch),
        (false, true) => Ok(tag),
        (false, false) => Ok(BString::from(bytes)),
    }
}

fn prefixed(prefix: &[u8], name: &[u8]) -> BString {
    let mut out = Vec::with_capacity(prefix.len() + name.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(name);
    BString::from(out)
}

fn reference_commit_in_view(
    view: &View,
    full_ref: &[u8],
    label: &str,
    reader: &mut BoundedReader,
) -> Result<GitOid> {
    let lookup = refs::lookup_ref_in_view(view, full_ref)?;
    let oid = lookup.resolved_oid.ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "reference {} is absent from the operation's {label} view",
            escape_path_bytes(full_ref)
        ))
    })?;
    refs::peel_to_commit(reader, oid).map_err(|error| match error {
        Error::ObjectNotFound(missing) => Error::UnsupportedRepository(format!(
            "commit {missing} needed by the operation's {label} view is no longer in the object database; git2 retention keeps objects reachable from views, so it may have been pruned externally"
        )),
        other => other,
    })
}
