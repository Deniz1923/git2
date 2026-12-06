//! Shared Git reference lookup, validation, D/F checking, and revision resolution helpers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;

use bstr::{BString, ByteSlice};

use crate::object::{Commit, GitOid, ObjectFormat, ObjectKind, Tag};
use crate::paths::{PathEntryKind, checked_split};
use crate::recovery::{MAX_CAS_BYTES, View};
use crate::repository::LocalRepository;
use crate::reset::{resolve_ref_chain, trim_newline};
use crate::restore::split_refs;
use crate::store::BoundedReader;
use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

const MAX_ANCESTOR_VISIT: usize = 1_000_000;
const MAX_TAG_PEEL_HOPS: usize = 32;
const MAX_SYMREF_HOPS: usize = 32;

/// Resolved state of one Git reference inside a captured [`View`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ViewRefLookup {
    pub(crate) loose_bytes: Option<BString>,
    pub(crate) packed_oid: Option<GitOid>,
    pub(crate) resolved_oid: Option<GitOid>,
}

/// Return true for Git's uppercase pseudo-refs (`ORIG_HEAD`, `FETCH_HEAD`, `MERGE_HEAD`, ...).
pub(crate) fn is_pseudo_ref(name: &[u8]) -> bool {
    !name.is_empty()
        && name != b"HEAD"
        && name
            .iter()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_')
}

/// Validate a short branch or tag name and return its canonical `refs/<kind>/<name>` path.
pub(crate) fn validate_short_ref_name(kind: &str, name: &str, prefix: &str) -> Result<BString> {
    if name.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{kind} name cannot be empty"
        )));
    }
    if name.starts_with('-') {
        return Err(Error::UnsupportedRepository(format!(
            "{kind} name cannot start with '-' ({name:?})"
        )));
    }
    if prefix == "refs/heads/" && name == "HEAD" {
        return Err(Error::UnsupportedRepository(
            "branch name \"HEAD\" is forbidden".to_owned(),
        ));
    }
    if name.as_bytes().ends_with(b".lock") || name.contains(".lock/") {
        return Err(Error::UnsupportedRepository(format!(
            "invalid {kind} name {name:?}"
        )));
    }
    let full = format!("{prefix}{name}");
    checked_split(full.as_bytes())?;
    gix::validate::reference::name(full.as_bytes().as_bstr())
        .map_err(|_| Error::UnsupportedRepository(format!("invalid {kind} name {name:?}")))?;
    Ok(BString::from(full))
}

/// Resolve a reference in `view` across loose refs (including symbolic chains) and `packed-refs`.
pub(crate) fn lookup_ref_in_view(view: &View, full_ref: &[u8]) -> Result<ViewRefLookup> {
    let (packed, loose) = split_refs(&view.refs);
    let loose_bytes = loose.get(full_ref.as_bstr()).cloned();
    let packed_oid = packed
        .as_deref()
        .map(|bytes| find_packed_ref_oid(bytes.as_slice(), full_ref, view.object_format))
        .transpose()?
        .flatten();

    let resolved_oid = if loose_bytes.is_some() {
        let mut current = BString::from(full_ref);
        let mut found = None;
        for hop in 0..MAX_SYMREF_HOPS {
            if let Some(raw) = loose.get(&current) {
                let trimmed = trim_newline(raw.as_slice());
                if let Some(next) = trimmed.strip_prefix(b"ref: ") {
                    if hop + 1 == MAX_SYMREF_HOPS {
                        return Err(Error::UnsupportedRepository(
                            "symbolic reference exceeds maximum indirection depth".to_owned(),
                        ));
                    }
                    current = BString::from(next);
                    continue;
                }
                found = Some(GitOid::from_hex(trimmed)?);
                break;
            }
            found = packed
                .as_deref()
                .map(|bytes| {
                    find_packed_ref_oid(bytes.as_slice(), current.as_slice(), view.object_format)
                })
                .transpose()?
                .flatten();
            break;
        }
        found
    } else {
        packed_oid
    };

    Ok(ViewRefLookup {
        loose_bytes,
        packed_oid,
        resolved_oid,
    })
}

/// Follow symbolic refs in `view` from `target_ref` and return the final ref name and object.
pub(crate) fn resolve_view_ref(
    view: &View,
    target_ref: &[u8],
) -> Result<(BString, Option<GitOid>)> {
    let (_, loose) = split_refs(&view.refs);
    let mut current = BString::from(target_ref);
    for _ in 0..MAX_SYMREF_HOPS {
        let lookup = lookup_ref_in_view(view, current.as_slice())?;
        if let Some(raw) = loose.get(current.as_bstr()) {
            let trimmed = trim_newline(raw.as_slice());
            if let Some(next) = trimmed.strip_prefix(b"ref: ") {
                current = BString::from(next);
                continue;
            }
        }
        return Ok((current, lookup.resolved_oid));
    }
    Err(Error::UnsupportedRepository(
        "symbolic reference exceeds maximum indirection depth".to_owned(),
    ))
}

