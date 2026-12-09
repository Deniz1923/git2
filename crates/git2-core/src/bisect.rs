//! Native interruption-safe `git2 bisect` sessions inside the 4-phase journal.
//!
//! Single-step mutating commands (`start`, `good`, `bad`, `old`, `new`, `skip`, `reset`,
//! `replay`) execute inside `pending/active` using [`Action::WritePseudoFile`] (for `BISECT_*`)
//! and `Action::WriteRef`/`RemoveRef` (for `refs/bisect/*` and `BISECT_HEAD`), plus checkout
//! actions from `switch::plan_checkout_only`. `bisect run` executes inside
//! `pending/delegated` and spawns only the user-supplied test command. Read-only queries (`log`,
//! `terms`, `visualize`/`view`) run natively without touching the journal.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{IsTerminal as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use bstr::BString;

use crate::delegate::{self, DelegateOutcome, DelegateStatus};
use crate::diff::{self, DiffOptions};
use crate::log::{self, Decorate, LogFormat, LogQuery};
use crate::network::format_delegated_argv;
use crate::object::{Commit, GitOid, ObjectKind};
use crate::options::long_option;
use crate::pathspec::Pathspec;
use crate::recovery::{MAX_CAS_BYTES, RecoveryStore, RefStorage};
use crate::reflog;
use crate::refs;
use crate::repository::{LocalRepository, known_cas_for_view};
use crate::reset::{persist_target_view, rebuild_refs, trim_newline};
use crate::restore::{decode_view_index_readonly, ensure_no_foreign_locks, split_refs};
use crate::retention::MAX_OBJECT_BYTES;
use crate::store::{BoundedReader, ObjectStore};
use crate::switch;
use crate::transaction::{self, Action, DelegatedExit, Failpoint, MutationPlan, PseudoState};
use crate::{Error, Result};

/// Options for `bisect start`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BisectStart {
    /// The commit known to be bad; omitted to start a session without marks.
    pub bad: Option<String>,
    /// Commits known to be good.
    pub good: Vec<String>,
    /// Replacement for the `good`/`old` term (`--term-old`).
    pub term_old: Option<String>,
    /// Replacement for the `bad`/`new` term (`--term-new`).
    pub term_new: Option<String>,
    /// Follow only the first parent when walking merge commits.
    pub first_parent: bool,
    /// Prepare the bisect without checking out the next commit.
    pub no_checkout: bool,
}

/// A commit-marking term accepted by `git bisect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectTerm {
    /// `good` (or a custom old term).
    Good,
    /// `bad` (or a custom new term).
    Bad,
    /// `old`, the custom-term spelling of [`Self::Good`].
    Old,
    /// `new`, the custom-term spelling of [`Self::Bad`].
    New,
}

impl BisectTerm {
    /// Git subcommand name used on the command line and in the recorded operation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Good => "good",
            Self::Bad => "bad",
            Self::Old => "old",
            Self::New => "new",
        }
    }
}

/// A mutating `git bisect` action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BisectAction {
    /// Start a session.
    Start(BisectStart),
    /// Mark commits with a term.
    Mark {
        /// Term to apply.
        term: BisectTerm,
        /// Revisions to mark; empty means the current checkout.
        revisions: Vec<String>,
    },
    /// Skip commits (or the current checkout when no revisions are given).
    Skip(Vec<String>),
    /// End the session and return to the original branch, or to `<commit>`.
    Reset(Option<String>),
    /// Replay a previously saved `bisect log` file.
    Replay(OsString),
    /// Run a command for every step of the session.
    Run(Vec<OsString>),
}

/// A read-only `git bisect` inspection command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BisectQuery {
    /// Show the session log.
    Log,
    /// Show the current good/bad (old/new) terms.
    Terms,
    /// Show the remaining candidate commits through native `log`.
    Visualize,
    /// Alias for [`Self::Visualize`].
    View,
}

impl BisectQuery {
    /// Subcommand name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Log => "log",
            Self::Terms => "terms",
            Self::Visualize => "visualize",
            Self::View => "view",
        }
    }
}

/// Run one mutating `bisect` step natively through the recovery journal.
///
/// # Errors
///
/// Returns an error if the repository is unadopted, another transaction or a conflicting Git
/// operation is in progress, a supplied revision does not name a commit, or execution fails.
pub fn execute(repo: &LocalRepository, action: &BisectAction) -> Result<DelegateOutcome> {
    execute_with_hook(repo, action, |_| Ok(()))
}

#[doc(hidden)]
pub fn execute_with_hook(
    repo: &LocalRepository,
    action: &BisectAction,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    execute_quiet_with_hook(repo, action, false, hook)
}

/// Like [`execute`], but suppresses progress output when `quiet` is true.
///
/// # Errors
///
/// Returns the same errors as [`execute`].
pub fn execute_quiet(
    repo: &LocalRepository,
    action: &BisectAction,
    quiet: bool,
) -> Result<DelegateOutcome> {
    execute_quiet_with_hook(repo, action, quiet, |_| Ok(()))
}

#[doc(hidden)]
pub fn execute_quiet_with_hook(
    repo: &LocalRepository,
    action: &BisectAction,
    quiet: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    ensure_adopted_and_idle(repo)?;
    validate_action_inputs(repo, action)?;

    match action {
        BisectAction::Run(command) => execute_run_command(repo, command, quiet, hook),
        _ => execute_single_step_journaled(repo, action, quiet, hook),
    }
}

/// Run one read-only `bisect` inspection command (`log`, `terms`, `visualize`/`view`) natively.
///
/// # Errors
///
/// Returns an error if the repository cannot be opened or log rendering fails.
#[allow(clippy::too_many_lines)]
pub fn query(cwd: &Path, query: BisectQuery, args: &[OsString]) -> Result<i32> {
    let repo = LocalRepository::discover_allowing_in_progress(cwd)?;
    let meta = repo.meta_root()?;
    match query {
        BisectQuery::Log => {
            if args
                .iter()
                .any(|a| a.as_bytes() == b"-h" || long_option(a, "--help"))
            {
                let mut out = std::io::stdout().lock();
                writeln!(out, "usage: git2 bisect log")?;
                return Ok(0);
            }
            let Some(bytes) = meta.read_file_raw(b"BISECT_LOG", MAX_CAS_BYTES as u64)? else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "We are not bisecting.")?;
                return Ok(1);
            };
            let mut out = std::io::stdout().lock();
            out.write_all(&bytes)?;
            out.flush()?;
            Ok(0)
        }
        BisectQuery::Terms => {
            let mut show_old = false;
            let mut show_new = false;
            for arg in args {
                if arg.as_bytes() == b"-h" || long_option(arg, "--help") {
                    let mut out = std::io::stdout().lock();
                    writeln!(
                        out,
                        "usage: git2 bisect terms [--term-good | --term-bad | --term-old | --term-new]"
                    )?;
                    return Ok(0);
                }
                if long_option(arg, "--term-good") || long_option(arg, "--term-old") {
                    show_old = true;
                } else if long_option(arg, "--term-bad") || long_option(arg, "--term-new") {
                    show_new = true;
                } else {
                    return Err(Error::UnsupportedRepository(format!(
                        "unsupported `bisect terms` option: {}",
                        arg.to_string_lossy()
                    )));
                }
            }
            let Some(raw) = meta.read_file_raw(b"BISECT_TERMS", MAX_CAS_BYTES as u64)? else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "no terms defined")?;
                return Ok(1);
            };
            let (term_new, term_old) = parse_terms_bytes(&raw)?;
            let mut out = std::io::stdout().lock();
            if show_old && !show_new {
                writeln!(out, "{term_old}")?;
            } else if show_new && !show_old {
                writeln!(out, "{term_new}")?;
            } else {
                writeln!(
                    out,
                    "Your current terms are '{term_old}' for the old state\nand '{term_new}' for the new state."
                )?;
            }
            out.flush()?;
            Ok(0)
        }
        BisectQuery::Visualize | BisectQuery::View => {
            if args
                .iter()
                .any(|a| a.as_bytes() == b"-h" || long_option(a, "--help"))
            {
                let mut out = std::io::stdout().lock();
                writeln!(out, "usage: git2 bisect visualize [<git-log-options>...]")?;
                return Ok(0);
            }
            let Some(raw_terms) = meta.read_file_raw(b"BISECT_TERMS", MAX_CAS_BYTES as u64)? else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "We are not bisecting.")?;
                return Ok(1);
            };
            let (term_new, term_old) = parse_terms_bytes(&raw_terms)?;
            let view = repo.live_ref_view()?;
            let mut revisions = Vec::new();
            let bad_ref = format!("refs/bisect/{term_new}");
            let mut has_bad = false;
            let good_prefix = format!("refs/bisect/{term_old}-");
            for (name, _) in &view.refs {
                let s = String::from_utf8_lossy(name.as_slice());
                if s == bad_ref {
                    has_bad = true;
                } else if s.starts_with(&good_prefix) {
                    revisions.push(format!("^{s}"));
                }
            }
            if !has_bad && revisions.is_empty() {
                let mut err = std::io::stderr().lock();
                writeln!(err, "We are not bisecting.")?;
                return Ok(1);
            }
            if has_bad {
                revisions.insert(0, bad_ref);
            }
            let first_parent_default = meta.entry_kind(b"BISECT_FIRST_PARENT")?.is_some();
            let query = build_visualize_query(args, revisions, first_parent_default)?;
            let mut out = std::io::stdout().lock();
            log::run(&repo, cwd, &query, &mut out)?;
            out.flush()?;
            Ok(0)
        }
    }
}

