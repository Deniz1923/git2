//! Native local Git workflow commands.

use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};

use anyhow::{Context, bail};
use git2_core::amend::{self, AmendMessage};
use git2_core::branch::{self, BranchOutcome};
use git2_core::clean::{self, CleanOptions};
use git2_core::commit::{self, CommitOptions, CommitOutcome};
use git2_core::diff::{self, DiffOptions};
use git2_core::hooks::HookOptions;
use git2_core::log::{self, DateMode, Decorate, LogFormat, LogQuery};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::LocalRepository;
use git2_core::reset::{self, ResetMode, ResetOutcome};
use git2_core::show;
use git2_core::signing::SignRequest;
use git2_core::stage::{self, AddOutcome};
use git2_core::stash::{self, StashOptions};
use git2_core::status::StatusOptions;
use git2_core::switch::{self, SwitchOutcome, SwitchTarget};
use git2_core::tag::{self, TagOutcome};
use git2_core::transaction::RecoveryRepository;
use git2_core::view_inspect::{self, ViewDiffOptions};

use super::ensure_no_pending;
use crate::cli::{
    BranchArgs, HookCliFlags, RenameThreshold, StashArgs, StashCommand, SwitchArgs, TagArgs,
};
use crate::failpoints::test_failpoint_hook;
use crate::json_out;

#[cfg(unix)]
pub(crate) fn run_status(
    nul: bool,
    find_renames: Option<RenameThreshold>,
    json: bool,
    paths: &[OsString],
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if RecoveryStore::exists(repository.git_dir()).context("could not check for recovery data")? {
        repository
            .import_external_changes()
            .context("could not import changes made outside git2")?;
    }
    let options = StatusOptions {
        find_renames: find_renames.is_some(),
        rename_threshold: find_renames.map(|threshold| threshold.0),
    };
    let status = if paths.is_empty() {
        repository
            .status_with_options(options)
            .context("could not calculate status")?
    } else {
        let cwd =
            std::env::current_dir().context("could not determine current working directory")?;
        repository
            .status_with_pathspec(options, &cwd, paths)
            .context("could not calculate status")?
    };
    if json {
        json_out::print_json(&json_out::status_json(&status));
        return Ok(());
    }
    io::stdout()
        .lock()
        .write_all(&status.porcelain_v1(nul))
        .context("could not write status to standard output")
}

#[cfg(unix)]
pub(crate) fn run_diff(
    staged: bool,
    view: Option<&str>,
    stat: bool,
    json: bool,
    args: &[OsString],
    paths: &[OsString],
) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let separator = std::env::args_os()
        .skip(1)
        .any(|arg| arg == OsStr::new("--"));
    if let Some(raw_view) = view {
        let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
        let store = view_inspect::bound_store(&recovery);
        let base_view = view_inspect::resolve_view_id(&store, raw_view)
            .with_context(|| format!("could not resolve --view {raw_view}"))?;
        let (target_view, resolved_paths) = view_inspect::resolve_view_diff_args(
            &recovery, &cwd, base_view, args, paths, separator,
        )
        .context("could not resolve view diff arguments")?;
        let options = ViewDiffOptions {
            base_view,
            target_view,
            stat,
            paths: &resolved_paths,
        };
        if json {
            let report = view_inspect::diff_views_stat(&recovery, &cwd, &options)
                .context("could not calculate view diff")?;
            json_out::print_json(&json_out::diff_view_stat_json(&report));
            return Ok(());
        }
        let output = view_inspect::diff_views(&recovery, &cwd, &options)
            .context("could not calculate view diff")?;
        return io::stdout()
            .lock()
            .write_all(&output)
            .context("could not write diff to standard output");
    }
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let (commits, paths) = diff::resolve_diff_args(&repository, &cwd, args, paths, separator)
        .context("could not resolve diff arguments")?;
    let options = DiffOptions {
        staged,
        stat,
        commits: &commits,
        paths: &paths,
    };
    if json {
        let report =
            diff::diff_stat(&repository, &cwd, &options).context("could not calculate diff")?;
        json_out::print_json(&json_out::diff_git_stat_json(&report));
        return Ok(());
    }
    let output = diff::diff(&repository, &cwd, &options).context("could not calculate diff")?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write diff to standard output")
}