/// Return the resolved symbolic ref path (`refs/...`) of `view.head`, or `None` when detached.
pub(crate) fn view_head_target_ref(view: &View) -> Result<Option<BString>> {
    let trimmed = trim_newline(view.head.as_slice());
    let Some(target) = trimmed.strip_prefix(b"ref: ") else {
        return Ok(None);
    };
    let (_, loose) = split_refs(&view.refs);
    let mut current = BString::from(target);
    for _ in 0..MAX_SYMREF_HOPS {
        if let Some(raw) = loose.get(&current)
            && let Some(next) = trim_newline(raw.as_slice()).strip_prefix(b"ref: ")
        {
            current = BString::from(next);
            continue;
        }
        return Ok(Some(current));
    }
    Err(Error::UnsupportedRepository(
        "symbolic HEAD exceeds maximum indirection depth".to_owned(),
    ))
}

/// Return the raw direct symbolic ref immediately stored in `.git/HEAD` (one hop, matching Git).
pub(crate) fn direct_head_symref(raw_head: &[u8]) -> Option<BString> {
    trim_newline(raw_head)
        .strip_prefix(b"ref: ")
        .map(BString::from)
}

/// List all loose symbolic refs in `view.refs` whose immediate target equals `target_ref`.
pub(crate) fn find_loose_symrefs_targeting(view: &View, target_ref: &[u8]) -> Vec<BString> {
    let mut callers = Vec::new();
    for (name, val) in &view.refs {
        if name.as_slice() == b"packed-refs" || name.as_slice() == b"logs/refs/stash" {
            continue;
        }
        if let Some(target) = trim_newline(val.as_slice()).strip_prefix(b"ref: ")
            && target == target_ref
        {
            callers.push(name.clone());
        }
    }
    callers
}

