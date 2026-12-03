//! Read-only object inspection for `git2 show`.
//!
//! Commits print Git's medium-format header, indented message, and a patch against their first
//! parent. Annotated tags print their own header and message before recursing into the target,
//! trees list immediate entries, and blobs print raw payload bytes.

use crate::diff::{self, EMPTY_TREE};
use crate::log::format_git_date;
use crate::object::{Commit, GitOid, ObjectKind, Tag, Tree};
use crate::refs;
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

const MAX_TAG_DEPTH: usize = 32;

/// Inspect an object and return its exact Git-compatible byte output.
///
/// `object` accepts `HEAD`, branches, tags, full or unique abbreviated object IDs, `~N`
/// suffixes, `HEAD^{tree}`, and `HEAD:path`. When omitted, the object named by `HEAD` is shown.
///
/// # Errors
///
/// Returns an error if `HEAD` is unborn, the revision is unknown or ambiguous, an object is
/// missing or corrupt, or an annotated tag chain exceeds the indirection limit.
pub fn show(repo: &LocalRepository, object: Option<&str>) -> Result<Vec<u8>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut out = Vec::new();

    let (oid, label) = match object {
        Some(rev) => (
            refs::resolve_revision_oid_with_reader(repo, &mut reader, rev, false)?,
            rev,
        ),
        None => (
            refs::resolve_revision_oid_with_reader(repo, &mut reader, "HEAD", false)?,
            "HEAD",
        ),
    };
    let mut current = oid;
    for _ in 0..MAX_TAG_DEPTH {
        let raw = reader.read(current)?;
        match raw.kind {
            ObjectKind::Tag => {
                let tag = Tag::parse(&raw.data)?;
                let target_is_blob = reader.read(tag.object)?.kind == ObjectKind::Blob;
                format_tag(&tag, !target_is_blob, &mut out);
                current = tag.object;
            }
            ObjectKind::Commit => {
                let commit = Commit::parse(&raw.data)?;
                format_commit(repo, current, &commit, &mut out)?;
                return Ok(out);
            }
            ObjectKind::Tree => {
                format_tree(&mut reader, current, label, &mut out)?;
                return Ok(out);
            }
            ObjectKind::Blob => {
                out.extend_from_slice(&raw.data);
                return Ok(out);
            }
        }
    }
    Err(Error::UnsupportedRepository(
        "annotated tag chain exceeds maximum indirection depth".to_owned(),
    ))
}

fn format_tree(
    reader: &mut BoundedReader,
    tree: GitOid,
    label: &str,
    out: &mut Vec<u8>,
) -> Result<()> {
    out.extend_from_slice(b"tree ");
    out.extend_from_slice(label.as_bytes());
    out.extend_from_slice(b"\n\n");
    let raw = reader.read(tree)?;
    if raw.kind != ObjectKind::Tree {
        return Err(Error::CorruptObject(format!(
            "object {tree} is a {}, expected tree",
            raw.kind
        )));
    }
    for entry in Tree::parse_in(&raw.data, reader.format())?.entries {
        out.extend_from_slice(entry.name.as_slice());
        if entry.mode == crate::object::TreeMode::Directory {
            out.push(b'/');
        }
        out.push(b'\n');
    }
    Ok(())
}

fn format_tag(tag: &Tag, blank_before_target: bool, out: &mut Vec<u8>) {
    out.extend_from_slice(b"tag ");
    out.extend_from_slice(tag.name.as_slice());
    out.push(b'\n');
    if let Some(tagger) = &tag.tagger {
        out.extend_from_slice(b"Tagger: ");
        out.extend_from_slice(tagger.name.as_slice());
        out.extend_from_slice(b" <");
        out.extend_from_slice(tagger.email.as_slice());
        out.extend_from_slice(b">\nDate:   ");
        out.extend_from_slice(
            format_git_date(tagger.timestamp, tagger.timezone_offset_minutes).as_bytes(),
        );
        out.push(b'\n');
    }
    out.push(b'\n');
    out.extend_from_slice(tag.message.as_slice());
    if !tag.message.ends_with(b"\n") {
        out.push(b'\n');
    }
    if blank_before_target {
        out.push(b'\n');
    }
}

fn format_commit(
    repo: &LocalRepository,
    oid: GitOid,
    commit: &Commit,
    out: &mut Vec<u8>,
) -> Result<()> {
    out.extend_from_slice(b"commit ");
    out.extend_from_slice(oid.to_hex().as_bytes());
    out.push(b'\n');
    if commit.parents.len() > 1 {
        out.extend_from_slice(b"Merge:");
        for parent in &commit.parents {
            out.push(b' ');
            out.extend_from_slice(&parent.to_hex().as_bytes()[..7]);
        }
        out.push(b'\n');
    }
    out.extend_from_slice(b"Author: ");
    out.extend_from_slice(commit.author.name.as_slice());
    out.extend_from_slice(b" <");
    out.extend_from_slice(commit.author.email.as_slice());
    out.extend_from_slice(b">\nDate:   ");
    out.extend_from_slice(
        format_git_date(
            commit.author.timestamp,
            commit.author.timezone_offset_minutes,
        )
        .as_bytes(),
    );
    out.extend_from_slice(b"\n\n");

    let body: &[u8] = commit.message.as_slice();
    let trimmed = body.strip_suffix(b"\n").unwrap_or(body);
    for line in trimmed.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            out.push(b'\n');
        } else {
            out.extend_from_slice(b"    ");
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    out.push(b'\n');

    // Git omits the combined diff for merges; show the header and message only.
    if commit.parents.len() > 1 {
        return Ok(());
    }
    let parent_tree = match commit.parents.first() {
        Some(parent) => {
            let objects = ObjectStore::open(repo.git_dir())?;
            let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
            let raw = reader.read(*parent)?;
            if raw.kind != ObjectKind::Commit {
                return Err(Error::CorruptObject(format!(
                    "parent {parent} is a {}, expected commit",
                    raw.kind
                )));
            }
            Commit::parse(&raw.data)?.tree
        }
        None => GitOid::from_hex(EMPTY_TREE.as_bytes())?,
    };
    out.extend_from_slice(&diff::diff_trees(repo, parent_tree, commit.tree)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use bstr::BString;

    use super::*;

    #[test]
    fn empty_tree_id_is_well_formed() {
        assert_eq!(
            GitOid::from_hex(EMPTY_TREE.as_bytes()).unwrap().to_hex(),
            EMPTY_TREE
        );
    }

    #[test]
    fn tag_message_is_byte_safe() {
        let tag = Tag {
            object: GitOid::from_bytes([1; 20]),
            object_kind: ObjectKind::Commit,
            name: BString::from("v1"),
            tagger: None,
            extra_headers: Vec::new(),
            message: BString::from(vec![b'm', 0xff, b'\n']),
        };
        let mut out = Vec::new();
        format_tag(&tag, true, &mut out);
        assert_eq!(out, b"tag v1\n\nm\xff\n\n");
    }
}