fn build_visualize_query(
    args: &[OsString],
    revisions: Vec<String>,
    first_parent_default: bool,
) -> Result<LogQuery> {
    let mut query = LogQuery {
        revisions,
        first_parent: first_parent_default,
        decorate: Decorate::Auto,
        stdout_is_tty: std::io::stdout().is_terminal(),
        ..LogQuery::default()
    };
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if long_option(arg, "--oneline") {
            query.format = LogFormat::Oneline;
            query.abbrev_header = true;
        } else if long_option(arg, "--graph") {
            query.graph = true;
        } else if long_option(arg, "--stat") {
            query.stat = true;
        } else if bytes == b"-p" || long_option(arg, "--patch") {
            query.patch = true;
        } else if long_option(arg, "--reverse") {
            query.reverse = true;
        } else if long_option(arg, "--first-parent") {
            query.first_parent = true;
        } else if long_option(arg, "--abbrev-commit") {
            query.abbrev_header = true;
        } else if long_option(arg, "--no-abbrev-commit") {
            query.oneline_full = true;
        } else if long_option(arg, "--decorate") {
            query.decorate = Decorate::Short;
        } else if long_option(arg, "--no-decorate") {
            query.decorate = Decorate::None;
        } else if bytes == b"-n" {
            let val = args.get(i + 1).ok_or_else(|| {
                Error::UnsupportedRepository("option `-n` requires a count".to_owned())
            })?;
            query.max_count = Some(
                val.to_string_lossy()
                    .parse::<usize>()
                    .map_err(|_| Error::UnsupportedRepository("invalid `-n` count".to_owned()))?,
            );
            i += 2;
            continue;
        } else if let Some(rest) = bytes.strip_prefix(b"-n").filter(|r| !r.is_empty()) {
            let s = String::from_utf8_lossy(rest);
            query.max_count = Some(
                s.parse::<usize>()
                    .map_err(|_| Error::UnsupportedRepository("invalid `-n` count".to_owned()))?,
            );
        } else if let Some(rest) = bytes.strip_prefix(b"--max-count=") {
            let s = String::from_utf8_lossy(rest);
            query.max_count = Some(s.parse::<usize>().map_err(|_| {
                Error::UnsupportedRepository("invalid `--max-count` value".to_owned())
            })?);
        } else if bytes.starts_with(b"-") && bytes[1..].iter().all(u8::is_ascii_digit) {
            let s = String::from_utf8_lossy(&bytes[1..]);
            query.max_count = Some(
                s.parse::<usize>()
                    .map_err(|_| Error::UnsupportedRepository("invalid count flag".to_owned()))?,
            );
        } else {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported `bisect visualize` argument: {}",
                arg.to_string_lossy()
            )));
        }
        i += 1;
    }
    Ok(query)
}

fn ensure_adopted_and_idle(repo: &LocalRepository) -> Result<()> {
    if !RecoveryStore::exists(repo.git_dir())? {
        return Err(Error::UnsupportedRepository(
            "repository is not adopted; run `git2 adopt` before using bisect".to_owned(),
        ));
    }
    let store = RecoveryStore::open(repo.git_dir())?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    if transaction::has_git_conflict_state(repo.git_dir(), repo.object_format())? {
        return Err(Error::UnsupportedRepository(
            "a Git merge, rebase, cherry-pick, revert, or sequencer is already in progress; stage resolutions with `git2 add <path>` and continue with the tool that started it, or abort it first".to_owned(),
        ));
    }
    Ok(())
}

fn validate_action_inputs(repo: &LocalRepository, action: &BisectAction) -> Result<()> {
    match action {
        BisectAction::Start(start) => {
            if let Some(term) = &start.term_old {
                validate_term_name("--term-old", term)?;
            }
            if let Some(term) = &start.term_new {
                validate_term_name("--term-new", term)?;
            }
            let old = start.term_old.as_deref().unwrap_or("good");
            let new = start.term_new.as_deref().unwrap_or("bad");
            if old == new {
                return Err(Error::UnsupportedRepository(
                    "bisect old and new terms must differ".to_owned(),
                ));
            }
            if let Some(bad) = &start.bad {
                delegate::validate_token("bisect bad revision", bad)?;
                resolve_commit_or_err(repo, bad)?;
            }
            for good in &start.good {
                delegate::validate_token("bisect good revision", good)?;
                resolve_commit_or_err(repo, good)?;
            }
        }
        BisectAction::Mark { revisions, .. } | BisectAction::Skip(revisions) => {
            for rev in revisions {
                delegate::validate_token("bisect revision", rev)?;
                resolve_commit_or_err(repo, rev)?;
            }
        }
        BisectAction::Reset(commit) => {
            if let Some(commit) = commit {
                delegate::validate_token("bisect reset commit", commit)?;
                resolve_commit_or_err(repo, commit)?;
            }
        }
        BisectAction::Replay(file) => {
            validate_file_argument("bisect replay logfile", file)?;
            let path = resolve_user_path(repo.workdir(), file);
            if !path.is_file() {
                return Err(Error::UnsupportedRepository(format!(
                    "cannot read bisect replay file {}",
                    path.display()
                )));
            }
        }
        BisectAction::Run(command) => {
            let Some(first) = command.first() else {
                return Err(Error::UnsupportedRepository(
                    "`git2 bisect run` requires a command".to_owned(),
                ));
            };
            validate_file_argument("bisect run command", first)?;
            for argument in command {
                if argument.as_bytes().contains(&0) {
                    return Err(Error::UnsupportedRepository(
                        "bisect run arguments cannot contain NUL bytes".to_owned(),
                    ));
                }
            }
        }
    }
    Ok(())
}

fn validate_term_name(label: &str, term: &str) -> Result<()> {
    delegate::validate_token(label, term)?;
    if term.contains('/') || term.contains("..") || term.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "'{term}' is not a valid bisect term"
        )));
    }
    if matches!(
        term,
        "start"
            | "reset"
            | "skip"
            | "next"
            | "log"
            | "replay"
            | "run"
            | "terms"
            | "visualize"
            | "view"
            | "help"
    ) {
        return Err(Error::UnsupportedRepository(format!(
            "'{term}' cannot be used as a bisect term"
        )));
    }
    Ok(())
}

fn resolve_commit_or_err(repo: &LocalRepository, rev: &str) -> Result<GitOid> {
    refs::resolve_revision_oid(repo, rev, true).map_err(|error| {
        Error::UnsupportedRepository(format!("'{rev}' does not name a commit: {error}"))
    })
}

fn validate_file_argument(label: &str, value: &OsStr) -> Result<()> {
    if value.is_empty() {
        return Err(Error::UnsupportedRepository(format!(
            "{label} cannot be empty"
        )));
    }
    if value.as_bytes().contains(&0) {
        return Err(Error::UnsupportedRepository(format!(
            "{label} cannot contain NUL bytes"
        )));
    }
    Ok(())
}

fn resolve_user_path(workdir: &Path, raw: &OsStr) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        workdir.join(p)
    }
}

fn recorded_command_for(action: &BisectAction) -> BString {
    let mut args = vec![OsString::from("bisect")];
    match action {
        BisectAction::Start(start) => {
            args.push(OsString::from("start"));
            if let Some(term) = &start.term_old {
                args.push(OsString::from("--term-old"));
                args.push(OsString::from(term));
            }
            if let Some(term) = &start.term_new {
                args.push(OsString::from("--term-new"));
                args.push(OsString::from(term));
            }
            if start.first_parent {
                args.push(OsString::from("--first-parent"));
            }
            if start.no_checkout {
                args.push(OsString::from("--no-checkout"));
            }
            if let Some(bad) = &start.bad {
                args.push(OsString::from(bad));
            }
            for good in &start.good {
                args.push(OsString::from(good));
            }
        }
        BisectAction::Mark { term, revisions } => {
            args.push(OsString::from(term.as_str()));
            for rev in revisions {
                args.push(OsString::from(rev));
            }
        }
        BisectAction::Skip(revisions) => {
            args.push(OsString::from("skip"));
            for rev in revisions {
                args.push(OsString::from(rev));
            }
        }
        BisectAction::Reset(commit) => {
            args.push(OsString::from("reset"));
            if let Some(commit) = commit {
                args.push(OsString::from(commit));
            }
        }
        BisectAction::Replay(file) => {
            args.push(OsString::from("replay"));
            args.push(file.clone());
        }
        BisectAction::Run(command) => {
            args.push(OsString::from("run"));
            args.extend(command.iter().cloned());
        }
    }
    format_delegated_argv("bisect", &args)
}

