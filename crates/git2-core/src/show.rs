//! Read-only object inspection for `git2 show`.
//!
//! Commits print Git's medium-format header, indented message, and a patch against their first
//! parent. Annotated tags print their own header and message before recursing into the target,
//! trees list immediate entries, and blobs print raw payload bytes.

use std::ffi::OsString;
use std::path::Path;

use crate::diff::{self, DiffOptions, EMPTY_TREE};
use crate::log::format_git_date;
use crate::object::{Commit, GitOid, ObjectKind, Tag, Tree};
use crate::pathspec::Pathspec;
use crate::refs;
use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::{Error, Result};

const MAX_TAG_DEPTH: usize = 32;

/// Options for `git2 show`.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Default)]
pub struct ShowOptions<'a> {
    /// Replace the commit header with `--oneline`.
    pub oneline: bool,
    /// Replace the commit header with a `--format` string.
    pub format: Option<&'a str>,
    /// Show a separate patch against every parent of a merge (`-m`).
    pub separate: bool,
    /// Compare a merge only with its first parent (`--first-parent`).
    pub first_parent: bool,
    /// Suppress all patch, stat, and format output for commits.
    pub no_patch: bool,
    /// Force the default dense combined diff for merges (`--cc`).
    pub cc: bool,
    /// CWD-relative Git pathspecs limiting commit patches and summaries.
    pub paths: &'a [OsString],
    /// Diff rendering options (format, stat, renames, context, ...).
    pub diff: DiffOptions<'a>,
}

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
    show_with(repo, object, &ShowOptions::default())
}

/// Inspect an object with rich `git2 show` formatting options.
///
/// # Errors
///
/// Returns the same errors as [`show`], plus invalid `--format` escapes.
pub fn show_with(
    repo: &LocalRepository,
    object: Option<&str>,
    options: &ShowOptions<'_>,
) -> Result<Vec<u8>> {
    show_with_paths(repo, repo.workdir(), object, options)
}

