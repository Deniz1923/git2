//! Read-only `git2 range-diff` support.
//!
//! `range-diff` is delegated to installed Git for the diff itself. The convenience form
//! `--op` is computed natively: it resolves the operation's before/after views, finds the
//! named reference in each, takes its commit, and derives a merge base so the CLI can run
//! `git range-diff <base>..<before> <base>..<after>`.
//!
//! The native `range-diff` implementation is planned for Milestone 30.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use bstr::BString;

use crate::network::run_git_passthrough;
use crate::object::GitOid;
use crate::recovery::{IdPrefix, RecordKind, View};
use crate::refs;
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::transaction::{RecoveryRepository, escape_path_bytes};
use crate::{Error, Result};

/// Run `git range-diff` with every caller argument forwarded unchanged.
///
/// # Errors
///
/// Returns an error if an argument could execute a program or reach the network, or if Git
/// cannot be started in `cwd`.
pub fn run_passthrough(cwd: &Path, args: &[OsString]) -> Result<i32> {
    validate_passthrough_args(args)?;
    let mut command_args = Vec::with_capacity(args.len() + 1);
    command_args.push(OsString::from("range-diff"));
    command_args.extend_from_slice(args);
    run_git_passthrough(cwd, &command_args)
}

/// Compare the before/after tips of `reference` across one operation.
///
/// `reference` defaults to the ref `HEAD` pointed to in the operation's before view.
/// Annotated tags are peeled to their commit.
///
/// # Errors
///
/// Returns an error if the operation is unknown, the reference is absent from either view,
/// both views resolve the reference to the same commit, the two commits have no common
/// ancestor, an object needed for the ancestry walk is missing, or Git cannot be started.
pub fn run_operation(
    cwd: &Path,
    recovery: &RecoveryRepository,
    operation: &str,
    reference: Option<&OsStr>,
) -> Result<i32> {
    let (before, after) = operation_range(recovery, operation, reference)?;
    // `A...B` makes Git pick the merge base itself, exactly as `git range-diff` would.
    run_git_passthrough(
        cwd,
        &[
            OsString::from("range-diff"),
            OsString::from(format!("{before}...{after}")),
        ],
    )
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
