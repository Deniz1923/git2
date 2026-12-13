//! Capture and verify the Git object closure of a recovery view.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use bstr::{BStr, BString, ByteSlice};

use crate::object::{
    GitOid, ObjectFormat, ObjectKind, RawObject, canonical_object_parts, hash_object_in,
};
use crate::recovery::{ContentId, RecoveryStore, RetainedObject, View};
use crate::repository::decode_index;
use crate::store::ObjectStore;
use crate::{Error, Result};

pub(crate) const MAX_OBJECT_BYTES: usize = 128 * 1024 * 1024;
const MAX_OBJECTS: usize = 1_000_000;
const MAX_SYMBOLIC_HOPS: usize = 32;

#[derive(Clone, Copy)]
pub(crate) struct Root(pub(crate) GitOid, pub(crate) Option<ObjectKind>);

/// Retain canonical bytes for every object reachable from `roots`.
///
/// # Errors
///
/// Returns an error if the graph is incomplete, unsupported, corrupt, or over the retention limits.
pub fn retain(
    store: &RecoveryStore,
    objects: &ObjectStore,
    roots: &[GitOid],
) -> Result<Vec<RetainedObject>> {
    retain_roots(
        store,
        objects,
        roots.iter().copied().map(|id| Root(id, None)),
        &BTreeSet::new(),
    )
}

pub(crate) fn retain_roots(
    store: &RecoveryStore,
    objects: &ObjectStore,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
) -> Result<Vec<RetainedObject>> {
    walk_objects(objects, roots, shallow, None, None, |bytes| {
        store.put_content(bytes)
    })
}

pub(crate) fn retain_roots_with_known(
    store: &RecoveryStore,
    objects: &ObjectStore,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
    known_cas: &BTreeSet<ContentId>,
) -> Result<Vec<RetainedObject>> {
    walk_objects(objects, roots, shallow, None, None, |bytes| {
        persist_cas_with_known(store, bytes, known_cas)
    })
}

pub(crate) fn retain_roots_with_blobs(
    store: &RecoveryStore,
    objects: &ObjectStore,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
    staged_blobs: &BTreeMap<GitOid, ContentId>,
    known_cas: &BTreeSet<ContentId>,
) -> Result<Vec<RetainedObject>> {
    walk_objects(objects, roots, shallow, Some(staged_blobs), None, |bytes| {
        persist_cas_with_known(store, bytes, known_cas)
    })
}

pub(crate) fn retain_roots_with_objects(
    store: &RecoveryStore,
    objects: &ObjectStore,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
    pending_objects: &BTreeMap<GitOid, (RawObject, ContentId)>,
    known_cas: &BTreeSet<ContentId>,
) -> Result<Vec<RetainedObject>> {
    walk_objects(
        objects,
        roots,
        shallow,
        None,
        Some(pending_objects),
        |bytes| persist_cas_with_known(store, bytes, known_cas),
    )
}

pub(crate) fn persist_cas_with_known(
    store: &RecoveryStore,
    bytes: &[u8],
    known_cas: &BTreeSet<ContentId>,
) -> Result<ContentId> {
    let id = ContentId::for_bytes(bytes);
    if known_cas.contains(&id) && store.has_content(id)? {
        return Ok(id);
    }
    store.put_content(bytes)
}

pub(crate) fn compute_roots_readonly(
    objects: &ObjectStore,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
) -> Result<Vec<RetainedObject>> {
    walk_objects(objects, roots, shallow, None, None, |bytes| {
        Ok(ContentId::for_bytes(bytes))
    })
}

fn walk_objects(
    objects: &ObjectStore,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
    staged_blobs: Option<&BTreeMap<GitOid, ContentId>>,
    pending_objects: Option<&BTreeMap<GitOid, (RawObject, ContentId)>>,
    mut persist: impl FnMut(&[u8]) -> Result<ContentId>,
) -> Result<Vec<RetainedObject>> {
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    walk(objects.object_format(), roots, shallow, |id, graph| {
        if let Some(pending) = pending_objects
            && let Some((raw, content)) = pending.get(&id)
        {
            graph.visit(id, raw.kind, &raw.data)?;
            return Ok((raw.kind, *content));
        }
        if let Some(blobs) = staged_blobs
            && let Some(&content) = blobs.get(&id)
        {
            graph.visit(id, ObjectKind::Blob, &[])?;
            return Ok((ObjectKind::Blob, content));
        }
        let object = reader.read(id)?;
        graph.visit(id, object.kind, &object.data)?;
        let content = persist(&object.canonical_bytes())?;
        Ok((object.kind, content))
    })
}

