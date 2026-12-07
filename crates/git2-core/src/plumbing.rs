//! Read-only and config plumbing in native Rust (except network `ls-remote`).
//!
//! All 12 local plumbing commands (including `config` writes) execute natively without
//! spawning `git` or touching `.git/git2/`. Only `ls-remote` (wire network transport)
//! delegates to installed Git.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::network::{reject_ext_protocol_os, run_git_passthrough};
use crate::options::{long_option, option_segment, short_option};
use crate::{Error, Result};

pub(crate) mod archive;
pub(crate) mod blame;
pub(crate) mod check_ignore;
pub(crate) mod config_read;
pub(crate) mod config_write;
pub(crate) mod describe;
pub(crate) mod fsck;
pub(crate) mod grep;
pub(crate) mod ls_files;
pub(crate) mod merge_base;
pub(crate) mod reflog_read;
pub(crate) mod rev_parse;
pub(crate) mod shortlog;

/// A Git plumbing subcommand that may be delegated to installed Git.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlumbingCommand {
    /// Read or write Git configuration.
    Config,
    /// Resolve revisions, object names, and repository paths.
    RevParse,
    /// Show reference logs.
    Reflog,
    /// Search tracked file contents.
    Grep,
    /// Show line-by-line revision attribution.
    Blame,
    /// Describe a commit using the most recent tag.
    Describe,
    /// Report ignored paths.
    CheckIgnore,
    /// Find common ancestors.
    MergeBase,
    /// List index and worktree files.
    LsFiles,
    /// List references in a remote repository.
    LsRemote,
    /// Summarize commit history by author.
    Shortlog,
    /// Verify repository object and ref integrity.
    Fsck,
    /// Create an archive of repository files.
    Archive,
}

impl PlumbingCommand {
    /// Resolve a CLI subcommand name to its plumbing command.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "config" => Self::Config,
            "rev-parse" => Self::RevParse,
            "reflog" => Self::Reflog,
            "grep" => Self::Grep,
            "blame" => Self::Blame,
            "describe" => Self::Describe,
            "check-ignore" => Self::CheckIgnore,
            "merge-base" => Self::MergeBase,
            "ls-files" => Self::LsFiles,
            "ls-remote" => Self::LsRemote,
            "shortlog" => Self::Shortlog,
            "fsck" => Self::Fsck,
            "archive" => Self::Archive,
            _ => return None,
        })
    }

    /// Canonical Git subcommand name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::RevParse => "rev-parse",
            Self::Reflog => "reflog",
            Self::Grep => "grep",
            Self::Blame => "blame",
            Self::Describe => "describe",
            Self::CheckIgnore => "check-ignore",
            Self::MergeBase => "merge-base",
            Self::LsFiles => "ls-files",
            Self::LsRemote => "ls-remote",
            Self::Shortlog => "shortlog",
            Self::Fsck => "fsck",
            Self::Archive => "archive",
        }
    }
}

/// Refuse destructive or program-executing plumbing forms before starting any `git` process.
///
/// `reflog expire`/`delete`/`drop` destroy history, `ls-remote --upload-pack`/`-u` and `ext::`
/// URLs execute a caller-chosen program, `archive --remote`/`--exec` fetch or execute remotely,
/// and `fsck --lost-found` writes into `.git/lost-found`.
///
/// # Errors
///
/// Returns [`Error::UnsupportedRepository`] for every refused form.
pub fn validate(command: PlumbingCommand, args: &[OsString]) -> Result<()> {
    match command {
        PlumbingCommand::Reflog => reject_mutating_reflog(args),
        PlumbingCommand::LsRemote => {
            reject_upload_pack(args)?;
            reject_ext_urls(args)
        }
        PlumbingCommand::Archive => reject_remote_archive(args),
        PlumbingCommand::Fsck => reject_lost_found(args),
        // `config --edit`/`-e` and `grep -O` are deliberately allowed: they only run a
        // user-chosen editor or pager, matching Git.
        PlumbingCommand::Config
        | PlumbingCommand::RevParse
        | PlumbingCommand::Grep
        | PlumbingCommand::Blame
        | PlumbingCommand::Describe
        | PlumbingCommand::CheckIgnore
        | PlumbingCommand::MergeBase
        | PlumbingCommand::LsFiles
        | PlumbingCommand::Shortlog => Ok(()),
    }
}