/// Read all refs under `prefix` (e.g. `b"refs/heads/"`) from the repository's ref backend.
pub(crate) fn read_refs_with_prefix(
    repo: &LocalRepository,
    prefix: &[u8],
) -> Result<BTreeMap<BString, GitOid>> {
    let format = repo.object_format();
    let meta = repo.meta_root()?;
    let mut out = BTreeMap::new();
    if repo.ref_storage() == crate::recovery::RefStorage::Reftable {
        let view = repo.live_ref_view()?;
        for (name, _) in &view.refs {
            if name.as_slice() == b"logs/refs/stash" || name.as_slice() == b"packed-refs" {
                continue;
            }
            let Some(short) = name.as_slice().strip_prefix(prefix) else {
                continue;
            };
            if let Some(oid) = lookup_ref_in_view(&view, name.as_slice())?.resolved_oid {
                out.insert(BString::from(short), oid);
            }
        }
        return Ok(out);
    }
    if let Some(packed) = meta.read_file_raw(b"packed-refs", MAX_CAS_BYTES as u64)? {
        for entry in gix::refs::packed::Iter::new(&packed, format.to_gix()).map_err(|error| {
            Error::UnsupportedRepository(format!("invalid packed-refs: {error}"))
        })? {
            let reference = entry.map_err(|error| {
                Error::UnsupportedRepository(format!("corrupt packed-refs entry: {error}"))
            })?;
            let full_bytes = reference.name.as_bstr().as_bytes();
            if let Some(short) = full_bytes.strip_prefix(prefix) {
                let oid = GitOid::from_hex(reference.target.as_bytes())?;
                out.insert(BString::from(short), oid);
            }
        }
    }

    let loose_dir = prefix.strip_suffix(b"/").unwrap_or(prefix);
    let mut stack = vec![BString::from(loose_dir)];
    while let Some(dir) = stack.pop() {
        let entries = match meta.list_dir_entries(dir.as_slice()) {
            Ok(entries) => entries,
            Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for (name, kind) in entries {
            let mut rel = dir.clone();
            rel.push(b'/');
            rel.extend_from_slice(name.as_slice());
            match kind {
                PathEntryKind::Directory => stack.push(rel),
                PathEntryKind::Regular => {
                    if name.ends_with(b".lock") {
                        continue;
                    }
                    let (_, oid) = resolve_ref_chain(&meta, rel.as_slice(), format)?;
                    if let (Some(short), Some(oid)) = (rel.strip_prefix(prefix), oid) {
                        out.insert(BString::from(short), oid);
                    }
                }
                PathEntryKind::Executable | PathEntryKind::Symlink | PathEntryKind::Other => {
                    return Err(Error::UnsupportedRepository(format!(
                        "unsupported Git ref entry at {}",
                        escape_path_bytes(rel.as_slice())
                    )));
                }
            }
        }
    }
    Ok(out)
}

/// Collect every full ref name present as a loose ref or in `packed-refs` inside `view`.
pub(crate) fn collect_view_ref_names(view: &View) -> Result<BTreeSet<BString>> {
    let mut names = BTreeSet::new();
    for (name, val) in &view.refs {
        if name.as_slice() == b"logs/refs/stash" {
            continue;
        }
        if name.as_slice() == b"packed-refs" {
            for entry in gix::refs::packed::Iter::new(val.as_slice(), view.object_format.to_gix())
                .map_err(|error| {
                Error::UnsupportedRepository(format!("invalid packed-refs: {error}"))
            })? {
                let reference = entry.map_err(|error| {
                    Error::UnsupportedRepository(format!("corrupt packed-refs entry: {error}"))
                })?;
                names.insert(BString::from(reference.name.as_bstr().as_bytes()));
            }
        } else {
            names.insert(name.clone());
        }
    }
    Ok(names)
}

/// Refuse `candidate` if any existing ref (excluding `ignore`) collides via directory/file nesting.
pub(crate) fn check_ref_df_conflict(
    existing: &BTreeSet<BString>,
    candidate: &[u8],
    ignore: Option<&[u8]>,
) -> Result<()> {
    for ref_name in existing {
        let other = ref_name.as_slice();
        if ignore == Some(other) {
            continue;
        }
        let nested_under_other =
            candidate.starts_with(other) && candidate.get(other.len()).copied() == Some(b'/');
        let ancestor_of_other =
            other.starts_with(candidate) && other.get(candidate.len()).copied() == Some(b'/');
        if nested_under_other || ancestor_of_other {
            return Err(Error::UnsupportedRepository(format!(
                "reference {} conflicts with existing reference {}",
                escape_path_bytes(candidate),
                escape_path_bytes(other),
            )));
        }
    }
    Ok(())
}

/// Outcome of removing one entry from `packed-refs`.
pub(crate) enum PackedRefRemoval {
    NotFound,
    Emptied,
    Updated(BString),
}

/// Plan data returned by [`plan_ref_deletion`].
pub(crate) struct DeletedRefPlan {
    pub(crate) refs: Vec<(BString, BString)>,
    pub(crate) actions: Vec<crate::transaction::Action>,
    pub(crate) resolved_oid: GitOid,
}

/// Remove `target_ref` (and any immediately following peeled `^<oid>` line) from `packed-refs`.
pub(crate) fn remove_packed_ref(
    packed_bytes: &[u8],
    target_ref: &[u8],
) -> Result<PackedRefRemoval> {
    let mut out = Vec::with_capacity(packed_bytes.len());
    let mut found = false;
    let mut skipping_peeled = false;
    let mut remaining_entries = 0_usize;

    for raw_line in packed_bytes.split_inclusive(|&byte| byte == b'\n') {
        let trimmed = trim_newline(raw_line);
        if skipping_peeled && trimmed.starts_with(b"^") {
            continue;
        }
        skipping_peeled = false;

        if trimmed.is_empty() || trimmed.starts_with(b"#") || trimmed.starts_with(b"^") {
            out.extend_from_slice(raw_line);
            continue;
        }
        let Some(space) = trimmed.iter().position(|&byte| byte == b' ') else {
            return Err(Error::UnsupportedRepository(
                "malformed entry in packed-refs".to_owned(),
            ));
        };
        let oid_part = &trimmed[..space];
        GitOid::from_hex(oid_part)?;
        let ref_part = &trimmed[space + 1..];
        if ref_part == target_ref {
            found = true;
            skipping_peeled = true;
            continue;
        }
        remaining_entries += 1;
        out.extend_from_slice(raw_line);
    }

    if !found {
        return Ok(PackedRefRemoval::NotFound);
    }
    if remaining_entries == 0 {
        Ok(PackedRefRemoval::Emptied)
    } else {
        Ok(PackedRefRemoval::Updated(BString::from(out)))
    }
}

/// Remove `target_ref` from `packed_map` / loose `refs` inside a live `View`, returning rebuilt refs
/// and planned actions (`RemoveRef` and/or `WritePackedRefs`).
pub(crate) fn plan_ref_deletion(view: &View, full_ref: &[u8]) -> Result<DeletedRefPlan> {
    let lookup = lookup_ref_in_view(view, full_ref)?;
    let resolved_oid = lookup.resolved_oid.ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "reference {} does not exist",
            escape_path_bytes(full_ref)
        ))
    })?;

    let (mut packed, mut loose) = split_refs(&view.refs);
    let mut actions = Vec::new();
    if let Some(expected_before) = loose.remove(full_ref.as_bstr()) {
        actions.push(crate::transaction::Action::RemoveRef {
            name: BString::from(full_ref),
            expected_before,
        });
    }
    if let Some(current_packed) = packed.as_ref() {
        let updated_packed = match remove_packed_ref(current_packed.as_slice(), full_ref)? {
            PackedRefRemoval::NotFound => None,
            PackedRefRemoval::Emptied => Some(None),
            PackedRefRemoval::Updated(bytes) => Some(Some(bytes)),
        };
        if let Some(target_packed) = updated_packed {
            actions.push(crate::transaction::Action::WritePackedRefs {
                expected_before: Some(current_packed.clone()),
                target: target_packed.clone(),
            });
            packed = target_packed;
        }
    }

    Ok(DeletedRefPlan {
        refs: crate::reset::rebuild_refs(packed, loose),
        actions,
        resolved_oid,
    })
}

/// Follow annotated tag objects up to [`MAX_TAG_PEEL_HOPS`] times to reach a commit OID.
pub(crate) fn peel_to_commit(reader: &mut BoundedReader, mut oid: GitOid) -> Result<GitOid> {
    for _ in 0..MAX_TAG_PEEL_HOPS {
        let obj = reader.read(oid)?;
        match obj.kind {
            ObjectKind::Commit => return Ok(oid),
            ObjectKind::Tag => {
                let tag = Tag::parse(&obj.data)?;
                oid = tag.object;
            }
            other => {
                return Err(Error::UnsupportedRepository(format!(
                    "object {oid} is a {other}, expected commit"
                )));
            }
        }
    }
    Err(Error::UnsupportedRepository(
        "annotated tag chain exceeds maximum indirection depth".to_owned(),
    ))
}