/// Verify that a view retains exactly its required Git object graph, using only the sidecar.
///
/// # Errors
///
/// Returns an error for missing, invalid, unexpected, or incorrectly typed objects or roots.
pub fn verify(store: &RecoveryStore, view: &View) -> Result<()> {
    let format = view.object_format;
    let index = view.index.map(|id| store.read_content(id)).transpose()?;
    let index = index.as_deref().map(decode_index).transpose()?;
    let mut root_list = roots_with(
        &view.head,
        &view.refs,
        index.as_ref(),
        format,
        view.has_conflicts(),
    )?;
    for (path, content) in &view.conflict_pseudo {
        if matches!(
            path.as_slice(),
            b"MERGE_HEAD" | b"CHERRY_PICK_HEAD" | b"REVERT_HEAD"
        ) {
            let raw = store.read_content_bounded(*content, crate::recovery::MAX_FIELD_BYTES)?;
            for oid in parse_pseudo_head_oids(&raw, format) {
                root_list.push(Root(oid, Some(ObjectKind::Commit)));
            }
        }
    }
    let shallow: BTreeSet<GitOid> = view.shallow_oids.iter().copied().collect();
    let retained = walk(format, root_list, &shallow, |id, graph| {
        let position = view
            .retained_objects
            .binary_search_by_key(&id, |entry| entry.oid)
            .map_err(|_| Error::CorruptRecovery(format!("missing retained Git object {id}")))?;
        let content = view.retained_objects[position].content;
        let canonical = store.read_content_bounded(content, MAX_OBJECT_BYTES + 32)?;
        let (kind, data) = canonical_object_parts(&canonical)?;
        if data.len() > MAX_OBJECT_BYTES || hash_object_in(kind, data, format) != id {
            return Err(Error::CorruptRecovery(format!(
                "retained Git object {id} has the wrong size or digest"
            )));
        }
        graph.visit(id, kind, data)?;
        Ok((kind, content))
    })?;
    if retained != view.retained_objects {
        return Err(Error::CorruptRecovery(
            "view contains unexpected or unordered retained Git objects".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) fn parse_pseudo_head_oids(bytes: &[u8], format: ObjectFormat) -> Vec<GitOid> {
    let mut oids = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(oid) = GitOid::from_hex_for(trimmed, format) {
            oids.push(oid);
        }
    }
    oids
}

pub(crate) fn roots(
    head: &[u8],
    refs: &[(BString, BString)],
    index: Option<&gix::index::State>,
    format: ObjectFormat,
) -> Result<Vec<Root>> {
    roots_with(head, refs, index, format, false)
}

pub(crate) fn roots_with(
    head: &[u8],
    refs: &[(BString, BString)],
    index: Option<&gix::index::State>,
    format: ObjectFormat,
    allow_unmerged: bool,
) -> Result<Vec<Root>> {
    let mut roots = Graph::new(format, BTreeSet::new());
    let mut packed = BTreeMap::new();
    let mut loose = BTreeMap::new();
    let mut has_packed_refs = false;
    let mut has_stash_log = false;
    for (name, bytes) in refs {
        if name.as_slice() == b"logs/refs/stash" {
            if std::mem::replace(&mut has_stash_log, true) {
                return Err(metadata_error("duplicate stash reflog file"));
            }
            for entry in crate::reflog::parse_stash_log_in(bytes.as_slice(), format)? {
                roots.require(Root(entry.new, None))?;
            }
        } else if name.as_slice() == b"packed-refs" {
            if std::mem::replace(&mut has_packed_refs, true) {
                return Err(metadata_error("duplicate packed-refs file"));
            }
            for reference in gix::refs::packed::Iter::new(bytes.as_ref(), format.to_gix())
                .map_err(metadata_error)?
            {
                let reference = reference.map_err(metadata_error)?;
                let name = reference.name.as_bstr();
                check_ref_name(name)?;
                let oid = GitOid::from_hex(reference.target.as_ref())?;
                if packed.insert(name, oid).is_some() {
                    return Err(metadata_error("duplicate packed reference"));
                }
                roots.require(Root(oid, None))?;
                if let Some(peeled) = reference.object {
                    roots.require(Root(GitOid::from_hex(peeled.as_ref())?, None))?;
                }
            }
        } else {
            let name = name.as_bstr();
            check_ref_name(name)?;
            let target = ref_target(bytes.as_ref())?;
            if loose.insert(name, target).is_some() {
                return Err(metadata_error("duplicate loose reference"));
            }
            if let Target::Direct(oid) = target {
                roots.require(Root(oid, None))?;
            }
        }
    }
    for (name, target) in &loose {
        if resolve(*target, &loose, &packed)?.is_none() {
            return Err(metadata_error(format!("symbolic ref {name:?} is dangling")));
        }
    }
    match resolve(ref_target(head)?, &loose, &packed)? {
        Some(oid) => roots.require(Root(oid, Some(ObjectKind::Commit)))?,
        None if head.starts_with(b"ref: refs/heads/") => {}
        None => {
            return Err(metadata_error(
                "HEAD does not name an object or an unborn branch",
            ));
        }
    }
    if let Some(index) = index {
        index_roots(index, &mut roots, format, allow_unmerged)?;
    }
    Ok(roots
        .objects
        .into_iter()
        .map(|(id, node)| Root(id, node.kind))
        .collect())
}

fn index_roots(
    index: &gix::index::State,
    roots: &mut Graph,
    format: ObjectFormat,
    allow_unmerged: bool,
) -> Result<()> {
    crate::repository::validate_index_with(index, allow_unmerged)?;
    if index.resolve_undo().is_some() {
        return Err(Error::UnsupportedRepository(
            "indexes with resolve-undo (REUC) records are not supported".to_owned(),
        ));
    }
    for entry in index.entries() {
        if entry
            .flags
            .contains(gix::index::entry::Flags::INTENT_TO_ADD)
        {
            if entry.id.is_null() || entry.id == gix::hash::ObjectId::empty_blob(format.to_gix()) {
                continue;
            }
            return Err(metadata_error(
                "intent-to-add entry has a non-placeholder object ID",
            ));
        }
        match entry.mode {
            gix::index::entry::Mode::FILE
            | gix::index::entry::Mode::FILE_EXECUTABLE
            | gix::index::entry::Mode::SYMLINK => {
                roots.require(Root(
                    raw_oid(entry.id.as_slice(), format)?,
                    Some(ObjectKind::Blob),
                ))?;
            }
            // A sparse-directory entry names a tree whose complete subtree belongs to the
            // view, so retain the tree and let the object walker visit its descendants.
            gix::index::entry::Mode::DIR => {
                roots.require(Root(
                    raw_oid(entry.id.as_slice(), format)?,
                    Some(ObjectKind::Tree),
                ))?;
            }
            // A gitlink pins a commit in the submodule's object store, which is outside this
            // repository and deliberately out of recovery scope. Record nothing for it.
            gix::index::entry::Mode::COMMIT => {}
            _ => return Err(metadata_error("unsupported staged entry mode")),
        }
    }
    let mut cache: Vec<_> = index.tree().into_iter().collect();
    while let Some(tree) = cache.pop() {
        if tree.num_entries.is_some() {
            roots.require(Root(
                raw_oid(tree.id.as_slice(), format)?,
                Some(ObjectKind::Tree),
            ))?;
        }
        cache.extend(&tree.children);
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Target<'a> {
    Direct(GitOid),
    Symbolic(&'a BStr),
}

fn ref_target(bytes: &[u8]) -> Result<Target<'_>> {
    let bytes = bytes.trim_end_with(|byte| byte.is_ascii_whitespace());
    if let Some(name) = bytes.strip_prefix(b"ref: ") {
        let name = name.as_bstr();
        check_ref_name(name)?;
        Ok(Target::Symbolic(name))
    } else {
        Ok(Target::Direct(GitOid::from_hex(bytes)?))
    }
}

fn check_ref_name(name: &BStr) -> Result<()> {
    if crate::refs::is_pseudo_ref(name.as_bytes()) {
        return Ok(());
    }
    if !name.starts_with(b"refs/") {
        return Err(metadata_error("ref name must start with refs/"));
    }
    gix::validate::reference::name(name).map_err(metadata_error)?;
    Ok(())
}

fn resolve<'a>(
    mut target: Target<'a>,
    loose: &BTreeMap<&'a BStr, Target<'a>>,
    packed: &BTreeMap<&BStr, GitOid>,
) -> Result<Option<GitOid>> {
    for _ in 0..MAX_SYMBOLIC_HOPS {
        match target {
            Target::Direct(oid) => return Ok(Some(oid)),
            Target::Symbolic(name) => match loose.get(name) {
                Some(&next) => target = next,
                None => return Ok(packed.get(name).copied()),
            },
        }
    }
    Err(metadata_error(
        "too many symbolic ref hops or a symbolic ref cycle",
    ))
}

fn metadata_error(error: impl std::fmt::Display) -> Error {
    Error::CorruptRecovery(format!("cannot determine Git object roots: {error}"))
}

struct Graph {
    format: ObjectFormat,
    shallow: BTreeSet<GitOid>,
    pending: Vec<Root>,
    objects: BTreeMap<GitOid, Node>,
}

struct Node {
    kind: Option<ObjectKind>,
    content: Option<ContentId>,
}

impl Graph {
    fn new(format: ObjectFormat, shallow: BTreeSet<GitOid>) -> Self {
        Self {
            format,
            shallow,
            pending: Vec::new(),
            objects: BTreeMap::new(),
        }
    }

    fn require(&mut self, root @ Root(id, expected): Root) -> Result<()> {
        if id.as_slice() == [0; 20] {
            return Err(Error::ObjectNotFound(id));
        }
        let full = self.objects.len() >= MAX_OBJECTS;
        match self.objects.entry(id) {
            Entry::Vacant(entry) if !full => {
                entry.insert(Node {
                    kind: expected,
                    content: None,
                });
                self.pending.push(root);
            }
            Entry::Vacant(_) => {
                return Err(Error::UnsupportedRepository(format!(
                    "Git object closure exceeds {MAX_OBJECTS} objects"
                )));
            }
            Entry::Occupied(mut entry) => {
                let node = entry.get_mut();
                if let Some(kind) = expected {
                    check_kind(id, node.kind, kind)?;
                    node.kind = Some(kind);
                }
            }
        }
        Ok(())
    }

    fn visit(&mut self, id: GitOid, kind: ObjectKind, bytes: &[u8]) -> Result<()> {
        let node = self.objects.get_mut(&id).expect("queued object has a node");
        check_kind(id, node.kind, kind)?;
        node.kind = Some(kind);
        self.children(id, kind, bytes)
    }

    fn children(&mut self, commit_id: GitOid, kind: ObjectKind, bytes: &[u8]) -> Result<()> {
        use gix::objs::{commit::ref_iter::Token, tree::EntryKind};
        let parse_error = |error: gix::objs::decode::Error| Error::CorruptObject(error.to_string());
        match kind {
            ObjectKind::Commit => {
                let is_shallow = self.shallow.contains(&commit_id);
                let mut found_tree = false;
                let mut found_committer = false;
                for token in gix::objs::CommitRefIter::from_bytes(bytes, self.format.to_gix()) {
                    let (id, kind) = match token.map_err(parse_error)? {
                        Token::Tree { id } => {
                            found_tree = true;
                            (id, ObjectKind::Tree)
                        }
                        Token::Parent { id } => {
                            if is_shallow {
                                continue;
                            }
                            (id, ObjectKind::Commit)
                        }
                        Token::Committer { .. } => {
                            found_committer = true;
                            continue;
                        }
                        _ => continue,
                    };
                    self.require(Root(raw_oid(id.as_slice(), self.format)?, Some(kind)))?;
                }
                if !found_tree || !found_committer {
                    return Err(Error::CorruptObject(
                        "commit headers are incomplete".to_owned(),
                    ));
                }
            }
            ObjectKind::Tree => {
                for entry in gix::objs::TreeRefIter::from_bytes(bytes, self.format.to_gix()) {
                    let entry = entry.map_err(parse_error)?;
                    let kind = match entry.mode.kind() {
                        EntryKind::Tree => ObjectKind::Tree,
                        EntryKind::Blob | EntryKind::BlobExecutable | EntryKind::Link => {
                            ObjectKind::Blob
                        }
                        // A gitlink's commit lives in the submodule's object store. Retention
                        // records nothing for it, just as for an index gitlink.
                        EntryKind::Commit => continue,
                    };
                    self.require(Root(
                        raw_oid(entry.oid.as_bytes(), self.format)?,
                        Some(kind),
                    ))?;
                }
            }
            ObjectKind::Tag => {
                let tag = gix::objs::TagRef::from_bytes(bytes, self.format.to_gix())
                    .map_err(parse_error)?;
                let target = GitOid::from_hex(tag.target.as_ref())?;
                self.require(Root(
                    target,
                    Some(crate::store::from_gix_kind(tag.target_kind)),
                ))?;
            }
            ObjectKind::Blob => {}
        }
        Ok(())
    }
}

fn raw_oid(bytes: &[u8], format: ObjectFormat) -> Result<GitOid> {
    GitOid::from_raw(bytes, format).map_err(|_| metadata_error("unexpected Git object ID length"))
}

fn check_kind(id: GitOid, expected: Option<ObjectKind>, actual: ObjectKind) -> Result<()> {
    if let Some(expected) = expected
        && actual != expected
    {
        return Err(Error::CorruptObject(format!(
            "Git object {id} must be {expected}, not {actual}"
        )));
    }
    Ok(())
}

fn walk(
    format: ObjectFormat,
    roots: impl IntoIterator<Item = Root>,
    shallow: &BTreeSet<GitOid>,
    mut read: impl FnMut(GitOid, &mut Graph) -> Result<(ObjectKind, ContentId)>,
) -> Result<Vec<RetainedObject>> {
    let mut graph = Graph::new(format, shallow.clone());
    for root in roots {
        graph.require(root)?;
    }
    while let Some(Root(oid, _)) = graph.pending.pop() {
        let (kind, content) = read(oid, &mut graph)?;
        graph.objects.insert(
            oid,
            Node {
                kind: Some(kind),
                content: Some(content),
            },
        );
    }
    Ok(graph
        .objects
        .into_iter()
        .map(|(oid, node)| RetainedObject {
            oid,
            content: node.content.expect("every queued object was read"),
        })
        .collect())
}
