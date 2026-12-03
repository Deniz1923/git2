//! Generated shell completions and manpages.

use std::io::Write;

use anyhow::Context;
use clap::CommandFactory;
use clap_complete::Generator;

use crate::cli::{Cli, CompletionArgs, ManpageArgs};

pub(crate) fn run_completion(args: &CompletionArgs) -> anyhow::Result<()> {
    let mut command = Cli::command();
    command.set_bin_name("git2");
    command.build();
    let mut stdout = std::io::stdout().lock();
    if let Err(error) = args.shell.try_generate(&command, &mut stdout)
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(error).context("could not write completion script to standard output");
    }
    match stdout.flush() {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(error).context("could not write completion script to standard output"),
    }
}

pub(crate) fn run_manpage(args: &ManpageArgs) -> anyhow::Result<()> {
    std::fs::create_dir_all(&args.directory)
        .with_context(|| format!("could not create {}", args.directory.display()))?;

    let command = Cli::command();
    write_manpage(&args.directory, "git2", &command)?;
    for subcommand in command.get_subcommands() {
        let name = subcommand.get_name();
        if name.is_empty() || name == "help" {
            continue;
        }
        write_manpage(&args.directory, &format!("git2-{name}"), subcommand)?;
    }
    Ok(())
}

fn write_manpage(
    directory: &std::path::Path,
    name: &str,
    command: &clap::Command,
) -> anyhow::Result<()> {
    let mut bytes = Vec::new();
    clap_mangen::Man::new(command.clone())
        .title(name.to_owned())
        .render(&mut bytes)
        .with_context(|| format!("could not render manpage for {name}"))?;
    let path = directory.join(format!("{name}.1"));
    std::fs::write(&path, bytes).with_context(|| format!("could not write {}", path.display()))
}