/// A revision set expressed as positive and negative endpoints, like `git rev-parse` output.
///
/// `include` holds the objects to walk from and `exclude` holds the objects whose reachable
/// history is removed, matching the `^`-prefixed entries Git prints for ranges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevisionSet {
    /// Objects whose history is included.
    pub include: Vec<GitOid>,
    /// Objects whose history is excluded.
    pub exclude: Vec<GitOid>,
}

/// Resolve one revision expression to a single object.
///
/// This accepts Git's full single-object grammar, including `@`, full and remote-tracking ref
/// names, `^`/`~` navigation, peel suffixes, reflog selectors, upstream/push tracking refs,
/// `<rev>:<path>`, index lookups, and `:/<regex>` message search. A short name that names both a
/// branch and a tag is refused instead of silently choosing one. Ranges are refused; use
/// [`resolve_revision_set`] for them.
///
/// When `peel_commit` is true, annotated tags are peeled and the result must be a commit. When it
/// is false, the object named by the expression is returned unchanged.
///
/// # Errors
///
/// Returns an error for an empty or unknown revision, a range passed to this single-object API, an
/// unborn `HEAD`, a short name that is both a branch and a tag, or a `peel_commit` result that is
/// not a commit.
pub fn resolve_revision_oid(
    repo: &LocalRepository,
    rev: &str,
    peel_commit: bool,
) -> Result<GitOid> {
    let objects = crate::store::ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    resolve_revision_oid_with_reader(repo, &mut reader, rev, peel_commit)
}

pub(crate) fn resolve_revision_oid_with_reader(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    rev: &str,
    peel_commit: bool,
) -> Result<GitOid> {
    let candidate = prepare_revision_expression(repo, rev)?;
    let spec = repo
        .inner
        .rev_parse(candidate.as_bytes().as_bstr())
        .map_err(|error| revision_error(repo, rev, error))?;
    let oid = spec.single().ok_or_else(|| {
        Error::UnsupportedRepository(format!(
            "revision {rev:?} names a range, not a single object; use the revision-set API"
        ))
    })?;
    let oid = GitOid::from_raw(oid.detach().as_slice(), repo.object_format())?;
    if peel_commit {
        peel_to_commit(reader, oid)
    } else {
        Ok(oid)
    }
}

/// Resolve one or more revision arguments into included and excluded endpoints.
///
/// Each argument may be a single revision, `^A`, `A^@`, `A^!`, `A..B`, `A...B`, or an omitted range
/// side. For `A...B`, both endpoints are included and every merge base is excluded, matching Git.
///
/// # Errors
///
/// Returns an error if any argument is unknown, malformed, ambiguous between a branch and a tag,
/// or does not describe commits when parents or merge bases are required.
pub fn resolve_revision_set(repo: &LocalRepository, args: &[&str]) -> Result<RevisionSet> {
    let mut set = RevisionSet::default();
    for arg in args {
        let candidate = prepare_revision_expression(repo, arg)?;
        let spec = repo
            .inner
            .rev_parse(candidate.as_bytes().as_bstr())
            .map_err(|error| revision_error(repo, arg, error))?
            .detach();
        match spec {
            gix::revision::plumbing::Spec::Include(id) => push_unique(&mut set.include, repo, id)?,
            gix::revision::plumbing::Spec::Exclude(id) => push_unique(&mut set.exclude, repo, id)?,
            gix::revision::plumbing::Spec::Range { from, to } => {
                push_unique(&mut set.include, repo, to)?;
                push_unique(&mut set.exclude, repo, from)?;
            }
            gix::revision::plumbing::Spec::Merge { theirs, ours } => {
                push_unique(&mut set.include, repo, theirs)?;
                push_unique(&mut set.include, repo, ours)?;
                let their_commit = peel_gix_object_to_commit(repo, theirs)?;
                let our_commit = peel_gix_object_to_commit(repo, ours)?;
                let bases = repo
                    .inner
                    .merge_bases_many(their_commit, &[our_commit])
                    .map_err(|error| {
                        Error::UnsupportedRepository(format!(
                            "cannot compute merge base for {arg:?}: {error}"
                        ))
                    })?;
                for base in bases {
                    push_unique(&mut set.exclude, repo, base.detach())?;
                }
            }
            gix::revision::plumbing::Spec::IncludeOnlyParents(id) => {
                for parent in gix_commit_parents(repo, id)? {
                    push_unique(&mut set.include, repo, parent)?;
                }
            }
            gix::revision::plumbing::Spec::ExcludeParents(id) => {
                push_unique(&mut set.include, repo, id)?;
                for parent in gix_commit_parents(repo, id)? {
                    push_unique(&mut set.exclude, repo, parent)?;
                }
            }
        }
    }
    Ok(set)
}

fn push_unique(out: &mut Vec<GitOid>, repo: &LocalRepository, id: gix::ObjectId) -> Result<()> {
    let oid = GitOid::from_raw(id.as_slice(), repo.object_format())?;
    if !out.contains(&oid) {
        out.push(oid);
    }
    Ok(())
}

fn gix_commit_parents(repo: &LocalRepository, id: gix::ObjectId) -> Result<Vec<gix::ObjectId>> {
    let commit_id = peel_gix_object_to_commit(repo, id)?;
    let shallow = repo.shallow_set()?;
    let oid = GitOid::from_raw(commit_id.as_slice(), repo.object_format())?;
    if shallow.contains(&oid) {
        return Ok(Vec::new());
    }
    let commit = repo.inner.find_commit(commit_id).map_err(|error| {
        Error::UnsupportedRepository(format!("cannot read commit {id}: {error}"))
    })?;
    Ok(commit.parent_ids().map(gix::Id::detach).collect())
}