/// Inspect an object, limiting commit patches and summaries to `options.paths`.
///
/// `cwd` resolves relative pathspecs exactly like `git2 diff` and `git2 log`.
///
/// # Errors
///
/// Returns the same errors as [`show`], plus invalid pathspecs.
pub fn show_with_paths(
    repo: &LocalRepository,
    cwd: &Path,
    object: Option<&str>,
    options: &ShowOptions<'_>,
) -> Result<Vec<u8>> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut out = Vec::new();
    let specs = Pathspec::parse(repo.workdir(), cwd, options.paths)?;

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
    let shallow = repo.shallow_set()?;
    let mut current = oid;
    for _ in 0..MAX_TAG_DEPTH {
        let raw = reader.read(current)?;
        match raw.kind {
            ObjectKind::Tag => {
                let tag = Tag::parse(&raw.data)?;
                let target_is_blob = reader.read(tag.object)?.kind == ObjectKind::Blob;
                format_tag(&tag, !target_is_blob, &mut out, options.diff.palette);
                current = tag.object;
            }
            ObjectKind::Commit => {
                let mut commit = Commit::parse(&raw.data)?;
                if shallow.contains(&current) {
                    commit.parents.clear();
                }
                if !commit_touches_paths(repo, &commit, options, &specs)? {
                    if out.ends_with(b"\n\n") {
                        out.pop();
                    }
                    return Ok(out);
                }
                format_commit(repo, current, &commit, options, &specs, &mut out)?;
                if options.no_patch && out.ends_with(b"\n\n") {
                    out.pop();
                }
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

fn format_tag(
    tag: &Tag,
    blank_before_target: bool,
    out: &mut Vec<u8>,
    palette: Option<&crate::color::Palette>,
) {
    let mut line = b"tag ".to_vec();
    line.extend_from_slice(tag.name.as_slice());
    if let Some(palette) = palette {
        crate::color::Palette::paint(out, &palette.diff_commit, &line);
    } else {
        out.extend_from_slice(&line);
    }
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

/// Git suppresses the whole `show` output when a pathspec matches no changed path.
fn commit_touches_paths(
    repo: &LocalRepository,
    commit: &Commit,
    options: &ShowOptions<'_>,
    specs: &Pathspec,
) -> Result<bool> {
    if options.paths.is_empty() {
        return Ok(true);
    }
    let probe = DiffOptions {
        stat: false,
        format: crate::diff::DiffFormat::NameOnly,
        patch: false,
        summary: false,
        shortstat: false,
        renames: crate::diff::RewriteMode::Off,
        ..options.diff
    };
    if options.separate && commit.parents.len() > 1 {
        for parent in &commit.parents {
            let parent_tree = parent_tree(repo, *parent)?;
            let output =
                diff::diff_trees_with_specs(repo, parent_tree, commit.tree, &probe, specs)?;
            if !output.is_empty() {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    if commit.parents.len() > 1 && !options.first_parent {
        let mut parent_trees = Vec::with_capacity(commit.parents.len());
        for parent in &commit.parents {
            parent_trees.push(parent_tree(repo, *parent)?);
        }
        let output = diff::diff_trees_combined_names_with_specs(
            repo,
            &parent_trees,
            commit.tree,
            false,
            &probe,
            specs,
        )?;
        return Ok(!output.is_empty());
    }
    let parent_tree = match commit.parents.first() {
        Some(parent) => parent_tree(repo, *parent)?,
        None => GitOid::from_hex(EMPTY_TREE.as_bytes())?,
    };
    let output = diff::diff_trees_with_specs(repo, parent_tree, commit.tree, &probe, specs)?;
    Ok(!output.is_empty())
}

fn format_commit(
    repo: &LocalRepository,
    oid: GitOid,
    commit: &Commit,
    options: &ShowOptions<'_>,
    specs: &Pathspec,
    out: &mut Vec<u8>,
) -> Result<()> {
    if options.separate && commit.parents.len() > 1 {
        for (index, parent) in commit.parents.iter().enumerate() {
            if index != 0 {
                out.push(b'\n');
            }
            append_commit_header(out, oid, commit, Some(*parent), options);
            if !options.no_patch {
                let parent_tree = parent_tree(repo, *parent)?;
                out.extend_from_slice(&diff::diff_trees_with_specs(
                    repo,
                    parent_tree,
                    commit.tree,
                    &options.diff,
                    specs,
                )?);
            }
        }
        return Ok(());
    }

    append_commit_header(out, oid, commit, None, options);
    if options.no_patch {
        return Ok(());
    }
    if commit.parents.len() > 1 && !options.first_parent {
        let mut parent_trees = Vec::with_capacity(commit.parents.len());
        for parent in &commit.parents {
            parent_trees.push(parent_tree(repo, *parent)?);
        }
        if matches!(
            options.diff.format,
            crate::diff::DiffFormat::NameOnly | crate::diff::DiffFormat::NameStatus
        ) {
            out.extend_from_slice(&diff::diff_trees_combined_names_with_specs(
                repo,
                &parent_trees,
                commit.tree,
                options.diff.format == crate::diff::DiffFormat::NameStatus,
                &options.diff,
                specs,
            )?);
            return Ok(());
        }
        if options.cc || wants_combined(&options.diff) {
            out.extend_from_slice(&diff::diff_trees_combined_with_specs(
                repo,
                &parent_trees,
                commit.tree,
                &options.diff,
                specs,
            )?);
            return Ok(());
        }
        let parent_tree = parent_trees
            .first()
            .copied()
            .ok_or_else(|| Error::UnsupportedRepository("merge has no parents".to_owned()))?;
        out.extend_from_slice(&diff::diff_trees_with_specs(
            repo,
            parent_tree,
            commit.tree,
            &options.diff,
            specs,
        )?);
    } else {
        let parent_tree = match commit.parents.first() {
            Some(parent) => parent_tree(repo, *parent)?,
            None => GitOid::from_hex(EMPTY_TREE.as_bytes())?,
        };
        out.extend_from_slice(&diff::diff_trees_with_specs(
            repo,
            parent_tree,
            commit.tree,
            &options.diff,
            specs,
        )?);
    }
    Ok(())
}

fn append_commit_header(
    out: &mut Vec<u8>,
    oid: GitOid,
    commit: &Commit,
    from: Option<GitOid>,
    options: &ShowOptions<'_>,
) {
    if let Some(format) = options.format {
        if !format.is_empty() {
            append_format(out, format, oid, commit);
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.push(b'\n');
        }
        return;
    }
    if options.oneline {
        let hex_string = oid.to_hex();
        let hex = &hex_string.as_bytes()[..7];
        if let Some(palette) = options.diff.palette {
            crate::color::Palette::paint(out, &palette.diff_commit, hex);
        } else {
            out.extend_from_slice(hex);
        }
        out.push(b' ');
        out.extend_from_slice(subject(commit));
        out.push(b'\n');
        if !options.no_patch && commit.parents.len() > 1 && !options.separate {
            out.push(b'\n');
        }
        return;
    }

    let mut header = b"commit ".to_vec();
    header.extend_from_slice(oid.to_hex().as_bytes());
    if let Some(parent) = from {
        header.extend_from_slice(b" (from ");
        header.extend_from_slice(parent.to_hex().as_bytes());
        header.push(b')');
    }
    if let Some(palette) = options.diff.palette {
        crate::color::Palette::paint(out, &palette.diff_commit, &header);
    } else {
        out.extend_from_slice(&header);
    }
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

    crate::log::append_pretty_message(out, commit.message.as_slice());
    out.push(b'\n');
}

fn subject(commit: &Commit) -> &[u8] {
    commit
        .message
        .split(|&byte| byte == b'\n')
        .next()
        .unwrap_or_default()
}

fn append_format(out: &mut Vec<u8>, format: &str, oid: GitOid, commit: &Commit) {
    let mut chars = format.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '%' {
            out.push(character as u8);
            continue;
        }
        let Some(next) = chars.next() else {
            out.push(b'%');
            break;
        };
        match next {
            '%' => out.push(b'%'),
            'n' => out.push(b'\n'),
            'x' => {
                let high = chars.next();
                let low = chars.next();
                match (high, low) {
                    (Some(high), Some(low))
                        if high.is_ascii_hexdigit() && low.is_ascii_hexdigit() =>
                    {
                        let text = format!("{high}{low}");
                        if let Ok(value) = u8::from_str_radix(&text, 16) {
                            out.push(value);
                        } else {
                            out.push(b'%');
                            out.extend_from_slice(text.as_bytes());
                        }
                    }
                    (high, low) => {
                        out.push(b'%');
                        out.push(b'x');
                        if let Some(high) = high {
                            out.extend_from_slice(high.to_string().as_bytes());
                        }
                        if let Some(low) = low {
                            out.extend_from_slice(low.to_string().as_bytes());
                        }
                    }
                }
            }
            'H' => out.extend_from_slice(oid.to_hex().as_bytes()),
            'h' => out.extend_from_slice(&oid.to_hex().as_bytes()[..7]),
            'T' => out.extend_from_slice(commit.tree.to_hex().as_bytes()),
            't' => out.extend_from_slice(&commit.tree.to_hex().as_bytes()[..7]),
            'P' => {
                for (index, parent) in commit.parents.iter().enumerate() {
                    if index != 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(parent.to_hex().as_bytes());
                }
            }
            'p' => {
                for (index, parent) in commit.parents.iter().enumerate() {
                    if index != 0 {
                        out.push(b' ');
                    }
                    out.extend_from_slice(&parent.to_hex().as_bytes()[..7]);
                }
            }
            's' => out.extend_from_slice(subject(commit)),
            'a' | 'c' => {
                let identity = if next == 'a' {
                    &commit.author
                } else {
                    &commit.committer
                };
                match chars.next() {
                    Some('n') => out.extend_from_slice(identity.name.as_slice()),
                    Some('e') => out.extend_from_slice(identity.email.as_slice()),
                    Some('d') => out.extend_from_slice(
                        format_git_date(identity.timestamp, identity.timezone_offset_minutes)
                            .as_bytes(),
                    ),
                    Some(other) => {
                        out.push(b'%');
                        out.extend_from_slice(next.to_string().as_bytes());
                        out.extend_from_slice(other.to_string().as_bytes());
                    }
                    None => {
                        out.push(b'%');
                        out.extend_from_slice(next.to_string().as_bytes());
                    }
                }
            }
            _ => {
                out.push(b'%');
                out.extend_from_slice(next.to_string().as_bytes());
            }
        }
    }
}

fn wants_combined(diff: &DiffOptions<'_>) -> bool {
    diff.format == crate::diff::DiffFormat::Patch
        && diff.patch
        && !diff.stat
        && !diff.shortstat
        && !diff.summary
}

fn parent_tree(repo: &LocalRepository, parent: GitOid) -> Result<GitOid> {
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let raw = reader.read(parent)?;
    if raw.kind != ObjectKind::Commit {
        return Err(Error::CorruptObject(format!(
            "parent {parent} is a {}, expected commit",
            raw.kind
        )));
    }
    Ok(Commit::parse(&raw.data)?.tree)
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
        format_tag(&tag, true, &mut out, None);
        assert_eq!(out, b"tag v1\n\nm\xff\n\n");
    }
}
