//! Read-only and script plumbing delegated to the installed `git` binary.
//!
//! These commands run with inherited stdio and forward the child exit code unchanged. They do not
//! capture recovery views or open the pending journal: the delegated operations are read-only
//! except for `config` writes, which live outside git2 recovery state by design.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;

use crate::network::{
    reject_ext_protocol_os, run_git_passthrough, run_git_passthrough_unrestricted,
};
use crate::{Error, Result};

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

/// Global Git options forwarded to a delegated plumbing child.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlumbingContext {
    /// Working directory after global `-C` options have been applied.
    pub cwd: PathBuf,
    /// `-c name=value` overrides, in command-line order.
    pub configs: Vec<OsString>,
    /// Optional `--git-dir` value.
    pub git_dir: Option<PathBuf>,
    /// Optional `--work-tree` value.
    pub work_tree: Option<PathBuf>,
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
        PlumbingCommand::Reflog => reject_destructive_reflog(args),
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
/// # Errors
///
/// Returns an error if [`validate`] refuses the arguments, the Git executable cannot be started,
/// or the working directory is missing. A non-zero child exit is returned as its exit code.
pub fn run(context: &PlumbingContext, command: PlumbingCommand, args: &[OsString]) -> Result<i32> {
    validate(command, args)?;
    let mut git_args = Vec::with_capacity(args.len() + 8);
    for config in &context.configs {
        git_args.push(OsString::from("-c"));
        git_args.push(config.clone());
    }
    if let Some(git_dir) = &context.git_dir {
        git_args.push(OsString::from("--git-dir"));
        git_args.push(git_dir.as_os_str().to_os_string());
    }
    if let Some(work_tree) = &context.work_tree {
        git_args.push(OsString::from("--work-tree"));
        git_args.push(work_tree.as_os_str().to_os_string());
    }
    git_args.push(OsString::from(command.name()));
    git_args.extend_from_slice(args);
    if command == PlumbingCommand::Config {
        // Config cannot execute a transport; skipping the internal override keeps `--list`
        // output identical to Git while user-supplied `-c` values are still forwarded above.
        run_git_passthrough_unrestricted(&context.cwd, &git_args)
    } else {
        run_git_passthrough(&context.cwd, &git_args)
    }
}

fn reject_destructive_reflog(args: &[OsString]) -> Result<()> {
    const DESTRUCTIVE: [&[u8]; 3] = [b"expire", b"delete", b"drop"];
    for arg in args {
        if DESTRUCTIVE.contains(&arg.as_bytes()) {
            return Err(Error::UnsupportedRepository(format!(
                "`git2 reflog {}` rewrites or deletes reflog history; use git directly",
                arg.to_string_lossy()
            )));
        }
    }
    Ok(())
}

fn reject_upload_pack(args: &[OsString]) -> Result<()> {
    for arg in args {
        let bytes = arg.as_bytes();
        // `--upload-pack` has no short spelling other than `-u`; `-u<exec>` is also accepted by
        // Git's option parser.
        if bytes.starts_with(b"-u")
            || bytes == b"--upload-pack"
            || bytes.starts_with(b"--upload-pack=")
        {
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
    for arg in args {
        if option_matches(arg, "--remote") || option_matches(arg, "--exec") {
            return Err(Error::UnsupportedRepository(
                "`archive --remote`/`--exec` fetches or executes a remote program; use git directly"
                    .to_owned(),
            ));
        }
    }
    Ok(())
}

fn reject_lost_found(args: &[OsString]) -> Result<()> {
    if args.iter().any(|arg| arg.as_bytes() == b"--lost-found") {
        return Err(Error::UnsupportedRepository(
            "`fsck --lost-found` writes into .git/lost-found; use git directly".to_owned(),
        ));
    }
    Ok(())
}

fn option_matches(arg: &OsString, name: &str) -> bool {
    let bytes = arg.as_bytes();
    let name = name.as_bytes();
    bytes == name || (bytes.starts_with(name) && bytes.get(name.len()) == Some(&b'='))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn destructive_reflog_subcommands_are_refused() {
        for subcommand in ["expire", "delete", "drop"] {
            let error = validate(PlumbingCommand::Reflog, &args(&[subcommand])).unwrap_err();
            assert!(error.to_string().contains("use git directly"), "{error}");
        }
        assert!(validate(PlumbingCommand::Reflog, &args(&["show", "HEAD"])).is_ok());
        assert!(validate(PlumbingCommand::Reflog, &args(&["--all"])).is_ok());
    }

    #[test]
    fn upload_pack_ext_urls_archive_transport_and_lost_found_are_refused() {
        for value in ["--upload-pack", "--upload-pack=evil", "-u", "-uevil"] {
            assert!(
                validate(PlumbingCommand::LsRemote, &args(&[value])).is_err(),
                "{value}"
            );
        }
        assert!(validate(PlumbingCommand::LsRemote, &args(&["EXT::sh -c whoami"])).is_err());
        assert!(validate(PlumbingCommand::LsRemote, &args(&["origin"])).is_ok());
        for value in ["--remote", "--remote=evil", "--exec", "--exec=evil"] {
            assert!(
                validate(PlumbingCommand::Archive, &args(&[value, "HEAD"])).is_err(),
                "{value}"
            );
        }
        assert!(validate(PlumbingCommand::Archive, &args(&["-o", "x.tar", "HEAD"])).is_ok());
        assert!(validate(PlumbingCommand::Fsck, &args(&["--lost-found"])).is_err());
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