const PSEUDO_BISECT_NAMES: [&[u8]; 9] = [
    b"BISECT_START",
    b"BISECT_LOG",
    b"BISECT_NAMES",
    b"BISECT_TERMS",
    b"BISECT_EXPECTED_REV",
    b"BISECT_ANCESTORS_OK",
    b"BISECT_FIRST_PARENT",
    b"BISECT_RUN",
    b"BISECT_RESET_WHEN_FOUND",
];

#[derive(Clone)]
struct BisectSession {
    start_ref: Option<BString>,
    term_new: String,
    term_old: String,
    first_parent: bool,
    no_checkout: bool,
    names: BString,
    log: BString,
    ancestors_ok: bool,
    bad_oid: Option<GitOid>,
    good_oids: Vec<GitOid>,
    skip_oids: BTreeSet<GitOid>,
    expected_rev: Option<GitOid>,
    bisect_head: Option<GitOid>,
    bisect_run: Option<BString>,
    reset_when_found: Option<BString>,
}

impl BisectSession {
    fn from_repo(repo: &LocalRepository, live_view: &crate::recovery::View) -> Result<Self> {
        let meta = repo.meta_root()?;
        let start_ref = meta
            .read_file_raw(b"BISECT_START", MAX_CAS_BYTES as u64)?
            .map(BString::from);
        let (term_new, term_old) =
            match meta.read_file_raw(b"BISECT_TERMS", MAX_CAS_BYTES as u64)? {
                Some(bytes) => parse_terms_bytes(&bytes)?,
                None => ("bad".to_owned(), "good".to_owned()),
            };
        let first_parent = meta.entry_kind(b"BISECT_FIRST_PARENT")?.is_some();
        let names = meta
            .read_file_raw(b"BISECT_NAMES", MAX_CAS_BYTES as u64)?
            .map_or_else(|| BString::from("\n"), BString::from);
        let log = meta
            .read_file_raw(b"BISECT_LOG", MAX_CAS_BYTES as u64)?
            .map_or_else(BString::default, BString::from);
        let ancestors_ok = meta.entry_kind(b"BISECT_ANCESTORS_OK")?.is_some();
        let expected_rev = meta
            .read_file_raw(b"BISECT_EXPECTED_REV", MAX_CAS_BYTES as u64)?
            .and_then(|b| GitOid::from_hex(trim_newline(&b)).ok());
        let bisect_run = meta
            .read_file_raw(b"BISECT_RUN", MAX_CAS_BYTES as u64)?
            .map(BString::from);
        let reset_when_found = meta
            .read_file_raw(b"BISECT_RESET_WHEN_FOUND", MAX_CAS_BYTES as u64)?
            .map(BString::from);

        let bisect_head = match repo.ref_storage() {
            RefStorage::Files => meta
                .read_file_raw(b"BISECT_HEAD", MAX_CAS_BYTES as u64)?
                .and_then(|b| GitOid::from_hex(trim_newline(&b)).ok()),
            RefStorage::Reftable => live_view
                .refs
                .iter()
                .find(|(name, _)| name.as_slice() == b"BISECT_HEAD")
                .and_then(|(_, val)| GitOid::from_hex(trim_newline(val.as_slice())).ok()),
        };
        let no_checkout = bisect_head.is_some()
            || String::from_utf8_lossy(log.as_slice()).contains("'--no-checkout'");

        let bad_ref = format!("refs/bisect/{term_new}");
        let good_prefix = format!("refs/bisect/{term_old}-");
        let skip_prefix = "refs/bisect/skip-";
        let mut bad_oid = None;
        let mut good_oids = Vec::new();
        let mut skip_oids = BTreeSet::new();
        for (name, val) in &live_view.refs {
            let s = String::from_utf8_lossy(name.as_slice());
            if s == bad_ref {
                bad_oid = GitOid::from_hex(trim_newline(val.as_slice())).ok();
            } else if s.starts_with(&good_prefix) {
                if let Ok(oid) = GitOid::from_hex(trim_newline(val.as_slice())) {
                    good_oids.push(oid);
                }
            } else if s.starts_with(skip_prefix)
                && let Ok(oid) = GitOid::from_hex(trim_newline(val.as_slice()))
            {
                skip_oids.insert(oid);
            }
        }

        Ok(Self {
            start_ref,
            term_new,
            term_old,
            first_parent,
            no_checkout,
            names,
            log,
            ancestors_ok,
            bad_oid,
            good_oids,
            skip_oids,
            expected_rev,
            bisect_head,
            bisect_run,
            reset_when_found,
        })
    }

    fn is_active(&self) -> bool {
        self.start_ref.is_some()
    }

    fn clear_session(&mut self) {
        self.start_ref = None;
        self.first_parent = false;
        self.no_checkout = false;
        self.names = BString::default();
        self.log = BString::default();
        self.ancestors_ok = false;
        self.bad_oid = None;
        self.good_oids.clear();
        self.skip_oids.clear();
        self.expected_rev = None;
        self.bisect_head = None;
        self.bisect_run = None;
        self.reset_when_found = None;
    }

    fn to_pseudo_map(&self) -> BTreeMap<BString, BString> {
        let mut map = BTreeMap::new();
        if let Some(start) = &self.start_ref {
            map.insert(BString::from("BISECT_START"), start.clone());
            map.insert(
                BString::from("BISECT_TERMS"),
                BString::from(format!("{}\n{}\n", self.term_new, self.term_old)),
            );
            map.insert(BString::from("BISECT_NAMES"), self.names.clone());
            map.insert(BString::from("BISECT_LOG"), self.log.clone());
        }
        if self.ancestors_ok {
            map.insert(BString::from("BISECT_ANCESTORS_OK"), BString::default());
        }
        if self.first_parent {
            map.insert(BString::from("BISECT_FIRST_PARENT"), BString::from("\n"));
        }
        if let Some(expected) = self.expected_rev {
            map.insert(
                BString::from("BISECT_EXPECTED_REV"),
                BString::from(format!("{expected}\n")),
            );
        }
        if let Some(run_text) = &self.bisect_run {
            map.insert(BString::from("BISECT_RUN"), run_text.clone());
        }
        if let Some(reset_when) = &self.reset_when_found {
            map.insert(BString::from("BISECT_RESET_WHEN_FOUND"), reset_when.clone());
        }
        map
    }

    fn bisect_refs_map(&self) -> BTreeMap<BString, BString> {
        let mut map = BTreeMap::new();
        if self.start_ref.is_some() {
            if let Some(bad) = self.bad_oid {
                map.insert(
                    BString::from(format!("refs/bisect/{}", self.term_new)),
                    BString::from(format!("{bad}\n")),
                );
            }
            for good in &self.good_oids {
                map.insert(
                    BString::from(format!("refs/bisect/{}-{good}", self.term_old)),
                    BString::from(format!("{good}\n")),
                );
            }
            for skip in &self.skip_oids {
                map.insert(
                    BString::from(format!("refs/bisect/skip-{skip}")),
                    BString::from(format!("{skip}\n")),
                );
            }
        }
        map
    }
}

enum StepOutput {
    Waiting(String),
    Continue {
        next_oid: GitOid,
        stdout_text: String,
    },
    FoundFirstBad {
        first_bad: GitOid,
        stdout_text: String,
    },
    AllSkipped {
        stdout_text: String,
    },
    Reset {
        target_head: BString,
        target_commit: GitOid,
        checkout_needed: bool,
        stderr_text: String,
    },
}

fn parse_terms_bytes(bytes: &[u8]) -> Result<(String, String)> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    let term_new = lines
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::CorruptRecovery("invalid BISECT_TERMS".to_owned()))?
        .to_owned();
    let term_old = lines
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::CorruptRecovery("invalid BISECT_TERMS".to_owned()))?
        .to_owned();
    Ok((term_new, term_old))
}