/// Run one validated plumbing command through installed `git` with inherited stdio.
///
/// Global `-c`, `--git-dir`, and `--work-tree` context is forwarded by the shared passthrough
/// helper; the working directory is the process directory after `initialize_globals` applied
/// `-C`.
///
/// # Errors
///
/// Returns an error if [`validate`] refuses the arguments, the Git executable cannot be started,
/// or the working directory is missing. A non-zero child exit is returned as its exit code.
pub fn run(command: PlumbingCommand, args: &[OsString]) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    run_in(&cwd, command, args)
}

#[doc(hidden)]
pub fn run_in(cwd: &Path, command: PlumbingCommand, args: &[OsString]) -> Result<i32> {
    validate(command, args)?;
    match command {
        PlumbingCommand::Config => {
            if config_read::is_write_invocation(args) {
                config_write::run(cwd, args)
            } else {
                config_read::run(cwd, args)
            }
        }
        PlumbingCommand::RevParse => rev_parse::run(cwd, args),
        PlumbingCommand::Reflog => reflog_read::run(cwd, args),
        PlumbingCommand::MergeBase => merge_base::run(cwd, args),
        PlumbingCommand::Describe => describe::run(cwd, args),
        PlumbingCommand::CheckIgnore => check_ignore::run(cwd, args),
        PlumbingCommand::LsFiles => ls_files::run(cwd, args),
        PlumbingCommand::Grep => grep::run(cwd, args),
        PlumbingCommand::Blame => blame::run(cwd, args),
        PlumbingCommand::Shortlog => shortlog::run(cwd, args),
        PlumbingCommand::Fsck => fsck::run(cwd, args),
        PlumbingCommand::Archive => archive::run(cwd, args),
        PlumbingCommand::LsRemote => {
            let mut git_args = Vec::with_capacity(args.len() + 1);
            git_args.push(OsString::from(command.name()));
            git_args.extend_from_slice(args);
            run_git_passthrough(cwd, &git_args)
        }
    }
}

fn reject_mutating_reflog(args: &[OsString]) -> Result<()> {
    // Git treats the first positional token as a subcommand only when it is one of its known
    // names; anything else is a ref for the default `show`. Requiring the read-only set among
    // known subcommands keeps `reflog HEAD` working while refusing `write` and history rewrites.
    const READ_ONLY: [&[u8]; 3] = [b"show", b"list", b"exists"];
    const KNOWN: [&[u8]; 7] = [
        b"show", b"list", b"exists", b"expire", b"delete", b"drop", b"write",
    ];
    let Some(first) = option_segment(args)
        .iter()
        .find(|arg| !arg.as_bytes().starts_with(b"-"))
    else {
        return Ok(());
    };
    let name = first.as_bytes();
    if KNOWN.contains(&name) && !READ_ONLY.contains(&name) {
        return Err(Error::UnsupportedRepository(format!(
            "`git2 reflog {}` rewrites or deletes reflog history; use git directly",
            first.to_string_lossy()
        )));
    }
    Ok(())
}