fn peel_gix_object_to_commit(repo: &LocalRepository, id: gix::ObjectId) -> Result<gix::ObjectId> {
    let object = repo.inner.find_object(id).map_err(|error| {
        Error::UnsupportedRepository(format!("cannot read object {id}: {error}"))
    })?;
    let object = if object.kind == gix::object::Kind::Tag {
        object.peel_tags_to_end().map_err(|error| {
            Error::UnsupportedRepository(format!("cannot peel tag {id}: {error}"))
        })?
    } else {
        object
    };
    if object.kind != gix::object::Kind::Commit {
        return Err(Error::UnsupportedRepository(format!(
            "object {id} is a {}, expected commit",
            gix_kind_name(object.kind)
        )));
    }
    Ok(object.id)
}

fn gix_kind_name(kind: gix::object::Kind) -> &'static str {
    match kind {
        gix::object::Kind::Blob => "blob",
        gix::object::Kind::Tree => "tree",
        gix::object::Kind::Commit => "commit",
        gix::object::Kind::Tag => "tag",
    }
}

fn revision_error(repo: &LocalRepository, rev: &str, error: impl std::fmt::Display) -> Error {
    if looks_like_head(rev) {
        let unborn = if repo.ref_storage() == crate::recovery::RefStorage::Reftable {
            repo.live_ref_view().ok().and_then(|view| {
                let trimmed = trim_newline(view.head.as_slice());
                let target = trimmed.strip_prefix(b"ref: ")?;
                match resolve_view_ref(&view, target) {
                    Ok((_, None)) => Some(BString::from(target)),
                    _ => None,
                }
            })
        } else {
            repo.inner.head().ok().and_then(|head| {
                if head.is_unborn() {
                    head.referent_name()
                        .map(|name| BString::from(name.as_bstr().as_bytes().to_vec()))
                } else {
                    None
                }
            })
        };
        if let Some(name) = unborn {
            return Error::UnsupportedRepository(format!(
                "current branch {} does not have any commits yet",
                String::from_utf8_lossy(name.as_slice())
            ));
        }
    }
    Error::UnsupportedRepository(format!("unknown revision {rev:?}: {error}"))
}

fn looks_like_head(rev: &str) -> bool {
    rev == "HEAD"
        || rev == "@"
        || rev.starts_with("HEAD~")
        || rev.starts_with("HEAD^")
        || rev.starts_with("HEAD@")
}

/// Refuse a short name that Git would silently disambiguate between a branch and a tag.
fn refuse_ambiguous_short_name(repo: &LocalRepository, rev: &str) -> Result<()> {
    let Some(anchor) = revision_anchor(rev) else {
        return Ok(());
    };
    if anchor.starts_with("refs/") || is_full_oid(anchor, repo.object_format()) {
        return Ok(());
    }
    let branch = format!("refs/heads/{anchor}");
    let tag = format!("refs/tags/{anchor}");
    let branch_exists = repo_ref_exists(repo, &branch)?;
    let tag_exists = repo_ref_exists(repo, &tag)?;
    if branch_exists && tag_exists {
        return Err(Error::UnsupportedRepository(format!(
            "ambiguous revision {anchor:?} matches both a branch and a tag"
        )));
    }
    Ok(())
}

fn revision_anchor(rev: &str) -> Option<&str> {
    let rest = rev.strip_prefix('^').unwrap_or(rev);
    if rest.is_empty() || rest.starts_with('@') || rest.starts_with(':') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut end = bytes.len();
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'^' | b'~' | b':' => {
                end = index;
                break;
            }
            b'@' if bytes.get(index + 1) == Some(&b'{') => {
                end = index;
                break;
            }
            _ => {}
        }
    }
    let anchor = &rest[..end];
    (!anchor.is_empty()).then_some(anchor)
}