#[allow(clippy::too_many_lines)]
fn apply_action_in_memory(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    live_view: &crate::recovery::View,
    session: &mut BisectSession,
    action: &BisectAction,
) -> Result<StepOutput> {
    match action {
        BisectAction::Start(start) => {
            session.clear_session();
            let start_label = if let Some(branch) = refs::view_head_target_ref(live_view)? {
                let short = branch
                    .as_slice()
                    .strip_prefix(b"refs/heads/")
                    .unwrap_or(branch.as_slice());
                BString::from([short, b"\n"].concat())
            } else {
                let head_oid = reflog::head_oid(live_view)?;
                BString::from(format!("{head_oid}\n"))
            };
            session.start_ref = Some(start_label);
            session.term_old = start.term_old.clone().unwrap_or_else(|| "good".to_owned());
            session.term_new = start.term_new.clone().unwrap_or_else(|| "bad".to_owned());
            session.first_parent = start.first_parent;
            session.no_checkout = start.no_checkout;
            session.names = BString::from("\n");

            let mut log_buf = String::new();
            if let Some(bad_rev) = &start.bad {
                use std::fmt::Write as _;
                let oid = resolve_commit_or_err(repo, bad_rev)?;
                let subj = commit_subject(reader, oid)?;
                session.bad_oid = Some(oid);
                let _ = writeln!(log_buf, "# {}: [{oid}] {subj}", session.term_new);
            }
            for good_rev in &start.good {
                use std::fmt::Write as _;
                let oid = resolve_commit_or_err(repo, good_rev)?;
                let subj = commit_subject(reader, oid)?;
                if !session.good_oids.contains(&oid) {
                    session.good_oids.push(oid);
                }
                let _ = writeln!(log_buf, "# {}: [{oid}] {subj}", session.term_old);
            }

            log_buf.push_str("git bisect start");
            if let Some(t) = &start.term_old {
                use std::fmt::Write as _;
                let _ = write!(log_buf, " '--term-old' {}", sq_quote(t));
            }
            if let Some(t) = &start.term_new {
                use std::fmt::Write as _;
                let _ = write!(log_buf, " '--term-new' {}", sq_quote(t));
            }
            if start.first_parent {
                log_buf.push_str(" '--first-parent'");
            }
            if start.no_checkout {
                log_buf.push_str(" '--no-checkout'");
            }
            if let Some(bad_rev) = &start.bad {
                use std::fmt::Write as _;
                let _ = write!(log_buf, " {}", sq_quote(bad_rev));
            }
            for good_rev in &start.good {
                use std::fmt::Write as _;
                let _ = write!(log_buf, " {}", sq_quote(good_rev));
            }
            log_buf.push('\n');

            if session.bad_oid.is_none() || session.good_oids.is_empty() {
                use std::fmt::Write as _;
                let msg = waiting_status_message(session);
                let _ = write!(log_buf, "# {msg}");
                session.log = BString::from(log_buf);
                return Ok(StepOutput::Waiting(msg));
            }

            session.log = BString::from(log_buf);
            session.ancestors_ok = true;
            advance_bisection(repo, reader, session)
        }
        BisectAction::Mark { term, revisions } => {
            if !session.is_active() {
                return Err(Error::UnsupportedRepository(
                    "you need to start by \"git2 bisect start\"".to_owned(),
                ));
            }
            let effective_term = match term {
                BisectTerm::Good | BisectTerm::Old => session.term_old.clone(),
                BisectTerm::Bad | BisectTerm::New => session.term_new.clone(),
            };
            let is_bad = matches!(term, BisectTerm::Bad | BisectTerm::New);
            if is_bad && revisions.len() > 1 {
                return Err(Error::UnsupportedRepository(format!(
                    "`git2 bisect {effective_term}` takes at most one revision"
                )));
            }
            let targets: Vec<GitOid> = if revisions.is_empty() {
                vec![current_bisect_target_oid(live_view, session)?]
            } else {
                revisions
                    .iter()
                    .map(|rev| resolve_commit_or_err(repo, rev))
                    .collect::<Result<Vec<_>>>()?
            };

            let mut log_str = String::from_utf8_lossy(session.log.as_slice()).into_owned();
            for oid in targets {
                use std::fmt::Write as _;
                let subj = commit_subject(reader, oid)?;
                let _ = writeln!(log_str, "# {effective_term}: [{oid}] {subj}");
                let _ = writeln!(log_str, "git bisect {effective_term} {oid}");
                if is_bad {
                    session.bad_oid = Some(oid);
                } else if !session.good_oids.contains(&oid) {
                    session.good_oids.push(oid);
                }
            }

            if session.bad_oid.is_none() || session.good_oids.is_empty() {
                use std::fmt::Write as _;
                let msg = waiting_status_message(session);
                let _ = write!(log_str, "# {msg}");
                session.log = BString::from(log_str);
                return Ok(StepOutput::Waiting(msg));
            }

            session.log = BString::from(log_str);
            session.ancestors_ok = true;
            advance_bisection(repo, reader, session)
        }
        BisectAction::Skip(revisions) => {
            if !session.is_active() {
                return Err(Error::UnsupportedRepository(
                    "you need to start by \"git2 bisect start\"".to_owned(),
                ));
            }
            let targets: Vec<GitOid> = if revisions.is_empty() {
                vec![current_bisect_target_oid(live_view, session)?]
            } else {
                revisions
                    .iter()
                    .map(|rev| resolve_commit_or_err(repo, rev))
                    .collect::<Result<Vec<_>>>()?
            };
            let mut log_str = String::from_utf8_lossy(session.log.as_slice()).into_owned();
            for oid in targets {
                use std::fmt::Write as _;
                let subj = commit_subject(reader, oid)?;
                let _ = writeln!(log_str, "# skip: [{oid}] {subj}");
                let _ = writeln!(log_str, "git bisect skip {oid}");
                session.skip_oids.insert(oid);
            }
            session.log = BString::from(log_str);
            if session.bad_oid.is_none() || session.good_oids.is_empty() {
                let msg = waiting_status_message(session);
                return Ok(StepOutput::Waiting(msg));
            }
            advance_bisection(repo, reader, session)
        }
        BisectAction::Reset(commit) => {
            if !session.is_active() {
                return Err(Error::UnsupportedRepository(
                    "We are not bisecting.".to_owned(),
                ));
            }
            let was_detached = refs::view_head_target_ref(live_view)?.is_none();
            let current_oid = reflog::head_oid(live_view)?;
            let current_subj = commit_subject(reader, current_oid)?;
            let prev_line = if was_detached {
                format!(
                    "Previous HEAD position was {} {current_subj}\n",
                    &current_oid.to_hex()[..7]
                )
            } else {
                String::new()
            };

            let start_trimmed = trim_newline(
                session
                    .start_ref
                    .as_ref()
                    .map_or(b"".as_slice(), |b| b.as_slice()),
            );
            let (target_head, target_commit, msg_line, checkout_needed) = if let Some(rev) = commit
            {
                let oid = resolve_commit_or_err(repo, rev)?;
                let subj = commit_subject(reader, oid)?;
                let branch_ref = format!("refs/heads/{rev}");
                let lookup = refs::lookup_ref_in_view(live_view, branch_ref.as_bytes())?;
                if let Some(branch_oid) = lookup.resolved_oid {
                    let committed = refs::peel_to_commit(reader, branch_oid)?;
                    (
                        BString::from(format!("ref: {branch_ref}\n")),
                        committed,
                        format!("{prev_line}Switched to branch '{rev}'\n"),
                        true,
                    )
                } else {
                    (
                        BString::from(format!("{oid}\n")),
                        oid,
                        format!("{prev_line}HEAD is now at {} {subj}\n", &oid.to_hex()[..7]),
                        true,
                    )
                }
            } else if session.no_checkout && !was_detached {
                let target_oid = current_oid;
                (live_view.head.clone(), target_oid, String::new(), false)
            } else {
                let start_str = String::from_utf8_lossy(start_trimmed).into_owned();
                let branch_ref = format!("refs/heads/{start_str}");
                let lookup = refs::lookup_ref_in_view(live_view, branch_ref.as_bytes())?;
                if let Some(branch_oid) = lookup.resolved_oid {
                    let committed = refs::peel_to_commit(reader, branch_oid)?;
                    (
                        BString::from(format!("ref: {branch_ref}\n")),
                        committed,
                        format!("{prev_line}Switched to branch '{start_str}'\n"),
                        true,
                    )
                } else {
                    let oid = GitOid::from_hex(start_trimmed)?;
                    let subj = commit_subject(reader, oid)?;
                    (
                        BString::from(format!("{oid}\n")),
                        oid,
                        format!("{prev_line}HEAD is now at {} {subj}\n", &oid.to_hex()[..7]),
                        true,
                    )
                }
            };
            session.clear_session();
            Ok(StepOutput::Reset {
                target_head,
                target_commit,
                checkout_needed,
                stderr_text: msg_line,
            })
        }
        BisectAction::Replay(file) => {
            let path = resolve_user_path(repo.workdir(), file);
            let bytes = fs::read(&path)?;
            let text = String::from_utf8_lossy(&bytes);
            let mut last_out = StepOutput::Waiting(String::new());
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let parsed = parse_replay_line(trimmed)?;
                last_out = apply_action_in_memory(repo, reader, live_view, session, &parsed)?;
            }
            Ok(last_out)
        }
        BisectAction::Run(_) => unreachable!("run uses its own loop"),
    }
}

