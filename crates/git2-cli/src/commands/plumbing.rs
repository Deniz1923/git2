//! Shared table-driven dispatch for plumbing commands delegated to installed Git.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt as _;

use anyhow::Context;
use git2_core::plumbing::{self, PlumbingCommand};

use super::CliHandledError;
use super::delegated::passthrough_exit;

/// Exit status used for a refusal that happens before any `git` process is started.
pub(crate) const EXIT_REFUSED: u8 = 2;

pub(crate) fn run_plumbing(name: &str, args: &[OsString]) -> anyhow::Result<()> {
    let command = PlumbingCommand::from_name(name)
        .with_context(|| format!("`{name}` is not a delegated plumbing command"))?;
    if let Err(error) = plumbing::validate(command, args) {
        return Err(CliHandledError {
            code: EXIT_REFUSED,
            message: error.to_string(),
            already_printed: false,
        }
        .into());
    }
    let is_help = args
        .iter()
        .take_while(|a| a.as_bytes() != b"--")
        .any(|a| matches!(a.as_bytes(), b"-h" | b"--help"));
    let wants_pager = !is_help
        && match command {
            PlumbingCommand::Grep | PlumbingCommand::Blame | PlumbingCommand::Shortlog => true,
            PlumbingCommand::Reflog => !args
                .iter()
                .take_while(|a| a.as_bytes() != b"--")
                .filter(|a| !a.as_bytes().starts_with(b"-"))
                .take(1)
                .any(|a| a.as_bytes() == b"exists"),
            _ => false,
        };
    let pager = if wants_pager {
        Some(crate::pager::start(command.name(), true)?)
    } else {
        None
    };
    let code =
        plumbing::run(command, args).context("could not run delegated git plumbing command")?;
    drop(pager);
    passthrough_exit(code)
}