fn is_full_oid(value: &str, format: ObjectFormat) -> bool {
    value.len() == format.hex_len() && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Resolve abbreviated OIDs, branch/tag ambiguity, and tag-navigation peeling for one revision
/// expression, including both sides of `A..B` and `A...B`.
fn prepare_revision_expression(repo: &LocalRepository, rev: &str) -> Result<String> {
    let candidate = if let Some((separator, position)) = range_separator(rev) {
        let left = &rev[..position];
        let right = &rev[position + separator.len()..];
        let left = if left.is_empty() {
            String::new()
        } else {
            prepare_revision_anchor(repo, left)?
        };
        let right = if right.is_empty() {
            String::new()
        } else {
            prepare_revision_anchor(repo, right)?
        };
        format!("{left}{separator}{right}")
    } else {
        prepare_revision_anchor(repo, rev)?
    };
    Ok(insert_tag_peel_for_navigation(repo, &candidate).unwrap_or(candidate))
}

fn prepare_revision_anchor(repo: &LocalRepository, rev: &str) -> Result<String> {
    if repo.ref_storage() == crate::recovery::RefStorage::Reftable
        && let Some(rewritten) = prepare_reftable_anchor(repo, rev)?
    {
        return Ok(rewritten);
    }
    let expanded = expand_abbreviated_anchor(repo, rev)?;
    if expanded.is_none() {
        refuse_ambiguous_short_name(repo, rev)?;
    }
    Ok(expanded.unwrap_or_else(|| rev.to_owned()))
}

/// Resolve a ref or reflog selector in a reftable repository before gix sees it, because gix
/// cannot read the reftable stack. Object syntax and suffix navigation stay with gix.
fn prepare_reftable_anchor(repo: &LocalRepository, rev: &str) -> Result<Option<String>> {
    let (prefix, rest) = match rev.strip_prefix('^') {
        Some(rest) => ("^", rest),
        None => ("", rev),
    };
    if rest.starts_with(':') {
        return Ok(None);
    }
    let (anchor, suffix) = split_reflog_selector(rest);
    if anchor.is_empty() && !suffix.starts_with("@{") {
        return Ok(None);
    }
    if is_full_oid(anchor, repo.object_format()) {
        return Ok(None);
    }
    if let Some(selector) = suffix
        .strip_prefix("@{")
        .and_then(|tail| tail.strip_suffix('}'))
    {
        // `@{upstream}`/`@{push}` are config lookups, not reflog selectors; leave them to gix.
        if matches!(selector, "u" | "upstream" | "push") {
            return Ok(None);
        }
        let base = if anchor.is_empty() { "HEAD" } else { anchor };
        let oid = reftable_reflog_selector(repo, base, selector)?;
        return Ok(Some(format!(
            "{prefix}{oid}{}",
            &rest[anchor.len() + suffix.len()..]
        )));
    }
    if !suffix.is_empty() {
        // Preserve `//` navigation suffixes; only plain ref names are rewritten.
        if !suffix.starts_with('~') && !suffix.starts_with('^') && !suffix.starts_with(':') {
            return Ok(None);
        }
    }
    let Some((_, oid)) = reftable_named_ref(repo, anchor)? else {
        return Ok(None);
    };
    let tail = &rest[anchor.len()..];
    Ok(Some(format!("{prefix}{oid}{tail}")))
}

/// Resolve one reftable `@{...}` selector. `base` is `HEAD`, `@`, or a named ref.
fn reftable_reflog_selector(repo: &LocalRepository, base: &str, selector: &str) -> Result<GitOid> {
    if let Some(previous) = selector.strip_prefix('-') {
        let previous = previous.parse::<usize>().map_err(|_| {
            Error::UnsupportedRepository(format!("{base}@{{{selector}}} is not a reflog entry"))
        })?;
        return reftable_previous_branch(repo, previous);
    }

    let log_refname = if base == "HEAD" || base == "@" {
        BString::from("HEAD")
    } else {
        let Some((refname, _)) = reftable_named_ref(repo, base)? else {
            return Err(Error::UnsupportedRepository(format!(
                "reflog for {base:?} does not exist"
            )));
        };
        refname
    };
    let stack = crate::reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
    let Some(entries) = stack.logs.get(log_refname.as_slice()) else {
        return Err(Error::UnsupportedRepository(format!(
            "reflog for {base:?} does not exist"
        )));
    };

    if let Ok(index) = selector.parse::<usize>() {
        let Some(entry) = entries.get(index) else {
            return Err(Error::UnsupportedRepository(format!(
                "{base}@{{{index}}} is not a valid reflog entry"
            )));
        };
        return reflog_entry_oid(entry).ok_or_else(|| {
            Error::UnsupportedRepository(format!("{base}@{{{index}}} is a deleted reflog entry"))
        });
    }

    let timestamp = reftable_selector_timestamp(selector).ok_or_else(|| {
        Error::UnsupportedRepository(format!("{base}@{{{selector}}} is not a valid reflog date"))
    })?;
    let entry = entries.iter().find(|entry| {
        matches!(
            &entry.value,
            crate::reftable::LogValue::Update { time, .. } if i64::try_from(*time).is_ok_and(|time| time <= timestamp)
        ) && reflog_entry_oid(entry).is_some()
    });
    entry.and_then(reflog_entry_oid).ok_or_else(|| {
        Error::UnsupportedRepository(format!("{base}@{{{selector}}} is not a valid reflog entry"))
    })
}

/// Git's `@{-N}` resolves the branch checked out before the N-th most recent checkout.
fn reftable_previous_branch(repo: &LocalRepository, previous: usize) -> Result<GitOid> {
    if previous == 0 {
        return Err(Error::UnsupportedRepository(
            "@{-0} is not a valid reflog entry".to_owned(),
        ));
    }
    let stack = crate::reftable::read_stack_scoped(repo.git_dir(), repo.common_dir())?;
    let Some(entries) = stack.logs.get(b"HEAD".as_slice()) else {
        return Err(Error::UnsupportedRepository(
            "reflog for \"HEAD\" does not exist".to_owned(),
        ));
    };
    let mut seen = 0_usize;
    for entry in entries {
        let crate::reftable::LogValue::Update {
            old_oid, message, ..
        } = &entry.value
        else {
            continue;
        };
        let Some(rest) = message.strip_prefix(b"checkout: moving from ".as_slice()) else {
            continue;
        };
        let Some(position) = rest.find(b" to ") else {
            continue;
        };
        seen += 1;
        if seen != previous {
            continue;
        }
        let old_name = &rest[..position];
        if let Ok(old_name) = std::str::from_utf8(old_name)
            && let Some((_, oid)) = reftable_named_ref(repo, old_name)?
        {
            return Ok(oid);
        }
        if !old_oid.is_zero() {
            return Ok(*old_oid);
        }
    }
    Err(Error::UnsupportedRepository(format!(
        "@{{-{previous}}} is not a valid reflog entry"
    )))
}

fn reftable_selector_timestamp(selector: &str) -> Option<i64> {
    let now = crate::repository::current_timestamp_seconds();
    match selector {
        "now" | "today" => Some(now),
        "yesterday" => Some(now.saturating_sub(86_400)),
        _ => crate::oplog::parse_since(selector.as_bytes()).ok(),
    }
}

/// Return the object a reflog entry resolves to. A zero new-oid rename deletion resolves to the
/// old value, matching `git rev-parse` and `git reflog` warning behaviour.
fn reflog_entry_oid(entry: &crate::reftable::LogRecord) -> Option<GitOid> {
    match &entry.value {
        crate::reftable::LogValue::Update {
            old_oid, new_oid, ..
        } => {
            let oid = if new_oid.is_zero() {
                *old_oid
            } else {
                *new_oid
            };
            (!oid.is_zero()).then_some(oid)
        }
        crate::reftable::LogValue::Deletion => None,
    }
}

/// Split `name` from a trailing `@{...}` selector.
fn split_reflog_selector(text: &str) -> (&str, &str) {
    if let Some(open) = text.find("@{")
        && text.ends_with('}')
    {
        return (&text[..open], &text[open..]);
    }
    if let Some(position) = text.find(['~', '^', ':']) {
        return (&text[..position], &text[position..]);
    }
    (text, "")
}

fn reftable_named_ref(repo: &LocalRepository, anchor: &str) -> Result<Option<(BString, GitOid)>> {
    let view = repo.live_ref_view()?;
    if anchor == "HEAD" || anchor == "@" {
        let trimmed = trim_newline(view.head.as_slice());
        if let Some(target) = trimmed.strip_prefix(b"ref: ") {
            let (name, oid) = resolve_view_ref(&view, target)?;
            return Ok(oid.map(|oid| (name, oid)));
        }
        return Ok(Some((BString::from("HEAD"), GitOid::from_hex(trimmed)?)));
    }
    let candidates: Vec<String> = vec![
        anchor.to_owned(),
        format!("refs/{anchor}"),
        format!("refs/tags/{anchor}"),
        format!("refs/heads/{anchor}"),
        format!("refs/remotes/{anchor}"),
        format!("refs/remotes/{anchor}/HEAD"),
    ];
    for candidate in candidates {
        let (name, oid) = resolve_view_ref(&view, candidate.as_bytes())?;
        if let Some(oid) = oid {
            return Ok(Some((name, oid)));
        }
    }
    Ok(None)
}

fn repo_ref_exists(repo: &LocalRepository, name: &str) -> Result<bool> {
    if repo.ref_storage() == crate::recovery::RefStorage::Reftable {
        let view = repo.live_ref_view()?;
        return Ok(lookup_ref_in_view(&view, name.as_bytes())?
            .resolved_oid
            .is_some());
    }
    Ok(repo.inner.try_find_reference(name).ok().flatten().is_some())
}

/// Find a top-level `..`/`...` range separator. Dots inside `@{...}`/`^{...}` (including
/// `:/<text>` message searches) are not range separators.
fn range_separator(rev: &str) -> Option<(&'static str, usize)> {
    if rev.starts_with(':') {
        return None;
    }
    let bytes = rev.as_bytes();
    let mut braces = 0_usize;
    let mut index = 0_usize;
    while index < bytes.len() {
        match bytes[index] {
            b'{' => braces += 1,
            b'}' => braces = braces.saturating_sub(1),
            b'.' if braces == 0 && bytes.get(index + 1) == Some(&b'.') => {
                return if bytes.get(index + 2) == Some(&b'.') {
                    Some(("...", index))
                } else {
                    Some(("..", index))
                };
            }
            _ => {}
        }
        index += 1;
    }
    None
}

fn anchor_names_ref(repo: &LocalRepository, anchor: &str) -> bool {
    let candidates = [
        anchor.to_owned(),
        format!("refs/{anchor}"),
        format!("refs/tags/{anchor}"),
        format!("refs/heads/{anchor}"),
        format!("refs/remotes/{anchor}"),
        format!("refs/remotes/{anchor}/HEAD"),
    ];
    candidates
        .iter()
        .any(|name| repo_ref_exists(repo, name).unwrap_or(false))
}

/// gix infers an abbreviated OID's hash kind from its length, which cannot represent a SHA-256
/// prefix. Expand a unique hex anchor ourselves before handing the expression to gix, but only
/// when it does not also name a reference: Git prefers an existing ref over an object prefix.
fn expand_abbreviated_anchor(repo: &LocalRepository, rev: &str) -> Result<Option<String>> {
    let Some(anchor) = revision_anchor(rev) else {
        return Ok(None);
    };
    let format = repo.object_format();
    if anchor.len() < 4
        || anchor.len() >= format.hex_len()
        || !anchor.bytes().all(|byte| byte.is_ascii_hexdigit())
        || anchor_names_ref(repo, anchor)
    {
        return Ok(None);
    }
    let objects = crate::store::ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(crate::retention::MAX_OBJECT_BYTES)?;
    match reader.lookup_abbreviated(anchor)? {
        Some(oid) => Ok(Some(rev.replacen(anchor, &oid.to_hex(), 1))),
        None => Ok(None),
    }
}

/// gix does not peel an annotated tag before applying `^N`/`~N`, while Git does. Insert an
/// explicit `^{commit}` so tag navigation matches Git without changing `^{...}` or `^@`/`^!`
/// semantics (which keep the tag object itself in the revision set).
fn insert_tag_peel_for_navigation(repo: &LocalRepository, rev: &str) -> Option<String> {
    let anchor = revision_anchor(rev)?;
    let position = rev.find(anchor)?;
    let rest = &rev[position + anchor.len()..];
    let needs_commit = rest.starts_with('~')
        || rest.strip_prefix('^').is_some_and(|tail| {
            !tail.starts_with('{') && !tail.starts_with('@') && !tail.starts_with('!')
        });
    if !needs_commit {
        return None;
    }
    let id = repo
        .inner
        .rev_parse(anchor.as_bytes().as_bstr())
        .ok()
        .and_then(|spec| spec.single().map(gix::Id::detach))?;
    let is_tag = repo
        .inner
        .find_object(id)
        .is_ok_and(|object| object.kind == gix::object::Kind::Tag);
    if !is_tag {
        return None;
    }
    let mut out = String::with_capacity(rev.len() + "^{commit}".len());
    out.push_str(&rev[..position]);
    out.push_str(anchor);
    out.push_str("^{commit}");
    out.push_str(rest);
    Some(out)
}
/// Return true when `ancestor` is reachable from `descendant` along any parent edge.
pub(crate) fn is_ancestor(
    reader: &mut BoundedReader,
    ancestor: GitOid,
    descendant: GitOid,
    shallow: &BTreeSet<GitOid>,
) -> Result<bool> {
    if ancestor == descendant {
        return Ok(true);
    }
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(descendant);
    queue.push_back(descendant);

    while let Some(oid) = queue.pop_front() {
        let obj = reader.read(oid)?;
        if obj.kind != ObjectKind::Commit {
            return Err(Error::CorruptObject(format!(
                "object {oid} is a {}, expected commit",
                obj.kind
            )));
        }
        let commit = Commit::parse(&obj.data)?;
        for &parent in crate::shallow::effective_parents(oid, &commit, shallow) {
            if parent == ancestor {
                return Ok(true);
            }
            if visited.len() >= MAX_ANCESTOR_VISIT {
                return Err(Error::UnsupportedRepository(format!(
                    "commit ancestry check exceeded {MAX_ANCESTOR_VISIT} commits"
                )));
            }
            if visited.insert(parent) {
                queue.push_back(parent);
            }
        }
    }
    Ok(false)
}

/// Read the first subject line of the commit named (or peeled) from `oid`.
pub(crate) fn commit_subject(reader: &mut BoundedReader, oid: GitOid) -> Result<BString> {
    let commit_oid = peel_to_commit(reader, oid)?;
    let obj = reader.read(commit_oid)?;
    let commit = Commit::parse(&obj.data)?;
    let msg = commit.message.as_slice();
    let line_end = msg
        .iter()
        .position(|&byte| byte == b'\n')
        .unwrap_or(msg.len());
    Ok(BString::from(trim_newline(&msg[..line_end])))
}

/// Collect every `refs/heads/*` name whose OID differs between two packed-refs buffers.
///
/// A branch is reported when it appears, disappears, or points at a different OID in `after`.
/// Branch entries shared by both buffers with the same OID are ignored.
pub(crate) fn packed_refs_changed_heads(
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    format: ObjectFormat,
) -> Result<BTreeSet<BString>> {
    let head_oids = |bytes: Option<&[u8]>| -> Result<BTreeMap<BString, GitOid>> {
        let mut out = BTreeMap::new();
        let Some(bytes) = bytes else {
            return Ok(out);
        };
        for entry in gix::refs::packed::Iter::new(bytes, format.to_gix()).map_err(|error| {
            Error::UnsupportedRepository(format!("invalid packed-refs: {error}"))
        })? {
            let reference = entry.map_err(|error| {
                Error::UnsupportedRepository(format!("corrupt packed-refs entry: {error}"))
            })?;
            let name = reference.name.as_bstr().as_bytes();
            if name.starts_with(b"refs/heads/") {
                out.insert(
                    BString::from(name),
                    GitOid::from_hex_for(reference.target.as_bytes(), format)?,
                );
            }
        }
        Ok(out)
    };

    let before = head_oids(before)?;
    let after = head_oids(after)?;
    let mut changed = BTreeSet::new();
    for name in before.keys().chain(after.keys()) {
        if before.get(name) != after.get(name) {
            changed.insert(name.clone());
        }
    }
    Ok(changed)
}

fn find_packed_ref_oid(
    packed: &[u8],
    ref_name: &[u8],
    format: ObjectFormat,
) -> Result<Option<GitOid>> {
    for entry in gix::refs::packed::Iter::new(packed, format.to_gix())
        .map_err(|error| Error::UnsupportedRepository(format!("invalid packed-refs: {error}")))?
    {
        let reference = entry.map_err(|error| {
            Error::UnsupportedRepository(format!("corrupt packed-refs entry: {error}"))
        })?;
        if reference.name.as_bstr().as_bytes() == ref_name {
            return Ok(Some(GitOid::from_hex(reference.target.as_bytes())?));
        }
    }
    Ok(None)
}