fn reject_upload_pack(args: &[OsString]) -> Result<()> {
    for arg in option_segment(args) {
        // `--upload-pack` has no short spelling other than `-u`; Git also accepts abbreviated
        // long options and clustered short flags such as `-qu`.
        if long_option(arg, "--upload-pack") || short_option(arg, b'u') {
            return Err(Error::UnsupportedRepository(
                "`ls-remote --upload-pack`/`-u` runs a caller-chosen program; use git directly"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

fn reject_ext_urls(args: &[OsString]) -> Result<()> {
    for arg in args {
        reject_ext_protocol_os(arg.as_os_str())?;
    }
    Ok(())
}

fn reject_remote_archive(args: &[OsString]) -> Result<()> {
    for arg in option_segment(args) {
        if long_option(arg, "--remote") || long_option(arg, "--exec") {
            return Err(Error::UnsupportedRepository(
                "`archive --remote`/`--exec` fetches or executes a remote program; use git directly"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

fn reject_lost_found(args: &[OsString]) -> Result<()> {
    if option_segment(args)
        .iter()
        .any(|arg| long_option(arg, "--lost-found"))
    {
        return Err(Error::UnsupportedRepository(
            "`fsck --lost-found` writes into .git/lost-found; use git directly".to_owned(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn destructive_reflog_subcommands_are_refused() {
        for subcommand in ["expire", "delete", "drop", "write"] {
            let error = validate(PlumbingCommand::Reflog, &args(&[subcommand])).unwrap_err();
            assert!(error.to_string().contains("use git directly"), "{error}");
        }
        assert!(validate(PlumbingCommand::Reflog, &args(&["show", "HEAD"])).is_ok());
        assert!(validate(PlumbingCommand::Reflog, &args(&["list"])).is_ok());
        assert!(validate(PlumbingCommand::Reflog, &args(&["exists", "HEAD"])).is_ok());
        assert!(validate(PlumbingCommand::Reflog, &args(&["--all"])).is_ok());
        assert!(validate(PlumbingCommand::Reflog, &args(&["HEAD"])).is_ok());
    }

    #[test]
    fn upload_pack_ext_urls_archive_transport_and_lost_found_are_refused() {
        for value in [
            "--upload-pack",
            "--upload-pack=evil",
            "--upl=evil",
            "--upload-p",
            "-u",
            "-uevil",
            "-qu",
        ] {
            assert!(
                validate(PlumbingCommand::LsRemote, &args(&[value])).is_err(),
                "{value}"
            );
        }
        assert!(validate(PlumbingCommand::LsRemote, &args(&["EXT::sh -c whoami"])).is_err());
        assert!(validate(PlumbingCommand::LsRemote, &args(&["origin"])).is_ok());
        for value in [
            "--remote",
            "--remote=evil",
            "--rem=evil",
            "--exec",
            "--exec=evil",
            "--ex=evil",
        ] {
            assert!(
                validate(PlumbingCommand::Archive, &args(&[value, "HEAD"])).is_err(),
                "{value}"
            );
        }
        assert!(validate(PlumbingCommand::Archive, &args(&["-o", "x.tar", "HEAD"])).is_ok());
        for value in ["--lost-found", "--lost"] {
            assert!(
                validate(PlumbingCommand::Fsck, &args(&[value])).is_err(),
                "{value}"
            );
        }
        assert!(validate(PlumbingCommand::Fsck, &args(&["--full", "--strict"])).is_ok());
    }

    #[test]
    fn config_editor_and_grep_pager_are_allowed() {
        assert!(validate(PlumbingCommand::Config, &args(&["--edit"])).is_ok());
        assert!(validate(PlumbingCommand::Config, &args(&["-e"])).is_ok());
        assert!(validate(PlumbingCommand::Grep, &args(&["-O", "needle"])).is_ok());
        assert!(
            validate(
                PlumbingCommand::Grep,
                &args(&["--open-files-in-pager", "cat"])
            )
            .is_ok()
        );
    }

    #[test]
    fn command_names_round_trip() {
        for name in [
            "config",
            "rev-parse",
            "reflog",
            "grep",
            "blame",
            "describe",
            "check-ignore",
            "merge-base",
            "ls-files",
            "ls-remote",
            "shortlog",
            "fsck",
            "archive",
        ] {
            let command = PlumbingCommand::from_name(name).unwrap();
            assert_eq!(command.name(), name);
        }
        assert!(PlumbingCommand::from_name("status").is_none());
    }
}