#[cfg(unix)]
pub(crate) fn run_show(
    view: Option<&str>,
    json: bool,
    object: Option<&OsStr>,
) -> anyhow::Result<()> {
    if let Some(raw_view) = view {
        let recovery = RecoveryRepository::open(".").context("repository is not adopted")?;
        let store = view_inspect::bound_store(&recovery);
        let view_id = view_inspect::resolve_view_id(&store, raw_view)
            .with_context(|| format!("could not resolve --view {raw_view}"))?;
        if json {
            if let Some(path) = object {
                let cwd = std::env::current_dir()
                    .context("could not determine current working directory")?;
                let report = view_inspect::inspect_view_path(
                    &store,
                    recovery.workdir(),
                    &cwd,
                    view_id,
                    path,
                )
                .with_context(|| format!("could not show path from view {view_id}"))?;
                json_out::print_json(&json_out::show_view_path_json(&report));
            } else {
                let report = view_inspect::inspect_view_metadata(&store, view_id)
                    .with_context(|| format!("could not inspect view {view_id}"))?;
                json_out::print_json(&json_out::show_view_metadata_json(&report));
            }
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        if let Some(path) = object {
            let cwd =
                std::env::current_dir().context("could not determine current working directory")?;
            view_inspect::show_view_path(
                &store,
                recovery.workdir(),
                &cwd,
                view_id,
                path,
                &mut stdout,
            )
            .with_context(|| format!("could not show path from view {view_id}"))?;
        } else {
            let output = view_inspect::show_view_metadata(&store, view_id)
                .with_context(|| format!("could not inspect view {view_id}"))?;
            stdout
                .write_all(&output)
                .context("could not write view metadata to standard output")?;
        }
        return Ok(());
    }
    let object_str = object
        .map(|raw| {
            raw.to_str()
                .context("object or revision argument must be valid UTF-8")
        })
        .transpose()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let output = show::show(&repository, object_str).context("could not show object")?;
    io::stdout()
        .lock()
        .write_all(&output)
        .context("could not write object to standard output")
}

#[cfg(unix)]
pub(crate) fn run_reset(soft: bool, _mixed: bool, hard: bool, commit: &str) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let mode = if soft {
        ResetMode::Soft
    } else if hard {
        ResetMode::Hard
    } else {
        ResetMode::Mixed
    };
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome = run_reset_apply(&repository, mode, commit)
        .with_context(|| format!("could not reset ({}) to {commit}", mode.as_str()))?;
    println!(
        "reset ({}) to {} at view {} as operation {}",
        mode.as_str(),
        outcome.target_commit,
        outcome.after_view,
        outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_add(all: bool, paths: &[OsString]) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let outcome =
        run_add_apply(&repository, &cwd, all, paths).context("could not stage changes")?;
    println!(
        "staged {} entries (removed {}) at view {} as operation {}",
        outcome.staged_count, outcome.removed_count, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_clean(
    dry_run: bool,
    force: bool,
    dirs: bool,
    paths: &[OsString],
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let options = CleanOptions {
        dry_run,
        force,
        dirs,
        paths: paths.to_vec(),
    };
    let cwd_rel = clean::cwd_relative(&repository, &cwd)?;
    if dry_run || !force {
        let plan = clean::plan(&repository, &cwd, &options).context("could not plan clean")?;
        let mut stdout = io::stdout().lock();
        for entry in &plan.entries {
            writeln!(
                stdout,
                "{}",
                clean::format_clean_line("Would remove ", entry, cwd_rel.as_slice())
            )?;
        }
        return Ok(());
    }
    let outcome =
        run_clean_apply(&repository, &cwd, &options).context("could not clean untracked files")?;
    let mut stdout = io::stdout().lock();
    for entry in &outcome.entries {
        writeln!(
            stdout,
            "{}",
            clean::format_clean_line("Removing ", entry, cwd_rel.as_slice())
        )?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_stash(args: StashArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    match args.command {
        None | Some(StashCommand::Push { .. }) => {
            let (include_untracked, message) = match &args.command {
                Some(StashCommand::Push {
                    include_untracked,
                    message,
                }) => (*include_untracked, message.clone()),
                _ => (args.include_untracked, args.message.clone()),
            };
            let options = StashOptions {
                include_untracked,
                message,
            };
            let outcome = stash::push_with_hook(&repository, &options, test_failpoint_hook())
                .context("could not stash local changes")?;
            let Some(outcome) = outcome else {
                println!("No local changes to save");
                return Ok(());
            };
            let mut stdout = io::stdout().lock();
            stdout.write_all(&outcome.message)?;
            stdout.write_all(b"\n")?;
        }
        Some(StashCommand::List) => {
            let entries = stash::list(&repository).context("could not list stash entries")?;
            let mut stdout = io::stdout().lock();
            for entry in entries {
                stdout.write_all(format!("stash@{{{}}}: ", entry.position).as_bytes())?;
                stdout.write_all(&entry.message)?;
                stdout.write_all(b"\n")?;
            }
        }
        Some(StashCommand::Show { patch, stash }) => {
            let output = stash::show(&repository, stash.as_deref(), patch)
                .context("could not show the stash")?;
            io::stdout().lock().write_all(&output)?;
        }
        Some(StashCommand::Apply { stash }) => {
            stash::apply_with_hook(&repository, stash.as_deref(), false, test_failpoint_hook())
                .context("could not apply the stash")?;
        }
        Some(StashCommand::Pop { stash }) => {
            let outcome =
                stash::apply_with_hook(&repository, stash.as_deref(), true, test_failpoint_hook())
                    .context("could not pop the stash")?;
            io::stdout().lock().write_all(&outcome.message)?;
            println!();
        }
        Some(StashCommand::Drop { stash }) => {
            let outcome =
                stash::drop_with_hook(&repository, stash.as_deref(), test_failpoint_hook())
                    .context("could not drop the stash entry")?;
            io::stdout().lock().write_all(&outcome.message)?;
            println!();
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_commit(
    amend: bool,
    message: Option<&str>,
    no_edit: bool,
    gpg_sign: Option<&Option<String>>,
    no_gpg_sign: bool,
    flags: HookCliFlags,
) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let options = CommitOptions {
        sign: commit_sign_request(gpg_sign, no_gpg_sign),
        hooks: HookOptions::resolve(&repository, flags.run_hooks, flags.no_verify)
            .context("could not resolve hook policy")?,
    };
    if amend {
        let selection = match (message, no_edit) {
            (Some(message), false) => AmendMessage::Message(message),
            (None, true) => AmendMessage::NoEdit,
            _ => bail!("--amend requires exactly one of -m <message> or --no-edit"),
        };
        let outcome = run_commit_amend_apply(&repository, selection, options)
            .context("could not amend commit")?;
        println!(
            "amended {} (tree {}) at view {} as operation {}",
            outcome.commit_oid, outcome.tree_oid, outcome.after_view, outcome.operation_id
        );
        for warning in &outcome.warnings {
            eprintln!("{warning}");
        }
    } else {
        if no_edit {
            bail!("--no-edit requires --amend");
        }
        let message = message.ok_or_else(|| anyhow::anyhow!("commit requires -m <message>"))?;
        let outcome =
            run_commit_apply(&repository, message, options).context("could not create commit")?;
        println!(
            "committed {} (tree {}) at view {} as operation {}",
            outcome.commit_oid, outcome.tree_oid, outcome.after_view, outcome.operation_id
        );
        for warning in &outcome.warnings {
            eprintln!("{warning}");
        }
    }
    Ok(())
}

#[cfg(unix)]
fn commit_sign_request(gpg_sign: Option<&Option<String>>, no_gpg_sign: bool) -> SignRequest<'_> {
    if no_gpg_sign {
        SignRequest::NoSign
    } else if let Some(key) = gpg_sign {
        SignRequest::Sign(key.as_deref())
    } else {
        SignRequest::Configured
    }
}

#[cfg(unix)]
pub(crate) fn run_log(args: &crate::cli::LogArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let cwd = std::env::current_dir().context("could not determine current working directory")?;
    let separator = std::env::args_os()
        .skip(1)
        .any(|arg| arg == OsStr::new("--"));
    let (revisions, paths) =
        log::resolve_log_args(&repository, &cwd, &args.args, &args.paths, separator)
            .context("could not resolve log arguments")?;

    let format = if let Some(raw) = args.format.as_deref().or(args.pretty.as_deref()) {
        parse_log_format(raw)?
    } else if args.oneline {
        LogFormat::Oneline
    } else {
        LogFormat::Medium
    };
    let date = parse_date_mode(&args.date)?;
    let decorate = if args.no_decorate {
        Decorate::None
    } else if let Some(raw) = args.decorate.as_deref() {
        match raw.to_ascii_lowercase().as_str() {
            "short" | "true" | "yes" | "1" | "on" => Decorate::Short,
            "full" => Decorate::Full,
            "no" | "false" | "0" | "off" => Decorate::None,
            "auto" => Decorate::Auto,
            other => bail!("invalid --decorate value {other:?}"),
        }
    } else {
        Decorate::Auto
    };
    let query = LogQuery {
        revisions,
        paths,
        max_count: args.max_count,
        skip: args.skip.unwrap_or(0),
        all: args.all,
        branches: args.branches,
        tags: args.tags,
        remotes: args.remotes,
        first_parent: args.first_parent,
        merges: args.merges,
        no_merges: args.no_merges,
        reverse: args.reverse,
        topo_order: args.topo_order,
        date_order: args.date_order,
        full_history: args.full_history,
        format,
        date,
        abbrev: args.abbrev.unwrap_or(7),
        oneline_full: args.no_abbrev_commit,
        abbrev_header: args.abbrev_commit,
        decorate,
        stdout_is_tty: io::stdout().is_terminal(),
        graph: args.graph,
        stat: args.stat,
        patch: args.patch,
        name_only: args.name_only,
        name_status: args.name_status,
        author: args.author.clone(),
        committer: args.committer.clone(),
        grep: args.grep.clone(),
        all_match: args.all_match,
        ignore_case: args.ignore_case,
        since: args.since.clone(),
        until: args.until.clone(),
    };
    let mut stdout = io::stdout().lock();
    log::run(&repository, &cwd, &query, &mut stdout).context("could not walk commit history")?;
    Ok(())
}

#[cfg(unix)]
fn parse_log_format(raw: &str) -> anyhow::Result<LogFormat> {
    if let Some(template) = raw.strip_prefix("format:") {
        return Ok(LogFormat::Pretty {
            template: template.to_owned(),
            separator: true,
        });
    }
    if let Some(template) = raw.strip_prefix("tformat:") {
        return Ok(LogFormat::Pretty {
            template: template.to_owned(),
            separator: false,
        });
    }
    Ok(match raw {
        "oneline" => LogFormat::OnelinePretty,
        "short" => LogFormat::Short,
        "medium" => LogFormat::Medium,
        "full" => LogFormat::Full,
        "fuller" => LogFormat::Fuller,
        "raw" => LogFormat::Raw,
        "" => LogFormat::Pretty {
            template: String::new(),
            separator: false,
        },
        other if other.contains('%') => LogFormat::Pretty {
            template: other.to_owned(),
            separator: false,
        },
        other => bail!("invalid --pretty/--format value {other:?}"),
    })
}

#[cfg(unix)]
fn parse_date_mode(raw: &str) -> anyhow::Result<DateMode> {
    Ok(match raw {
        "default" => DateMode::Default,
        "iso" | "iso8601" => DateMode::Iso,
        "iso-strict" | "iso8601-strict" => DateMode::IsoStrict,
        "relative" | "local" => DateMode::Relative,
        "short" => DateMode::Short,
        "raw" => DateMode::Raw,
        "unix" => DateMode::Unix,
        other => bail!("invalid --date value {other:?}"),
    })
}

#[cfg(unix)]
pub(crate) fn run_branch(args: &BranchArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if args.delete || args.force_delete {
        let [name] = args.args.as_slice() else {
            bail!("usage: git2 branch (-d | -D) <branch-name>");
        };
        let force = args.force_delete;
        let outcome =
            run_branch_delete(&repository, name, force).context("could not delete branch")?;
        let short_oid = &outcome.target_commit.to_hex()[..7];
        println!(
            "deleted branch {name} (was {short_oid}) at view {} as operation {}",
            outcome.after_view, outcome.operation_id
        );
        return Ok(());
    }
    if args.move_branch {
        let (old_name, new_name) = match args.args.as_slice() {
            [new_name] => (None, new_name.as_str()),
            [old_name, new_name] => (Some(old_name.as_str()), new_name.as_str()),
            _ => bail!("usage: git2 branch -m [<old-branch>] <new-branch>"),
        };
        let outcome = run_branch_rename(&repository, old_name, new_name)
            .context("could not rename branch")?;
        if outcome.changed {
            println!(
                "renamed branch to {new_name} at view {} as operation {}",
                outcome.after_view, outcome.operation_id
            );
        } else {
            println!("branch {new_name} already has that name");
        }
        return Ok(());
    }
    if args.args.is_empty() {
        let listing = branch::list(&repository).context("could not list branches")?;
        let mut stdout = io::stdout().lock();
        if let Some((oid, subject)) = &listing.detached_head {
            let short = &oid.to_hex()[..7];
            if args.verbose {
                write!(stdout, "* (HEAD detached at {short}) ")?;
                stdout.write_all(subject.as_slice())?;
                writeln!(stdout)?;
            } else {
                writeln!(stdout, "* (HEAD detached at {short})")?;
            }
        }
        for entry in &listing.branches {
            let marker = if entry.is_current { '*' } else { ' ' };
            write!(stdout, "{marker} ")?;
            stdout.write_all(entry.name.as_slice())?;
            if args.verbose {
                let short = &entry.oid.to_hex()[..7];
                write!(stdout, " {short} ")?;
                stdout.write_all(entry.subject.as_slice())?;
            }
            writeln!(stdout)?;
        }
        return Ok(());
    }
    if args.verbose {
        bail!("--verbose cannot be combined with branch creation");
    }
    let (name, start_point) = match args.args.as_slice() {
        [name] => (name.as_str(), None),
        [name, start_point] => (name.as_str(), Some(start_point.as_str())),
        _ => bail!("usage: git2 branch <name> [<start-point>]"),
    };
    let outcome =
        run_branch_create(&repository, name, start_point).context("could not create branch")?;
    let short_oid = &outcome.target_commit.to_hex()[..7];
    println!(
        "created branch {name} at {short_oid} (view {} as operation {})",
        outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_switch(args: SwitchArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let target = if let Some(name) = args.create {
        SwitchTarget::Create {
            name,
            start_point: args.target,
            force: false,
        }
    } else if let Some(name) = args.force_create {
        SwitchTarget::Create {
            name,
            start_point: args.target,
            force: true,
        }
    } else if args.detach {
        SwitchTarget::Detach {
            commit: args.target,
        }
    } else {
        let Some(name) = args.target else {
            bail!(
                "usage: git2 switch (<branch> | -c <new-branch> | -C <new-branch> | --detach [<commit>])"
            );
        };
        SwitchTarget::Branch(name)
    };

    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    let options = HookOptions::resolve(&repository, args.run_hooks, false)
        .context("could not resolve hook policy")?;
    let outcome = run_switch_apply(&repository, &target, options).context("could not switch")?;
    for warning in &outcome.warnings {
        eprintln!("{warning}");
    }
    let short_oid = &outcome.target_commit.to_hex()[..7];
    if !outcome.changed {
        if let Some(branch) = &outcome.branch {
            let mut stdout = io::stdout().lock();
            stdout.write_all(b"Already on '")?;
            stdout.write_all(branch.as_slice())?;
            writeln!(stdout, "'")?;
        } else {
            println!("HEAD is already at {short_oid}");
        }
        return Ok(());
    }
    if outcome.detached {
        println!(
            "HEAD is now at {short_oid} (view {} as operation {})",
            outcome.after_view, outcome.operation_id
        );
    } else if let Some(branch) = &outcome.branch {
        let mut stdout = io::stdout().lock();
        stdout.write_all(b"Switched to branch '")?;
        stdout.write_all(branch.as_slice())?;
        writeln!(
            stdout,
            "' (view {} as operation {})",
            outcome.after_view, outcome.operation_id
        )?;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn run_tag(args: &TagArgs) -> anyhow::Result<()> {
    ensure_no_pending()?;
    let repository =
        LocalRepository::discover(".").context("could not open this supported Git repository")?;
    if args.delete {
        let [name] = args.args.as_slice() else {
            bail!("usage: git2 tag -d <tag-name>");
        };
        let outcome = run_tag_delete(&repository, name).context("could not delete tag")?;
        println!(
            "deleted tag {name} (was {}) at view {} as operation {}",
            outcome.tag_oid, outcome.after_view, outcome.operation_id
        );
        return Ok(());
    }
    if args.list || (args.args.is_empty() && !args.annotate && args.message.is_none()) {
        if !args.args.is_empty() {
            bail!("`git2 tag -l` does not accept pattern filters yet");
        }
        let tags = tag::list(&repository).context("could not list tags")?;
        let mut stdout = io::stdout().lock();
        for entry in tags {
            stdout.write_all(entry.name.as_slice())?;
            writeln!(stdout)?;
        }
        return Ok(());
    }

    let (name, target) = match args.args.as_slice() {
        [name] => (name.as_str(), None),
        [name, target] => (name.as_str(), Some(target.as_str())),
        _ => bail!("usage: git2 tag [-a|-s|-u <keyid> -m <message>] <tag-name> [<commit>]"),
    };
    if args.annotate || args.message.is_some() || args.sign || args.local_user.is_some() {
        let Some(message) = args.message.as_deref() else {
            bail!("annotated tag requires `-m <message>`");
        };
        let sign = if let Some(key) = args.local_user.as_deref() {
            SignRequest::Sign(Some(key))
        } else if args.sign {
            SignRequest::Sign(None)
        } else {
            SignRequest::Configured
        };
        let outcome = run_tag_create_annotated(&repository, name, message, target, sign)
            .context("could not create annotated tag")?;
        println!(
            "created annotated tag {name} ({}) at view {} as operation {}",
            outcome.tag_oid, outcome.after_view, outcome.operation_id
        );
        return Ok(());
    }
    let outcome =
        run_tag_create_lightweight(&repository, name, target).context("could not create tag")?;
    println!(
        "created tag {name} ({}) at view {} as operation {}",
        outcome.tag_oid, outcome.after_view, outcome.operation_id
    );
    Ok(())
}

#[cfg(all(unix, debug_assertions))]
fn run_branch_create(
    repository: &LocalRepository,
    name: &str,
    start_point: Option<&str>,
) -> git2_core::Result<BranchOutcome> {
    branch::create_with_hook(repository, name, start_point, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_branch_create(
    repository: &LocalRepository,
    name: &str,
    start_point: Option<&str>,
) -> git2_core::Result<BranchOutcome> {
    branch::create(repository, name, start_point)
}

#[cfg(all(unix, debug_assertions))]
fn run_branch_delete(
    repository: &LocalRepository,
    name: &str,
    force: bool,
) -> git2_core::Result<BranchOutcome> {
    branch::delete_with_hook(repository, name, force, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_branch_delete(
    repository: &LocalRepository,
    name: &str,
    force: bool,
) -> git2_core::Result<BranchOutcome> {
    branch::delete(repository, name, force)
}

#[cfg(all(unix, debug_assertions))]
fn run_branch_rename(
    repository: &LocalRepository,
    old_name: Option<&str>,
    new_name: &str,
) -> git2_core::Result<BranchOutcome> {
    branch::rename_with_hook(repository, old_name, new_name, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_branch_rename(
    repository: &LocalRepository,
    old_name: Option<&str>,
    new_name: &str,
) -> git2_core::Result<BranchOutcome> {
    branch::rename(repository, old_name, new_name)
}

#[cfg(all(unix, debug_assertions))]
fn run_switch_apply(
    repository: &LocalRepository,
    target: &SwitchTarget,
    options: HookOptions,
) -> git2_core::Result<SwitchOutcome> {
    switch::apply_with_options_with_hook(repository, target, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_switch_apply(
    repository: &LocalRepository,
    target: &SwitchTarget,
    options: HookOptions,
) -> git2_core::Result<SwitchOutcome> {
    switch::apply_with_options(repository, target, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_tag_create_lightweight(
    repository: &LocalRepository,
    name: &str,
    target: Option<&str>,
) -> git2_core::Result<TagOutcome> {
    tag::create_lightweight_with_hook(repository, name, target, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_create_lightweight(
    repository: &LocalRepository,
    name: &str,
    target: Option<&str>,
) -> git2_core::Result<TagOutcome> {
    tag::create_lightweight(repository, name, target)
}

#[cfg(all(unix, debug_assertions))]
fn run_tag_create_annotated(
    repository: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_with_sign_and_hook(
        repository,
        name,
        message,
        target,
        sign,
        test_failpoint_hook(),
    )
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_create_annotated(
    repository: &LocalRepository,
    name: &str,
    message: &str,
    target: Option<&str>,
    sign: SignRequest<'_>,
) -> git2_core::Result<TagOutcome> {
    tag::create_annotated_with_sign(repository, name, message, target, sign)
}

#[cfg(all(unix, debug_assertions))]
fn run_tag_delete(repository: &LocalRepository, name: &str) -> git2_core::Result<TagOutcome> {
    tag::delete_with_hook(repository, name, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_tag_delete(repository: &LocalRepository, name: &str) -> git2_core::Result<TagOutcome> {
    tag::delete(repository, name)
}

#[cfg(all(unix, debug_assertions))]
fn run_add_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    all: bool,
    paths: &[OsString],
) -> git2_core::Result<AddOutcome> {
    stage::apply_with_hook(repository, cwd, all, paths, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_add_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    all: bool,
    paths: &[OsString],
) -> git2_core::Result<AddOutcome> {
    stage::apply(repository, cwd, all, paths)
}

#[cfg(all(unix, debug_assertions))]
fn run_clean_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &CleanOptions,
) -> git2_core::Result<git2_core::clean::CleanOutcome> {
    clean::apply_with_hook(repository, cwd, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_clean_apply(
    repository: &LocalRepository,
    cwd: &std::path::Path,
    options: &CleanOptions,
) -> git2_core::Result<git2_core::clean::CleanOutcome> {
    clean::apply(repository, cwd, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_commit_apply(
    repository: &LocalRepository,
    message: &str,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_with_options_with_hook(repository, message, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_commit_apply(
    repository: &LocalRepository,
    message: &str,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    commit::apply_with_options(repository, message, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_commit_amend_apply(
    repository: &LocalRepository,
    message: AmendMessage<'_>,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    amend::apply_with_options_with_hook(repository, message, options, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_commit_amend_apply(
    repository: &LocalRepository,
    message: AmendMessage<'_>,
    options: CommitOptions<'_>,
) -> git2_core::Result<CommitOutcome> {
    amend::apply_with_options(repository, message, options)
}

#[cfg(all(unix, debug_assertions))]
fn run_reset_apply(
    repository: &LocalRepository,
    mode: ResetMode,
    commit: &str,
) -> git2_core::Result<ResetOutcome> {
    reset::apply_with_hook(repository, mode, commit, test_failpoint_hook())
}

#[cfg(all(unix, not(debug_assertions)))]
fn run_reset_apply(
    repository: &LocalRepository,
    mode: ResetMode,
    commit: &str,
) -> git2_core::Result<ResetOutcome> {
    reset::apply(repository, mode, commit)
}
