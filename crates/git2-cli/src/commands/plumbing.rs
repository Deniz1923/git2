//! Shared table-driven dispatch for plumbing commands delegated to installed Git.

use std::ffi::OsString;

use anyhow::Context;
use git2_core::plumbing::{self, PlumbingCommand, PlumbingContext};

use super::CliHandledError;
use super::delegated::passthrough_exit;
use crate::cli::GlobalArgs;

/// Exit status used for a refusal that happens before any `git` process is started.
pub(crate) const EXIT_REFUSED: u8 = 2;

pub(crate) fn run_plumbing(
    name: &str,
    args: &[OsString],
    global: &GlobalArgs,
) -> anyhow::Result<()> {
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
    let context = PlumbingContext {
        cwd: std::env::current_dir().context("could not determine current working directory")?,
        configs: global.configs.clone(),
        git_dir: global.git_dir.clone(),
        work_tree: global.work_tree.clone(),
    };
    let code = plumbing::run(&context, command, args)
        .context("could not run delegated git plumbing command")?;
    passthrough_exit(code)
}