fn current_bisect_target_oid(
    live_view: &crate::recovery::View,
    session: &BisectSession,
) -> Result<GitOid> {
    if let Some(oid) = session.bisect_head {
        return Ok(oid);
    }
    reflog::head_oid(live_view)
}

fn waiting_status_message(session: &BisectSession) -> String {
    match (session.bad_oid.is_some(), !session.good_oids.is_empty()) {
        (false, false) => format!(
            "status: waiting for both '{}' and '{}' commits\n",
            session.term_old, session.term_new
        ),
        (true, false) => format!(
            "status: waiting for '{}' commit(s), '{}' commit known\n",
            session.term_old, session.term_new
        ),
        (false, true) => format!(
            "status: waiting for '{}' commit, '{}' commit(s) known\n",
            session.term_new, session.term_old
        ),
        (true, true) => String::new(),
    }
}

fn parse_replay_line(line: &str) -> Result<BisectAction> {
    let tokens = shell_split(line)?;
    let rest = tokens
        .strip_prefix(&["git".to_owned(), "bisect".to_owned()])
        .or_else(|| tokens.strip_prefix(&["git2".to_owned(), "bisect".to_owned()]))
        .ok_or_else(|| {
            Error::UnsupportedRepository(format!("unrecognized bisect replay line: {line}"))
        })?;
    let Some((sub, args)) = rest.split_first() else {
        return Err(Error::UnsupportedRepository(format!(
            "empty bisect replay command: {line}"
        )));
    };
    match sub.as_str() {
        "start" => {
            let mut start = BisectStart::default();
            let mut i = 0;
            let mut pos = Vec::new();
            while i < args.len() {
                match args[i].as_str() {
                    "--term-old" | "--term-good" => {
                        start.term_old = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--term-new" | "--term-bad" => {
                        start.term_new = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--first-parent" => {
                        start.first_parent = true;
                        i += 1;
                    }
                    "--no-checkout" => {
                        start.no_checkout = true;
                        i += 1;
                    }
                    "--" => {
                        pos.extend(args[i + 1..].iter().cloned());
                        break;
                    }
                    other => {
                        pos.push(other.to_owned());
                        i += 1;
                    }
                }
            }
            if let Some(bad) = pos.first() {
                start.bad = Some(bad.clone());
            }
            if pos.len() > 1 {
                start.good = pos[1..].to_vec();
            }
            Ok(BisectAction::Start(start))
        }
        "good" => Ok(BisectAction::Mark {
            term: BisectTerm::Good,
            revisions: args.to_vec(),
        }),
        "bad" => Ok(BisectAction::Mark {
            term: BisectTerm::Bad,
            revisions: args.to_vec(),
        }),
        "old" => Ok(BisectAction::Mark {
            term: BisectTerm::Old,
            revisions: args.to_vec(),
        }),
        "new" => Ok(BisectAction::Mark {
            term: BisectTerm::New,
            revisions: args.to_vec(),
        }),
        "skip" => Ok(BisectAction::Skip(args.to_vec())),
        "reset" => Ok(BisectAction::Reset(args.first().cloned())),
        other => Err(Error::UnsupportedRepository(format!(
            "unsupported command in bisect replay: {other}"
        ))),
    }
}

