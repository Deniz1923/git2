//! Native repository initialization command.

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::PathBuf;

use anyhow::bail;
use git2_core::init::{self, InitOptions};
use git2_core::object::ObjectFormat;

use super::recovery::print_adoption;
use crate::cli::InitArgs;

pub(crate) fn run_init(args: &InitArgs) -> anyhow::Result<()> {
    if args.bare {
        bail!("--bare is not supported: git2 only manages non-bare repositories with a worktree");
    }
    if args.template.is_some() {
        bail!("--template is not supported");
    }
    if args.separate_git_dir.is_some() {
        bail!("--separate-git-dir is not supported");
    }
    if args.shared.is_some() {
        bail!("--shared is not supported");
    }

    let object_format = match args.object_format.as_deref() {
        Some("sha1") => Some(ObjectFormat::Sha1),
        Some("sha256") => Some(ObjectFormat::Sha256),
        Some(other) => bail!("unsupported --object-format {other:?}; expected sha1 or sha256"),
        None => None,
    };
    let directory = args
        .directory
        .clone()
        .map_or_else(|| PathBuf::from("."), PathBuf::from);
    let options = InitOptions {
        initial_branch: args.initial_branch.clone(),
        object_format,
        adopt: !args.no_adopt,
        ..InitOptions::default()
    };

    let outcome = init::init(&directory, &options)?;

    if outcome.reinitialized
        && let Some(branch) = &args.initial_branch
    {
        eprintln!("warning: re-init: ignored --initial-branch={branch}");
    }

    if !args.quiet {
        let prefix = if outcome.reinitialized {
            "Reinitialized existing"
        } else {
            "Initialized empty"
        };
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(prefix.as_bytes())?;
        stdout.write_all(b" Git repository in ")?;
        stdout.write_all(outcome.git_dir.as_os_str().as_bytes())?;
        stdout.write_all(b"/\n")?;
        stdout.flush()?;
        drop(stdout);
        if let Some(adoption) = &outcome.adoption {
            print_adoption(adoption);
        }
    }
    Ok(())
}