#[allow(clippy::unnecessary_wraps)]
fn shell_split(line: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            if in_token {
                out.push(std::mem::take(&mut cur));
                in_token = false;
            }
            continue;
        }
        in_token = true;
        match c {
            '\'' => {
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '"' => {
                while let Some(q) = chars.next() {
                    if q == '"' {
                        break;
                    }
                    if q == '\\'
                        && let Some(next) = chars.next()
                    {
                        cur.push(next);
                        continue;
                    }
                    cur.push(q);
                }
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            other => cur.push(other),
        }
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

fn sq_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

#[allow(clippy::too_many_lines)]
fn advance_bisection(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    session: &mut BisectSession,
) -> Result<StepOutput> {
    let bad_oid = session
        .bad_oid
        .ok_or_else(|| Error::UnsupportedRepository("missing bad commit".to_owned()))?;

    // Compute all commits reachable from good_oids (UNINTERESTING).
    let mut uninteresting = HashSet::new();
    let mut queue = VecDeque::new();
    for &g in &session.good_oids {
        if uninteresting.insert(g) {
            queue.push_back(g);
        }
    }
    while let Some(oid) = queue.pop_front() {
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        for parent in commit.parents {
            if uninteresting.insert(parent) {
                queue.push_back(parent);
            }
        }
    }

    if uninteresting.contains(&bad_oid) {
        return Err(Error::UnsupportedRepository(format!(
            "the {} commit {bad_oid} is an ancestor of a {} commit",
            session.term_new, session.term_old
        )));
    }

    // Collect candidate DAG C reachable from bad_oid not in uninteresting.
    let mut nodes: Vec<GitOid> = Vec::new();
    let mut node_index: HashMap<GitOid, usize> = HashMap::new();
    let mut parents_map: Vec<Vec<usize>> = Vec::new();
    let mut dfs_stack = vec![(bad_oid, false)];
    let mut seen = HashSet::new();
    let mut postorder = Vec::new();

    while let Some((oid, expanded)) = dfs_stack.pop() {
        if expanded {
            postorder.push(oid);
            continue;
        }
        if !seen.insert(oid) {
            continue;
        }
        dfs_stack.push((oid, true));
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        let iter_parents: Vec<GitOid> = if session.first_parent {
            commit.parents.into_iter().take(1).collect()
        } else {
            commit.parents
        };
        for p in iter_parents.into_iter().rev() {
            if !uninteresting.contains(&p) && !seen.contains(&p) {
                dfs_stack.push((p, false));
            }
        }
    }

    // Postorder has parents before children! Assign indices 0..N.
    for oid in postorder {
        let idx = nodes.len();
        nodes.push(oid);
        node_index.insert(oid, idx);
        parents_map.push(Vec::new());
    }
    for (idx, &oid) in nodes.iter().enumerate() {
        let raw = reader.read_expected(oid, ObjectKind::Commit)?;
        let commit = Commit::parse(&raw)?;
        let iter_parents = if session.first_parent {
            commit.parents.into_iter().take(1).collect::<Vec<_>>()
        } else {
            commit.parents
        };
        for p in iter_parents {
            if let Some(&p_idx) = node_index.get(&p) {
                parents_map[idx].push(p_idx);
            }
        }
    }

    let n = nodes.len();
    if n == 1 {
        let subj = commit_subject(reader, bad_oid)?;
        let marker = format!(
            "# first '{}' commit: [{bad_oid}] {subj}\n",
            session.term_new
        );
        let mut log_str = String::from_utf8_lossy(session.log.as_slice()).into_owned();
        if !log_str.contains(&marker) {
            log_str.push_str(&marker);
        }
        session.log = BString::from(log_str);
        let stdout_text = format_first_bad_commit(repo, reader, bad_oid, &session.term_new)?;
        return Ok(StepOutput::FoundFirstBad {
            first_bad: bad_oid,
            stdout_text,
        });
    }

    let words = n.div_ceil(64);
    let mut reach = vec![vec![0_u64; words]; n];
    let mut unskipped_mask = vec![0_u64; words];
    let mut unskipped_total = 0_usize;
    for (idx, oid) in nodes.iter().enumerate() {
        if !session.skip_oids.contains(oid) {
            unskipped_mask[idx / 64] |= 1_u64 << (idx % 64);
            unskipped_total += 1;
        }
        reach[idx][idx / 64] |= 1_u64 << (idx % 64);
        for &p_idx in &parents_map[idx] {
            let (dst_row, src_row) = match idx.cmp(&p_idx) {
                std::cmp::Ordering::Less => {
                    let (left, right) = reach.split_at_mut(p_idx);
                    (&mut left[idx], &right[0])
                }
                std::cmp::Ordering::Greater => {
                    let (left, right) = reach.split_at_mut(idx);
                    (&mut right[0], &left[p_idx])
                }
                std::cmp::Ordering::Equal => continue,
            };
            for (d, &s) in dst_row.iter_mut().zip(src_row.iter()) {
                *d |= s;
            }
        }
    }

    let mut best_idx: Option<usize> = None;
    let mut best_dist = 0_usize;
    let mut best_w = 0_usize;
    let mut best_oid: Option<GitOid> = None;
    let has_skips = !session.skip_oids.is_empty();
    for (idx, &oid) in nodes.iter().enumerate() {
        if oid == bad_oid || session.skip_oids.contains(&oid) {
            continue;
        }
        let mut w_eff = 0_usize;
        for word_idx in 0..words {
            w_eff += (reach[idx][word_idx] & unskipped_mask[word_idx]).count_ones() as usize;
        }
        let dist = w_eff.min(unskipped_total.saturating_sub(w_eff));
        let better = match (best_idx, best_oid) {
            (None, _) | (_, None) => true,
            (Some(_), Some(cur_oid)) => {
                if dist != best_dist {
                    dist > best_dist
                } else if has_skips {
                    oid.as_slice() < cur_oid.as_slice()
                } else if unskipped_total == 3 {
                    w_eff > best_w
                } else {
                    w_eff < best_w
                }
            }
        };
        if better {
            best_idx = Some(idx);
            best_dist = dist;
            best_w = w_eff;
            best_oid = Some(oid);
        }
    }

    let Some(chosen_idx) = best_idx else {
        let mut msg = format!(
            "There are only 'skip'ped commits left to test.\nThe first '{}' commit could be any of:\n",
            session.term_new
        );
        for &oid in nodes.iter().rev() {
            use std::fmt::Write as _;
            let _ = writeln!(msg, "{oid}");
        }
        msg.push_str("We cannot bisect more!\n");
        return Ok(StepOutput::AllSkipped { stdout_text: msg });
    };

    let chosen_oid = nodes[chosen_idx];
    session.expected_rev = Some(chosen_oid);
    if session.no_checkout {
        session.bisect_head = Some(chosen_oid);
    } else {
        session.bisect_head = None;
    }

    let revs_left = if has_skips {
        unskipped_total.saturating_sub(1) / 2
    } else {
        unskipped_total.saturating_sub(best_w + 1)
    };
    let steps = if unskipped_total < 3 {
        0
    } else {
        (((unskipped_total * 3) / 2).ilog2() as usize).saturating_sub(1)
    };
    let rev_plural = if revs_left == 1 { "" } else { "s" };
    let step_plural = if steps == 1 { "" } else { "s" };
    let subj = commit_subject(reader, chosen_oid)?;
    let stdout_text = format!(
        "Bisecting: {revs_left} revision{rev_plural} left to test after this (roughly {steps} step{step_plural})\n[{chosen_oid}] {subj}\n"
    );
    Ok(StepOutput::Continue {
        next_oid: chosen_oid,
        stdout_text,
    })
}

fn format_first_bad_commit(
    repo: &LocalRepository,
    reader: &mut BoundedReader,
    oid: GitOid,
    term_new: &str,
) -> Result<String> {
    let raw = reader.read_expected(oid, ObjectKind::Commit)?;
    let commit = Commit::parse(&raw)?;
    let date = log::format_git_date(
        commit.author.timestamp,
        commit.author.timezone_offset_minutes,
    );
    let mut out = Vec::new();
    writeln!(out, "{oid} is the first '{term_new}' commit")?;
    writeln!(out, "commit {oid}")?;
    writeln!(
        out,
        "Author: {} <{}>",
        String::from_utf8_lossy(commit.author.name.as_slice()),
        String::from_utf8_lossy(commit.author.email.as_slice()),
    )?;
    writeln!(out, "Date:   {date}")?;
    writeln!(out)?;
    log::append_pretty_message(&mut out, commit.message.as_slice());
    writeln!(out)?;

    let parent_tree = if let Some(&parent) = commit.parents.first() {
        let p_raw = reader.read_expected(parent, ObjectKind::Commit)?;
        Some(Commit::parse(&p_raw)?.tree)
    } else {
        None
    };
    if let Some(old_tree) = parent_tree {
        let opts = DiffOptions {
            stat: true,
            patch: false,
            ..DiffOptions::default()
        };
        let stat =
            diff::diff_trees_with_specs(repo, old_tree, commit.tree, &opts, &Pathspec::default())?;
        out.extend_from_slice(&stat);
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

fn commit_subject(reader: &mut BoundedReader, oid: GitOid) -> Result<String> {
    let raw = reader.read_expected(oid, ObjectKind::Commit)?;
    let commit = Commit::parse(&raw)?;
    let first = commit
        .message
        .split(|b| *b == b'\n')
        .next()
        .unwrap_or_default();
    Ok(String::from_utf8_lossy(first).into_owned())
}

#[allow(clippy::too_many_lines)]
fn execute_single_step_journaled(
    repo: &LocalRepository,
    action: &BisectAction,
    quiet: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?.with_format(repo.object_format());
    let lock = store.try_lock()?;
    if store.has_pending()? {
        return Err(Error::UnsupportedRepository(
            "a pending transaction exists; reconcile or inspect it with `recover` first".to_owned(),
        ));
    }
    repo.import_external_changes_locked(&store, &lock)?;
    let expected_head = store.head()?;
    let policy = store.policy()?;
    let (live_view_id, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let before_pseudo = transaction::capture_pseudo_state(&repo.meta_root()?, repo.ref_storage())?;

    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut session = BisectSession::from_repo(repo, &live_view)?;
    let step_output = apply_action_in_memory(repo, &mut reader, &live_view, &mut session, action)?;

    let (target_head, checkout_target, stdout_text, stderr_text) = match &step_output {
        StepOutput::Waiting(msg) => (live_view.head.clone(), None, msg.clone(), String::new()),
        StepOutput::Continue {
            next_oid,
            stdout_text,
        } => {
            if session.no_checkout {
                (
                    live_view.head.clone(),
                    None,
                    stdout_text.clone(),
                    String::new(),
                )
            } else {
                (
                    BString::from(format!("{next_oid}\n")),
                    Some(*next_oid),
                    stdout_text.clone(),
                    String::new(),
                )
            }
        }
        StepOutput::FoundFirstBad {
            first_bad,
            stdout_text,
        } => {
            let _ = first_bad;
            (
                live_view.head.clone(),
                None,
                stdout_text.clone(),
                String::new(),
            )
        }
        StepOutput::AllSkipped { stdout_text } => (
            live_view.head.clone(),
            None,
            stdout_text.clone(),
            String::new(),
        ),
        StepOutput::Reset {
            target_head,
            target_commit,
            checkout_needed,
            stderr_text,
        } => (
            target_head.clone(),
            checkout_needed.then_some(*target_commit),
            String::new(),
            stderr_text.clone(),
        ),
    };

    let known_cas = known_cas_for_view(&live_view);
    let mut actions = Vec::new();

    let (target_files, target_index_bytes, mut cas_writes, trees_equal) =
        if let Some(commit_oid) = checkout_target {
            let prepared = switch::plan_checkout_only(
                repo,
                &mut reader,
                &live_view,
                live_index.as_ref(),
                commit_oid,
                policy,
            )?;
            actions.extend(prepared.actions);
            (
                prepared.target_files,
                prepared.target_index_bytes,
                prepared.cas_writes,
                prepared.trees_equal,
            )
        } else {
            (live_view.files.clone(), None, Vec::new(), true)
        };

    // Build ref updates for refs/bisect/* and BISECT_HEAD.
    let (packed, mut loose) = split_refs(&live_view.refs);
    let desired_bisect_refs = session.bisect_refs_map();
    let existing_bisect_names: Vec<BString> = loose
        .keys()
        .filter(|name| name.starts_with(b"refs/bisect/"))
        .cloned()
        .collect();
    for name in existing_bisect_names {
        if !desired_bisect_refs.contains_key(&name) {
            let before_val = loose.remove(&name).expect("key exists");
            actions.push(Action::RemoveRef {
                name,
                expected_before: before_val,
            });
        }
    }
    for (name, target_val) in desired_bisect_refs {
        let before_val = loose.get(&name).cloned();
        if before_val.as_ref() != Some(&target_val) {
            actions.push(Action::WriteRef {
                name: name.clone(),
                expected_before: before_val,
                target: target_val.clone(),
            });
            loose.insert(name, target_val);
        }
    }

    // BISECT_HEAD: pseudo-ref via WriteRef/RemoveRef (in view.refs on Reftable only).
    let target_bisect_head = session
        .bisect_head
        .map(|oid| BString::from(format!("{oid}\n")));
    let before_bisect_head = match repo.ref_storage() {
        RefStorage::Files => repo
            .meta_root()?
            .read_file_raw(b"BISECT_HEAD", MAX_CAS_BYTES as u64)?
            .map(BString::from),
        RefStorage::Reftable => loose.get(b"BISECT_HEAD".as_slice()).cloned(),
    };
    if before_bisect_head != target_bisect_head {
        match (before_bisect_head, target_bisect_head) {
            (before, Some(target)) => {
                actions.push(Action::WriteRef {
                    name: BString::from(b"BISECT_HEAD".as_slice()),
                    expected_before: before,
                    target: target.clone(),
                });
                if repo.ref_storage() == RefStorage::Reftable {
                    loose.insert(BString::from(b"BISECT_HEAD".as_slice()), target);
                }
            }
            (Some(before), None) => {
                actions.push(Action::RemoveRef {
                    name: BString::from(b"BISECT_HEAD".as_slice()),
                    expected_before: before,
                });
                if repo.ref_storage() == RefStorage::Reftable {
                    loose.remove(b"BISECT_HEAD".as_slice());
                }
            }
            (None, None) => {}
        }
    }

    // HEAD + HEAD reflog when checkout occurs.
    if let Some(commit_oid) = checkout_target {
        let committer = reflog::committer(repo)?;
        let old_oid = reflog::head_oid(&live_view)?;
        let msg = if matches!(action, BisectAction::Reset(_)) {
            format!(
                "checkout: moving from {} to {}",
                old_oid.to_hex(),
                target_head_label(&target_head)
            )
        } else {
            format!(
                "checkout: moving from {} to {}",
                current_head_label(&live_view, old_oid),
                commit_oid.to_hex()
            )
        };
        if let Some(log_action) = reflog::append_action_for_ref(
            repo,
            b"HEAD",
            old_oid,
            commit_oid,
            msg.as_bytes(),
            &committer,
        )? {
            actions.push(log_action);
        }
        if live_view.head != target_head {
            actions.push(Action::WriteHead {
                expected_before: live_view.head.clone(),
                target: target_head.clone(),
            });
        }
    }

    // Pseudo-files (BISECT_* excluding BISECT_HEAD) via Action::WritePseudoFile (tag 15).
    let before_pseudo_map = pseudo_state_to_map(&before_pseudo);
    let desired_pseudo_map = session.to_pseudo_map();
    for name in PSEUDO_BISECT_NAMES {
        let key = BString::from(name);
        let before = before_pseudo_map.get(&key).cloned();
        let target = desired_pseudo_map.get(&key).cloned();
        if before != target {
            actions.push(Action::WritePseudoFile {
                path: key,
                expected_before: before,
                target,
            });
        }
    }

    let new_refs = rebuild_refs(packed, loose);
    let target_view_id = if trees_equal {
        let index_bytes = match live_view.index {
            Some(id) => Some(store.read_content_bounded(id, MAX_CAS_BYTES)?),
            None => None,
        };
        persist_target_view(
            &store,
            &objects,
            &known_cas,
            target_head,
            new_refs,
            index_bytes.as_deref(),
            target_files,
            Vec::new(),
            live_view.ref_storage,
            &live_view.shallow_oids,
        )?
    } else {
        let index_bytes = match target_index_bytes {
            Some(bytes) => Some(bytes),
            None => match live_view.index {
                Some(id) => Some(store.read_content_bounded(id, MAX_CAS_BYTES)?),
                None => None,
            },
        };
        let extra = std::mem::take(&mut cas_writes);
        persist_target_view(
            &store,
            &objects,
            &known_cas,
            target_head,
            new_refs,
            index_bytes.as_deref(),
            target_files,
            extra,
            live_view.ref_storage,
            &live_view.shallow_oids,
        )?
    };

    if actions.is_empty() && target_view_id == live_view_id {
        if !quiet {
            print_bisect_output(&stdout_text, &stderr_text)?;
        }
        return Ok(DelegateOutcome {
            status: DelegateStatus::UpToDate,
            before_view: live_view_id,
            after_view: live_view_id,
            operation_id: None,
            conflicts: Vec::new(),
            stopped_clean: false,
        });
    }

    ensure_no_foreign_locks(&repo.meta_root()?, &actions)?;
    let changes = MutationPlan::changes_for_actions(&actions);
    let plan = MutationPlan {
        expected_head,
        before_view: live_view_id,
        target_view: target_view_id,
        command: recorded_command_for(action),
        actions,
        changes,
    };
    let operation_id = transaction::run_locked_with_hook(repo, &store, &lock, &plan, hook)?;
    store.put_pseudo_snapshot(operation_id, &before_pseudo.encode()?)?;

    if !quiet {
        print_bisect_output(&stdout_text, &stderr_text)?;
    }
    Ok(DelegateOutcome {
        status: DelegateStatus::Applied,
        before_view: live_view_id,
        after_view: target_view_id,
        operation_id: Some(operation_id),
        conflicts: Vec::new(),
        stopped_clean: false,
    })
}

#[allow(clippy::too_many_lines)]
fn execute_run_command(
    repo: &LocalRepository,
    command: &[OsString],
    quiet: bool,
    hook: impl FnMut(Failpoint) -> Result<()>,
) -> Result<DelegateOutcome> {
    let store = RecoveryStore::open(repo.git_dir())?;
    let recorded = recorded_command_for(&BisectAction::Run(command.to_vec()));
    let workdir = repo.workdir().to_path_buf();
    let owned_cmd = command.to_vec();

    // Verify a bisect session is active before opening the delegated record.
    {
        let meta = repo.meta_root()?;
        if meta.entry_kind(b"BISECT_START")?.is_none() {
            return Err(Error::UnsupportedRepository(
                "you need to start by \"git2 bisect start\"".to_owned(),
            ));
        }
    }
    let _ = store;

    delegate::run_native_with_conflict_journal(
        repo,
        "bisect",
        recorded,
        false,
        Vec::new(),
        hook,
        move || {
            let live_repo = LocalRepository::discover(&workdir)?;
            let policy = RecoveryStore::open(live_repo.git_dir())?.policy()?;
            loop {
                let mut cmd_display = String::new();
                for (i, part) in owned_cmd.iter().enumerate() {
                    if i > 0 {
                        cmd_display.push(' ');
                    }
                    cmd_display.push_str(&part.to_string_lossy());
                }
                if !quiet {
                    println!("running {}", sq_quote(&cmd_display));
                }

                let mut child = Command::new(&owned_cmd[0]);
                child.args(&owned_cmd[1..]).current_dir(&workdir);
                if quiet {
                    child.stdout(Stdio::null()).stderr(Stdio::null());
                }
                let status = match child.status() {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(DelegatedExit::Failed(format!(
                            "bisect run failed to execute {}: {e}",
                            owned_cmd[0].to_string_lossy()
                        )));
                    }
                };
                let Some(code) = status.code() else {
                    return Ok(DelegatedExit::Failed(
                        "bisect run command terminated by signal".to_owned(),
                    ));
                };

                let step_action = if code == 0 {
                    BisectAction::Mark {
                        term: BisectTerm::Old,
                        revisions: Vec::new(),
                    }
                } else if code == 125 {
                    BisectAction::Skip(Vec::new())
                } else if (1..=127).contains(&code) {
                    BisectAction::Mark {
                        term: BisectTerm::New,
                        revisions: Vec::new(),
                    }
                } else {
                    return Ok(DelegatedExit::Failed(format!(
                        "bisect run aborted with exit code {code}"
                    )));
                };

                let (stdout_text, done, found_text) =
                    apply_bisect_step_inside_delegated(&live_repo, policy, &step_action)?;
                if !quiet && !stdout_text.is_empty() {
                    print!("{stdout_text}");
                    let _ = std::io::stdout().flush();
                }
                if let Some(found) = found_text {
                    let meta = live_repo.meta_root()?;
                    let temp = format!(".git2-bisect-run-{}", std::process::id());
                    meta.write_new_file_atomic(b"BISECT_RUN", found.as_bytes(), &temp)?;
                    let (_, view) = live_repo.capture_live_view_readonly(policy)?;
                    let session = BisectSession::from_repo(&live_repo, &view)?;
                    if !quiet {
                        println!("bisect found first '{}' commit", session.term_new);
                    }
                    return Ok(DelegatedExit::Success);
                }
                if done {
                    return Ok(DelegatedExit::Success);
                }
            }
        },
    )
}

#[allow(clippy::too_many_lines)]
fn apply_bisect_step_inside_delegated(
    repo: &LocalRepository,
    policy: crate::recovery::CapturePolicy,
    action: &BisectAction,
) -> Result<(String, bool, Option<String>)> {
    let (_, live_view) = repo.capture_live_view_readonly(policy)?;
    let live_index = decode_view_index_readonly(repo.git_dir(), &live_view)?;
    let objects = ObjectStore::open(repo.git_dir())?;
    let mut reader = objects.bounded_reader(MAX_OBJECT_BYTES)?;
    let mut session = BisectSession::from_repo(repo, &live_view)?;
    let step_output = apply_action_in_memory(repo, &mut reader, &live_view, &mut session, action)?;

    let (target_head, checkout_target, stdout_text, done, found_text) = match &step_output {
        StepOutput::Waiting(msg) => (live_view.head.clone(), None, msg.clone(), true, None),
        StepOutput::Continue {
            next_oid,
            stdout_text,
        } => {
            let head = if session.no_checkout {
                live_view.head.clone()
            } else {
                BString::from(format!("{next_oid}\n"))
            };
            let checkout = (!session.no_checkout).then_some(*next_oid);
            (head, checkout, stdout_text.clone(), false, None)
        }
        StepOutput::FoundFirstBad { stdout_text, .. } => (
            live_view.head.clone(),
            None,
            stdout_text.clone(),
            true,
            Some(stdout_text.clone()),
        ),
        StepOutput::AllSkipped { stdout_text } => (
            live_view.head.clone(),
            None,
            stdout_text.clone(),
            true,
            None,
        ),
        StepOutput::Reset { .. } => unreachable!("reset never inside bisect run"),
    };

    if let Some(commit_oid) = checkout_target {
        let prepared = switch::plan_checkout_only(
            repo,
            &mut reader,
            &live_view,
            live_index.as_ref(),
            commit_oid,
            policy,
        )?;
        let cas_map: HashMap<crate::recovery::ContentId, &[u8]> = prepared
            .cas_writes
            .iter()
            .map(|bytes| {
                (
                    crate::recovery::ContentId::for_bytes(bytes),
                    bytes.as_slice(),
                )
            })
            .collect();
        let store = RecoveryStore::open(repo.git_dir())?;
        let worktree = crate::paths::CheckedRoot::open(repo.workdir())?;
        let meta = repo.meta_root()?;
        for act in &prepared.actions {
            match act {
                Action::RemoveWorktreeEntry { path, .. } => {
                    worktree.remove_entry(path.as_slice())?;
                }
                Action::RemoveEmptyDir { path, .. } => {
                    worktree.remove_empty_dir(path.as_slice())?;
                }
                Action::EnsureDir { path, .. } => {
                    worktree.ensure_dir(path.as_slice())?;
                }
                Action::WriteWorktreeEntry { path, target, .. } => {
                    let temp = format!(".git2-bisect-wt-{}", std::process::id());
                    if let Some(bytes) = cas_map.get(&target.content) {
                        worktree.write_entry_atomic(path.as_slice(), target.kind, bytes, &temp)?;
                    } else {
                        let bytes = store.read_content_bounded(target.content, MAX_OBJECT_BYTES)?;
                        worktree.write_entry_atomic(path.as_slice(), target.kind, &bytes, &temp)?;
                    }
                }
                _ => {}
            }
        }
        // Fallback: if prepared.target_index_bytes wasn't written via WriteIndex above,
        // `store` may not have it persisted yet; write directly from prepared.target_index_bytes.
        if let Some(bytes) = &prepared.target_index_bytes {
            let temp = format!(".git2-bisect-idx-{}", std::process::id());
            meta.write_new_file_atomic(b"index", bytes, &temp)?;
        }
        // Update HEAD and reflog.
        let committer = reflog::committer(repo)?;
        let old_oid = reflog::head_oid(&live_view)?;
        let msg = format!(
            "checkout: moving from {} to {}",
            current_head_label(&live_view, old_oid),
            commit_oid.to_hex()
        );
        match repo.ref_storage() {
            RefStorage::Files => {
                let temp = format!(".git2-bisect-head-{}", std::process::id());
                meta.write_new_file_atomic(b"HEAD", target_head.as_slice(), &temp)?;
                let line = reflog::format_line(old_oid, commit_oid, &committer, msg.as_bytes())?;
                reflog::apply_append(&meta, b"logs/HEAD", line.as_slice(), None, false)?;
            }
            RefStorage::Reftable => {
                let oid = GitOid::from_hex(trim_newline(target_head.as_slice()))?;
                let update_index = crate::reftable::next_update_index(repo.git_dir())?;
                crate::reftable::append_updates(
                    repo.git_dir(),
                    repo.object_format(),
                    &[crate::reftable::RefUpdate {
                        name: BString::from(b"HEAD".as_slice()),
                        value: Some(crate::reftable::RefValue::Oid { oid, peeled: None }),
                    }],
                    &[crate::reftable::LogRecord {
                        refname: BString::from(b"HEAD".as_slice()),
                        update_index,
                        value: crate::reftable::LogValue::Update {
                            old_oid,
                            new_oid: commit_oid,
                            name: committer.name,
                            email: committer.email,
                            time: u64::try_from(committer.timestamp.max(0)).unwrap_or(0),
                            tz_offset: committer.timezone_offset_minutes,
                            message: BString::from(msg),
                        },
                    }],
                )?;
            }
        }
    }

    // Update refs/bisect/* and BISECT_HEAD.
    let meta = repo.meta_root()?;
    let desired_refs = session.bisect_refs_map();
    let existing_bisect_names: Vec<BString> = live_view
        .refs
        .iter()
        .filter(|(name, _)| name.starts_with(b"refs/bisect/"))
        .map(|(name, _)| name.clone())
        .collect();
    match repo.ref_storage() {
        RefStorage::Files => {
            for name in existing_bisect_names {
                if !desired_refs.contains_key(&name) {
                    meta.remove_entry(name.as_slice())?;
                }
            }
            for (name, val) in &desired_refs {
                let temp = format!(".git2-bisect-ref-{}", std::process::id());
                meta.write_new_file_atomic(name.as_slice(), val.as_slice(), &temp)?;
            }
            if let Some(bh) = session.bisect_head {
                let temp = format!(".git2-bisect-bh-{}", std::process::id());
                meta.write_new_file_atomic(b"BISECT_HEAD", format!("{bh}\n").as_bytes(), &temp)?;
            }
        }
        RefStorage::Reftable => {
            let mut updates = Vec::new();
            for name in existing_bisect_names {
                if !desired_refs.contains_key(&name) {
                    updates.push(crate::reftable::RefUpdate { name, value: None });
                }
            }
            for (name, val) in &desired_refs {
                let oid = GitOid::from_hex(trim_newline(val.as_slice()))?;
                updates.push(crate::reftable::RefUpdate {
                    name: name.clone(),
                    value: Some(crate::reftable::RefValue::Oid { oid, peeled: None }),
                });
            }
            if let Some(bh) = session.bisect_head {
                updates.push(crate::reftable::RefUpdate {
                    name: BString::from(b"BISECT_HEAD".as_slice()),
                    value: Some(crate::reftable::RefValue::Oid {
                        oid: bh,
                        peeled: None,
                    }),
                });
            }
            if !updates.is_empty() {
                crate::reftable::append_updates(
                    repo.git_dir(),
                    repo.object_format(),
                    &updates,
                    &[],
                )?;
            }
        }
    }

    // Update BISECT_* pseudo-files.
    let desired_pseudo = session.to_pseudo_map();
    for name in PSEUDO_BISECT_NAMES {
        let key = BString::from(name);
        match desired_pseudo.get(&key) {
            Some(bytes) => {
                let temp = format!(".git2-bisect-pseudo-{}", std::process::id());
                meta.write_new_file_atomic(name, bytes.as_slice(), &temp)?;
            }
            None => {
                if meta.entry_kind(name)?.is_some() {
                    meta.remove_entry(name)?;
                }
            }
        }
    }

    Ok((stdout_text, done, found_text))
}

fn pseudo_state_to_map(state: &PseudoState) -> BTreeMap<BString, BString> {
    let mut map = BTreeMap::new();
    for file in &state.files {
        if let Some(bytes) = &file.bytes {
            map.insert(file.name.clone(), bytes.clone());
        }
    }
    map
}

fn current_head_label(view: &crate::recovery::View, oid: GitOid) -> String {
    if let Ok(Some(target)) = refs::view_head_target_ref(view) {
        let short = target
            .as_slice()
            .strip_prefix(b"refs/heads/")
            .unwrap_or(target.as_slice());
        String::from_utf8_lossy(short).into_owned()
    } else {
        oid.to_hex()
    }
}

fn target_head_label(head: &BString) -> String {
    let trimmed = trim_newline(head.as_slice());
    if let Some(target) = trimmed.strip_prefix(b"ref: ") {
        let short = target.strip_prefix(b"refs/heads/").unwrap_or(target);
        String::from_utf8_lossy(short).into_owned()
    } else {
        String::from_utf8_lossy(trimmed).into_owned()
    }
}

fn print_bisect_output(stdout_text: &str, stderr_text: &str) -> Result<()> {
    if !stdout_text.is_empty() {
        let mut out = std::io::stdout().lock();
        out.write_all(stdout_text.as_bytes())?;
        out.flush()?;
    }
    if !stderr_text.is_empty() {
        let mut err = std::io::stderr().lock();
        err.write_all(stderr_text.as_bytes())?;
        err.flush()?;
    }
    Ok(())
}
