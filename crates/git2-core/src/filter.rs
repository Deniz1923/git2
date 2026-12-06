//! External clean/smudge and long-running `pkt-line` v2 filter support with trust policy.
//!
//! External filters run strictly on explicit user-requested Git mutations (`add`,
//! `switch`, `checkout`, `reset`, `restore <path>`, `stash`, `diff`, `patch`, `rm`).
//! Recovery capture, `restore --view`, `undo`, and `redo` always read and write raw
//! persisted bytes offline without executing external filter commands.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use bstr::{BStr, BString, ByteSlice};
use gix::attrs::StateRef;
use gix::prelude::Find;

use crate::repository::LocalRepository;
use crate::retention::MAX_OBJECT_BYTES;
use crate::transaction::escape_path_bytes;
use crate::{Error, Result};

const DEFAULT_FILTER_TIMEOUT_SECS: u64 = 30;
const MAX_FILTER_TIMEOUT_SECS: u64 = 3600;
const MAX_STDERR_BYTES: usize = 8192;
const MAX_PKT_LEN: usize = 65_520;
const MAX_PKT_DATA: usize = MAX_PKT_LEN - 4;
const MAX_META_PACKETS: usize = 256;

/// Policy controlling when repository external `clean`/`smudge`/`process` filters execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterPolicy {
    /// Run drivers defined in user/system/CLI config, and refuse repo-local drivers
    /// (`.git/config` / worktree config) before spawning any subprocess.
    #[default]
    Auto,
    /// Allow all configured filter drivers, including repository-local ones (`--run-filters`).
    AllowAll,
    /// Disable external filter drivers (`--no-filters`): skip optional drivers, refuse `required` ones.
    DenyAll,
}

impl FilterPolicy {
    /// Parse a textual `git2.runFilters` configuration value (`auto`, `true`, or `false`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedRepository`] if `raw` is not a recognized policy value.
    pub fn parse(raw: &BStr) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case(b"auto") {
            return Ok(Self::Auto);
        }
        if let Some(enabled) = parse_git_bool(trimmed) {
            return Ok(if enabled {
                Self::AllowAll
            } else {
                Self::DenyAll
            });
        }
        Err(Error::UnsupportedRepository(format!(
            "unsupported `git2.runFilters` value {:?} (expected auto, true, or false)",
            String::from_utf8_lossy(trimmed)
        )))
    }

    /// Resolve the repository's configured `git2.runFilters` policy (defaulting to [`Self::Auto`]).
    ///
    /// Repo-local (`.git/config` / worktree) overrides enabling `true` are ignored for security
    /// so untrusted repositories cannot auto-enable filter execution; use `--run-filters` or
    /// global/system/CLI configuration (`git config --global git2.runFilters true`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedRepository`] if the configured value is invalid.
    pub fn from_repo_config(repo: &LocalRepository) -> Result<Self> {
        let config = repo.inner.config_snapshot();
        let Some(sections) = config.sections_by_name("git2") else {
            return Ok(Self::Auto);
        };
        let mut resolved = Self::Auto;
        for section in sections {
            let Some(val) = section.body().value("runFilters") else {
                continue;
            };
            let parsed = Self::parse(val.as_ref())?;
            let is_local = matches!(
                section.meta().source,
                gix::config::Source::Local | gix::config::Source::Worktree
            );
            if is_local && parsed == Self::AllowAll {
                continue;
            }
            resolved = parsed;
        }
        Ok(resolved)
    }
}

/// Resolved external filter driver specification together with config provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterDriverSpec {
    pub name: BString,
    pub clean: Option<BString>,
    pub smudge: Option<BString>,
    pub process: Option<BString>,
    pub required: bool,
    pub defined_in_repo_config: bool,
}

#[derive(Debug, Clone)]
struct SourcedCommand {
    cmd: BString,
    repo_local: bool,
}

#[derive(Debug, Default)]
struct DriverBuilder {
    clean: Option<SourcedCommand>,
    smudge: Option<SourcedCommand>,
    process: Option<SourcedCommand>,
    required: bool,
}

impl DriverBuilder {
    fn build(self, name: BString) -> FilterDriverSpec {
        let defined_in_repo_config = self.clean.as_ref().is_some_and(|c| c.repo_local)
            || self.smudge.as_ref().is_some_and(|c| c.repo_local)
            || self.process.as_ref().is_some_and(|c| c.repo_local);
        FilterDriverSpec {
            name,
            clean: self.clean.map(|c| c.cmd),
            smudge: self.smudge.map(|c| c.cmd),
            process: self.process.map(|c| c.cmd),
            required: self.required,
            defined_in_repo_config,
        }
    }
}

fn parse_git_bool(raw: &[u8]) -> Option<bool> {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case(b"true")
        || trimmed.eq_ignore_ascii_case(b"yes")
        || trimmed.eq_ignore_ascii_case(b"on")
        || trimmed == b"1"
    {
        Some(true)
    } else if trimmed.eq_ignore_ascii_case(b"false")
        || trimmed.eq_ignore_ascii_case(b"no")
        || trimmed.eq_ignore_ascii_case(b"off")
        || trimmed == b"0"
    {
        Some(false)
    } else {
        None
    }
}

/// Inspect all `filter.<name>.*` configuration sections and record whether any command
/// originates from repo-local (`.git/config` or worktree) configuration.
fn load_filter_drivers(repo: &LocalRepository) -> BTreeMap<BString, FilterDriverSpec> {
    let config = repo.inner.config_snapshot();
    let mut builders: BTreeMap<BString, DriverBuilder> = BTreeMap::new();
    let Some(sections) = config.sections_by_name("filter") else {
        return BTreeMap::new();
    };
    for section in sections {
        let Some(subsection) = section.header().subsection_name() else {
            continue;
        };
        let is_local = matches!(
            section.meta().source,
            gix::config::Source::Local | gix::config::Source::Worktree
        );
        let entry = builders
            .entry(BString::from(subsection.as_bytes()))
            .or_default();
        let body = section.body();
        for (key, target) in [
            ("clean", &mut entry.clean),
            ("smudge", &mut entry.smudge),
            ("process", &mut entry.process),
        ] {
            if let Some(raw_val) = body.value(key) {
                *target = (!raw_val.is_empty()).then(|| SourcedCommand {
                    cmd: BString::from(raw_val.as_ref()),
                    repo_local: is_local,
                });
            }
        }
        if let Some(opt_val) = body.value_implicit("required") {
            match opt_val {
                None => entry.required = true,
                Some(raw_val) if !raw_val.is_empty() => {
                    if let Some(b) = parse_git_bool(raw_val.as_ref()) {
                        entry.required = b;
                    }
                }
                _ => {}
            }
        }
    }
    builders
        .into_iter()
        .map(|(name, b)| (name.clone(), b.build(name)))
        .collect()
}

fn resolve_filter_timeout(repo: &LocalRepository) -> Duration {
    let config = repo.inner.config_snapshot();
    let secs = config
        .integer("git2.filterTimeoutSeconds")
        .and_then(|v| u64::try_from(v).ok())
        .map_or(DEFAULT_FILTER_TIMEOUT_SECS, |v| {
            v.clamp(1, MAX_FILTER_TIMEOUT_SECS)
        });
    Duration::from_secs(secs)
}

#[derive(Clone, Copy)]
enum FilterDirection {
    Clean,
    Smudge,
}

impl FilterDirection {
    const fn label(self) -> &'static str {
        match self {
            Self::Clean => "clean",
            Self::Smudge => "smudge",
        }
    }
}

/// Filter pipeline wrapper supporting built-in EOL/encoding and policy-gated external filters.
pub(crate) struct RepoFilter<'repo> {
    local_repo: &'repo LocalRepository,
    pipeline: gix::filter::plumbing::Pipeline,
    attr_stack: gix::worktree::Stack,
    external: ExternalExecutor<'repo>,
}

struct ExternalExecutor<'repo> {
    local_repo: &'repo LocalRepository,
    drivers: BTreeMap<BString, FilterDriverSpec>,
    policy: FilterPolicy,
    timeout: Duration,
    direction: FilterDirection,
    processes: BTreeMap<BString, ProcessFilterClient>,
}

impl<'repo> RepoFilter<'repo> {
    pub(crate) fn new_clean(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
    ) -> Result<Self> {
        let policy = repo.effective_filter_policy()?;
        Self::new_inner(
            repo,
            index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            FilterDirection::Clean,
            policy,
        )
    }

    pub(crate) fn new_smudge(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
    ) -> Result<Self> {
        let policy = repo.effective_filter_policy()?;
        Self::new_inner(
            repo,
            index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
            FilterDirection::Smudge,
            policy,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn new_clean_with_policy(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
        policy: FilterPolicy,
    ) -> Result<Self> {
        Self::new_inner(
            repo,
            index,
            gix::worktree::stack::state::attributes::Source::WorktreeThenIdMapping,
            FilterDirection::Clean,
            policy,
        )
    }

    #[allow(dead_code)]
    pub(crate) fn new_smudge_with_policy(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
        policy: FilterPolicy,
    ) -> Result<Self> {
        Self::new_inner(
            repo,
            index,
            gix::worktree::stack::state::attributes::Source::IdMapping,
            FilterDirection::Smudge,
            policy,
        )
    }

    fn new_inner(
        repo: &'repo LocalRepository,
        index: &gix::index::State,
        attr_source: gix::worktree::stack::state::attributes::Source,
        direction: FilterDirection,
        policy: FilterPolicy,
    ) -> Result<Self> {
        let mut options = gix::filter::Pipeline::options(&repo.inner)
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        // Never allow `gix` itself to execute external filter processes directly;
        // external commands run through our bounded, trust-checked executor below.
        options.drivers.clear();

        let drivers = load_filter_drivers(repo);
        let timeout = resolve_filter_timeout(repo);

        let command_ctx = repo
            .inner
            .command_context()
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let pipeline = gix::filter::plumbing::Pipeline::new(command_ctx, options);
        let attr_stack = repo
            .inner
            .attributes_only(index, attr_source)
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?
            .detach();
        Ok(Self {
            local_repo: repo,
            pipeline,
            attr_stack,
            external: ExternalExecutor {
                local_repo: repo,
                drivers,
                policy,
                timeout,
                direction,
                processes: BTreeMap::new(),
            },
        })
    }

    pub(crate) fn convert_to_git(
        &mut self,
        path: &[u8],
        raw_bytes: &[u8],
        index: &gix::index::State,
    ) -> Result<Vec<u8>> {
        let rel_path = Path::new(OsStr::from_bytes(path));
        let mut check = self
            .attr_stack
            .selected_attribute_matches(["filter", "working-tree-encoding"]);
        let platform = self
            .attr_stack
            .at_path(
                rel_path,
                Some(gix::index::entry::Mode::FILE),
                &self.local_repo.inner.objects,
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        platform.matching_attributes(&mut check);
        let driver = inspect_attrs(&self.external.drivers, path, &check)?;
        let pre_filtered = if let Some(spec) = driver {
            self.external
                .run(&spec, path, raw_bytes, MAX_OBJECT_BYTES)?
        } else {
            None
        };
        let input_for_gix = pre_filtered.as_deref().unwrap_or(raw_bytes);

        let objects = &self.local_repo.inner.objects;
        let outcome = self
            .pipeline
            .convert_to_git(
                io::Cursor::new(input_for_gix),
                rel_path,
                &mut |_, attrs| {
                    platform.matching_attributes(attrs);
                },
                &mut |buf| -> std::result::Result<
                    Option<()>,
                    Box<dyn std::error::Error + Send + Sync>,
                > {
                    let Some(entry) = index.entry_by_path(path.as_bstr()) else {
                        return Ok(None);
                    };
                    let obj = objects.try_find(&entry.id, buf)?;
                    Ok(obj
                        .filter(|obj| obj.kind == gix::object::Kind::Blob)
                        .map(|_| ()))
                },
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let mut converted = Vec::with_capacity(input_for_gix.len().min(MAX_OBJECT_BYTES));
        outcome
            .take(MAX_OBJECT_BYTES as u64 + 1)
            .read_to_end(&mut converted)?;
        if converted.len() > MAX_OBJECT_BYTES {
            return Err(Error::UnsupportedRepository(format!(
                "converted blob {} exceeds max Git object size",
                escape_path_bytes(path)
            )));
        }
        Ok(converted)
    }

    pub(crate) fn convert_to_worktree(
        &mut self,
        path: &[u8],
        git_bytes: &[u8],
        max_bytes: usize,
    ) -> Result<Vec<u8>> {
        let rel_path = Path::new(OsStr::from_bytes(path));
        let mut check = self
            .attr_stack
            .selected_attribute_matches(["filter", "working-tree-encoding"]);
        let platform = self
            .attr_stack
            .at_path(
                rel_path,
                Some(gix::index::entry::Mode::FILE),
                &self.local_repo.inner.objects,
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        platform.matching_attributes(&mut check);
        let driver = inspect_attrs(&self.external.drivers, path, &check)?;
        let smudged = if let Some(spec) = driver {
            self.external.run(&spec, path, git_bytes, max_bytes)?
        } else {
            None
        };
        let input_for_gix = smudged.as_deref().unwrap_or(git_bytes);

        let outcome = self
            .pipeline
            .convert_to_worktree(
                input_for_gix,
                path.as_bstr(),
                &mut |_, attrs| {
                    platform.matching_attributes(attrs);
                },
                gix::filter::plumbing::driver::apply::Delay::Forbid,
            )
            .map_err(|error| Error::UnsupportedRepository(error.to_string()))?;
        let mut converted = Vec::with_capacity(input_for_gix.len().min(max_bytes));
        outcome
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut converted)?;
        if converted.len() > max_bytes {
            return Err(Error::UnsupportedRepository(format!(
                "converted worktree file {} exceeds persisted size limit",
                escape_path_bytes(path)
            )));
        }
        Ok(converted)
    }
}

fn inspect_attrs(
    drivers: &BTreeMap<BString, FilterDriverSpec>,
    path: &[u8],
    check: &gix::attrs::search::Outcome,
) -> Result<Option<FilterDriverSpec>> {
    let mut selected_driver: Option<FilterDriverSpec> = None;
    for matched in check.iter_selected() {
        match matched.assignment.name.as_str() {
            "filter" => {
                if let StateRef::Value(name) = matched.assignment.state
                    && let Some(spec) = drivers.get(name.as_bstr())
                {
                    selected_driver = Some(spec.clone());
                }
            }
            "working-tree-encoding" => match matched.assignment.state {
                StateRef::Set | StateRef::Unset => {
                    return Err(Error::UnsupportedRepository(format!(
                        "invalid working-tree-encoding attribute on {}",
                        escape_path_bytes(path)
                    )));
                }
                StateRef::Value(enc)
                    if !enc.as_bstr().eq_ignore_ascii_case(b"UTF-8")
                        && !enc.as_bstr().eq_ignore_ascii_case(b"utf8") =>
                {
                    return Err(Error::UnsupportedRepository(format!(
                        "working-tree-encoding {:?} on {} is not supported",
                        enc.as_bstr(),
                        escape_path_bytes(path)
                    )));
                }
                _ => {}
            },
            _ => {}
        }
    }
    Ok(selected_driver)
}

impl ExternalExecutor<'_> {
    fn run(
        &mut self,
        driver: &FilterDriverSpec,
        path: &[u8],
        input: &[u8],
        max_output_bytes: usize,
    ) -> Result<Option<Vec<u8>>> {
        let one_shot_cmd = match self.direction {
            FilterDirection::Clean => driver.clean.as_ref(),
            FilterDirection::Smudge => driver.smudge.as_ref(),
        };
        let has_cmd = driver.process.is_some() || one_shot_cmd.is_some();
        if !has_cmd {
            return Ok(None);
        }

        match self.policy {
            FilterPolicy::DenyAll => {
                if driver.required {
                    return Err(Error::UnsupportedRepository(format!(
                        "required {} filter {:?} for {} cannot run while external filters are disabled (`--no-filters` / `git2.runFilters=false`)",
                        self.direction.label(),
                        driver.name,
                        escape_path_bytes(path)
                    )));
                }
                return Ok(None);
            }
            FilterPolicy::Auto if driver.defined_in_repo_config => {
                return Err(Error::UnsupportedRepository(format!(
                    "refusing repository-local {} filter {:?} for {} under `git2.runFilters=auto`; pass `--run-filters` or set `git config --global git2.runFilters true` if you trust this driver",
                    self.direction.label(),
                    driver.name,
                    escape_path_bytes(path)
                )));
            }
            FilterPolicy::Auto | FilterPolicy::AllowAll => {}
        }

        if let Some(process_cmd) = &driver.process {
            if !self.processes.contains_key(&driver.name) {
                let client = ProcessFilterClient::spawn(
                    self.local_repo,
                    process_cmd.as_ref(),
                    self.timeout,
                )?;
                self.processes.insert(driver.name.clone(), client);
            }
            let result = {
                let client = self
                    .processes
                    .get_mut(&driver.name)
                    .expect("inserted process filter client");
                client.filter(
                    self.direction,
                    path,
                    input,
                    max_output_bytes,
                    driver.required,
                )
            };
            if self
                .processes
                .get(&driver.name)
                .is_some_and(|client| !client.alive)
            {
                self.processes.remove(&driver.name);
            }
            match result {
                Ok(Some(bytes)) => return Ok(Some(bytes)),
                Ok(None) => {
                    if let Some(cmd) = one_shot_cmd {
                        return run_oneshot_filter(
                            self.local_repo,
                            cmd.as_ref(),
                            driver.name.as_bstr(),
                            self.direction,
                            path,
                            input,
                            max_output_bytes,
                            self.timeout,
                            driver.required,
                        )
                        .map(Some);
                    }
                    return Ok(None);
                }
                Err(err) => return Err(err),
            }
        }

        if let Some(cmd) = one_shot_cmd {
            return run_oneshot_filter(
                self.local_repo,
                cmd.as_ref(),
                driver.name.as_bstr(),
                self.direction,
                path,
                input,
                max_output_bytes,
                self.timeout,
                driver.required,
            )
            .map(Some);
        }

        Ok(None)
    }
}

fn sq_quote_bytes(path: &[u8]) -> BString {
    let mut out = Vec::with_capacity(path.len() + 2);
    out.push(b'\'');
    for &b in path {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    BString::from(out)
}

fn expand_filter_command(template: &[u8], rel_path: &[u8]) -> OsString {
    let quoted = sq_quote_bytes(rel_path);
    let mut expanded = Vec::with_capacity(template.len() + quoted.len());
    let mut i = 0;
    while i < template.len() {
        if template[i] == b'%' && i + 1 < template.len() && template[i + 1] == b'f' {
            expanded.extend_from_slice(quoted.as_slice());
            i += 2;
        } else {
            expanded.push(template[i]);
            i += 1;
        }
    }
    OsString::from_vec(expanded)
}

fn configure_git_child_env(cmd: &mut Command, repo: &LocalRepository) {
    cmd.current_dir(repo.workdir())
        .env("GIT_OPTIONAL_LOCKS", "0");
    crate::context::anchor_inherited_git_environment(cmd);
    let context = crate::context::global();
    if let Some(git_dir) = context.git_dir() {
        cmd.env("GIT_DIR", git_dir);
    }
    if let Some(work_tree) = context.work_tree() {
        cmd.env("GIT_WORK_TREE", work_tree);
    }
    let overrides = context.config_overrides();
    if !overrides.is_empty() {
        let inherited = std::env::var("GIT_CONFIG_COUNT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        for (offset, entry) in overrides.iter().enumerate() {
            let index = inherited + offset;
            cmd.env(
                format!("GIT_CONFIG_KEY_{index}"),
                OsStr::from_bytes(entry.name()),
            );
            cmd.env(
                format!("GIT_CONFIG_VALUE_{index}"),
                OsStr::from_bytes(entry.value()),
            );
        }
        cmd.env(
            "GIT_CONFIG_COUNT",
            (inherited + overrides.len()).to_string(),
        );
    }
}

fn kill_child_group(child: &mut Child) {
    if let Ok(raw_pid) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

fn drain_stderr_bounded(mut reader: impl io::Read) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut scratch = [0_u8; 4096];
    loop {
        match reader.read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => {
                if kept.len() < MAX_STDERR_BYTES {
                    let take = (MAX_STDERR_BYTES - kept.len()).min(n);
                    kept.extend_from_slice(&scratch[..take]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    kept
}

#[allow(clippy::too_many_arguments)]
fn run_oneshot_filter(
    repo: &LocalRepository,
    command_template: &[u8],
    driver_name: &BStr,
    direction: FilterDirection,
    rel_path: &[u8],
    input: &[u8],
    max_output_bytes: usize,
    timeout: Duration,
    required: bool,
) -> Result<Vec<u8>> {
    let command = expand_filter_command(command_template, rel_path);
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&command)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_git_child_env(&mut cmd, repo);

    let mut child = cmd.spawn().map_err(|error| {
        Error::UnsupportedRepository(format!(
            "failed to spawn {} filter {:?} for {}: {error}",
            direction.label(),
            driver_name,
            escape_path_bytes(rel_path)
        ))
    })?;

    let mut child_stdin = child.stdin.take().expect("piped stdin");
    let child_stdout = child.stdout.take().expect("piped stdout");
    let child_stderr = child.stderr.take().expect("piped stderr");
    let deadline = Instant::now() + timeout;

    let (done_tx, done_rx) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            let _ = child_stdin.write_all(input);
            let _ = child_stdin.flush();
            drop(child_stdin);
        });
        let reader = scope.spawn(move || -> io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            let mut limited = child_stdout.take(max_output_bytes as u64 + 1);
            limited.read_to_end(&mut buf)?;
            let _ = done_tx.send(());
            Ok(buf)
        });
        let err_reader = scope.spawn(move || drain_stderr_bounded(child_stderr));

        let mut timed_out = false;
        let status: ExitStatus = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                timed_out = true;
                kill_child_group(&mut child);
                break child.wait()?;
            }
            let _ = done_rx.recv_timeout(remaining.min(Duration::from_millis(5)));
        };

        let _ = writer.join();
        let output = reader.join().map_err(|_| {
            Error::UnsupportedRepository("filter stdout reader panicked".to_owned())
        })??;
        let stderr_bytes = err_reader.join().unwrap_or_default();

        if timed_out {
            return Err(Error::UnsupportedRepository(format!(
                "{} filter {:?} for {} timed out after {}s",
                direction.label(),
                driver_name,
                escape_path_bytes(rel_path),
                timeout.as_secs()
            )));
        }
        if output.len() > max_output_bytes {
            return Err(Error::UnsupportedRepository(format!(
                "{} filter {:?} output for {} exceeds size limit ({} bytes)",
                direction.label(),
                driver_name,
                escape_path_bytes(rel_path),
                max_output_bytes
            )));
        }
        if !status.success() {
            if required {
                let detail = String::from_utf8_lossy(stderr_bytes.trim());
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                };
                return Err(Error::UnsupportedRepository(format!(
                    "required {} filter {:?} failed for {} ({status}){suffix}",
                    direction.label(),
                    driver_name,
                    escape_path_bytes(rel_path),
                )));
            }
            return Ok(input.to_vec());
        }
        Ok(output)
    })
}

type WriteRequest = (Vec<u8>, mpsc::Sender<io::Result<()>>);

/// Persistent `filter.<name>.process` client speaking Git's `pkt-line` v2 protocol.
struct ProcessFilterClient {
    child: Option<Child>,
    stdin_tx: Option<mpsc::Sender<WriteRequest>>,
    stdin_handle: Option<JoinHandle<()>>,
    stdout_rx: Option<mpsc::Receiver<io::Result<Vec<u8>>>>,
    stdout_handle: Option<JoinHandle<()>>,
    stderr_handle: Option<JoinHandle<Vec<u8>>>,
    buf: VecDeque<u8>,
    can_clean: bool,
    can_smudge: bool,
    timeout: Duration,
    alive: bool,
}

impl Drop for ProcessFilterClient {
    fn drop(&mut self) {
        self.shutdown(false);
    }
}

impl ProcessFilterClient {
    fn spawn(repo: &LocalRepository, command: &[u8], timeout: Duration) -> Result<Self> {
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(OsStr::from_bytes(command))
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_git_child_env(&mut cmd, repo);

        let mut child = cmd.spawn().map_err(|error| {
            Error::UnsupportedRepository(format!("failed to spawn process filter: {error}"))
        })?;
        let mut child_stdin = child.stdin.take().expect("piped stdin");
        let mut child_stdout = child.stdout.take().expect("piped stdout");
        let child_stderr = child.stderr.take().expect("piped stderr");

        let stderr_handle = std::thread::spawn(move || drain_stderr_bounded(child_stderr));

        let (stdin_tx, stdin_req_rx) = mpsc::channel::<WriteRequest>();
        let stdin_handle = std::thread::spawn(move || {
            while let Ok((bytes, reply)) = stdin_req_rx.recv() {
                let res = child_stdin
                    .write_all(&bytes)
                    .and_then(|()| child_stdin.flush());
                let ok = res.is_ok();
                let _ = reply.send(res);
                if !ok {
                    break;
                }
            }
            drop(child_stdin);
        });

        let (stdout_tx, stdout_rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(16);
        let stdout_handle = std::thread::spawn(move || {
            let mut scratch = vec![0_u8; 65_536];
            loop {
                match child_stdout.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(n) => {
                        if stdout_tx.send(Ok(scratch[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = stdout_tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut client = Self {
            child: Some(child),
            stdin_tx: Some(stdin_tx),
            stdin_handle: Some(stdin_handle),
            stdout_rx: Some(stdout_rx),
            stdout_handle: Some(stdout_handle),
            stderr_handle: Some(stderr_handle),
            buf: VecDeque::new(),
            can_clean: false,
            can_smudge: false,
            timeout,
            alive: true,
        };
        if let Err(err) = client.handshake() {
            client.shutdown(true);
            return Err(err);
        }
        Ok(client)
    }

    fn shutdown(&mut self, force_kill: bool) {
        self.alive = false;
        drop(self.stdin_tx.take());
        if let Some(mut child) = self.child.take() {
            if force_kill {
                kill_child_group(&mut child);
                let _ = child.wait();
            } else {
                let wait_deadline = Instant::now() + Duration::from_millis(500);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < wait_deadline => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        _ => {
                            kill_child_group(&mut child);
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
        }
        drop(self.stdout_rx.take());
        if let Some(handle) = self.stdin_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stdout_handle.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_handle.take() {
            let _ = handle.join();
        }
    }

    fn send_bytes(&mut self, bytes: Vec<u8>, deadline: Instant) -> Result<()> {
        let Some(tx) = self.stdin_tx.as_ref() else {
            return Err(Error::UnsupportedRepository(
                "process filter stdin is closed".to_owned(),
            ));
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send((bytes, reply_tx)).map_err(|_| {
            Error::UnsupportedRepository("process filter writer exited unexpectedly".to_owned())
        })?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        match reply_rx.recv_timeout(remaining) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(Error::UnsupportedRepository(format!(
                "process filter write error: {e}"
            ))),
            Err(RecvTimeoutError::Timeout) => {
                self.shutdown(true);
                Err(Error::UnsupportedRepository(
                    "process filter timed out while writing request".to_owned(),
                ))
            }
            Err(RecvTimeoutError::Disconnected) => Err(Error::UnsupportedRepository(
                "process filter writer disconnected".to_owned(),
            )),
        }
    }

    fn fill_until(&mut self, needed: usize, deadline: Instant) -> Result<bool> {
        while self.buf.len() < needed {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.shutdown(true);
                return Err(Error::UnsupportedRepository(
                    "process filter timed out while reading response".to_owned(),
                ));
            }
            let Some(rx) = self.stdout_rx.as_ref() else {
                return Ok(false);
            };
            match rx.recv_timeout(remaining) {
                Ok(Ok(chunk)) => self.buf.extend(chunk),
                Ok(Err(e)) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "process filter read error: {e}"
                    )));
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(false),
                Err(RecvTimeoutError::Timeout) => {
                    self.shutdown(true);
                    return Err(Error::UnsupportedRepository(
                        "process filter timed out while reading response".to_owned(),
                    ));
                }
            }
        }
        Ok(true)
    }

    fn read_pkt_line(&mut self, deadline: Instant) -> Result<Option<PktLine>> {
        if self.buf.is_empty() && !self.fill_until(1, deadline)? {
            return Ok(None);
        }
        if !self.fill_until(4, deadline)? {
            return Err(Error::UnsupportedRepository(
                "truncated pkt-line header from process filter".to_owned(),
            ));
        }
        let header = [
            self.buf.pop_front().expect("checked"),
            self.buf.pop_front().expect("checked"),
            self.buf.pop_front().expect("checked"),
            self.buf.pop_front().expect("checked"),
        ];
        match parse_pkt_header(header)? {
            PktHeader::Flush => Ok(Some(PktLine::Flush)),
            PktHeader::Delim => Ok(Some(PktLine::Delim)),
            PktHeader::ResponseEnd => Ok(Some(PktLine::ResponseEnd)),
            PktHeader::DataLen(n) => {
                if !self.fill_until(n, deadline)? {
                    return Err(Error::UnsupportedRepository(
                        "truncated pkt-line payload from process filter".to_owned(),
                    ));
                }
                let data: Vec<u8> = self.buf.drain(..n).collect();
                Ok(Some(PktLine::Data(data)))
            }
        }
    }

    fn read_meta_block(&mut self, deadline: Instant) -> Result<Vec<(BString, BString)>> {
        let mut pairs = Vec::new();
        for _ in 0..MAX_META_PACKETS {
            match self.read_pkt_line(deadline)? {
                Some(PktLine::Flush) => return Ok(pairs),
                Some(PktLine::Data(line)) => {
                    let trimmed = line.strip_suffix(b"\n").unwrap_or(&line);
                    if let Some(eq) = trimmed.iter().position(|&b| b == b'=') {
                        pairs.push((
                            BString::from(&trimmed[..eq]),
                            BString::from(&trimmed[eq + 1..]),
                        ));
                    } else {
                        pairs.push((BString::from(trimmed), BString::default()));
                    }
                }
                Some(other) => {
                    return Err(Error::UnsupportedRepository(format!(
                        "unexpected pkt-line packet {other:?} in filter metadata block"
                    )));
                }
                None => {
                    return Err(Error::UnsupportedRepository(
                        "unexpected EOF in process filter metadata block".to_owned(),
                    ));
                }
            }
        }
        Err(Error::UnsupportedRepository(
            "process filter metadata block exceeded packet limit".to_owned(),
        ))
    }

    fn handshake(&mut self) -> Result<()> {
        let deadline = Instant::now() + self.timeout;
        let mut hello = Vec::new();
        append_pkt_line(&mut hello, b"git-filter-client\n")?;
        append_pkt_line(&mut hello, b"version=2\n")?;
        hello.extend_from_slice(b"0000");
        self.send_bytes(hello, deadline)?;

        let server_hello = self.read_meta_block(deadline)?;
        let has_magic = server_hello
            .iter()
            .any(|(k, v)| k == b"git-filter-server" && v.is_empty());
        let has_v2 = server_hello
            .iter()
            .any(|(k, v)| k == b"version" && v == b"2");
        if !has_magic || !has_v2 {
            return Err(Error::UnsupportedRepository(
                "process filter did not negotiate `git-filter-server` `version=2`".to_owned(),
            ));
        }

        let mut caps = Vec::new();
        append_pkt_line(&mut caps, b"capability=clean\n")?;
        append_pkt_line(&mut caps, b"capability=smudge\n")?;
        caps.extend_from_slice(b"0000");
        self.send_bytes(caps, deadline)?;

        let server_caps = self.read_meta_block(deadline)?;
        for (k, v) in server_caps {
            if k == b"capability" {
                if v == b"clean" {
                    self.can_clean = true;
                } else if v == b"smudge" {
                    self.can_smudge = true;
                }
            }
        }
        Ok(())
    }

    fn send_filter_request(
        &mut self,
        direction: FilterDirection,
        path: &[u8],
        input: &[u8],
        deadline: Instant,
    ) -> Result<()> {
        let mut meta = Vec::new();
        append_pkt_line(
            &mut meta,
            format!("command={}\n", direction.label()).as_bytes(),
        )?;
        let mut path_line = Vec::with_capacity("pathname=".len() + path.len() + 1);
        path_line.extend_from_slice(b"pathname=");
        path_line.extend_from_slice(path);
        path_line.push(b'\n');
        append_pkt_line(&mut meta, &path_line)?;
        meta.extend_from_slice(b"0000");
        self.send_bytes(meta, deadline)?;

        let mut offset = 0;
        while offset < input.len() {
            let end = (offset + MAX_PKT_DATA).min(input.len());
            let mut packet = Vec::with_capacity(4 + (end - offset));
            append_pkt_line(&mut packet, &input[offset..end])?;
            self.send_bytes(packet, deadline)?;
            offset = end;
        }
        self.send_bytes(b"0000".to_vec(), deadline)
    }

    fn read_payload_stream(
        &mut self,
        direction: FilterDirection,
        path: &[u8],
        max_output_bytes: usize,
        deadline: Instant,
    ) -> Result<Vec<u8>> {
        let mut output = Vec::new();
        loop {
            match self.read_pkt_line(deadline) {
                Ok(Some(PktLine::Flush)) => return Ok(output),
                Ok(Some(PktLine::Data(chunk))) => {
                    if output.len().saturating_add(chunk.len()) > max_output_bytes {
                        self.shutdown(true);
                        return Err(Error::UnsupportedRepository(format!(
                            "process {} filter output for {} exceeds size limit ({} bytes)",
                            direction.label(),
                            escape_path_bytes(path),
                            max_output_bytes
                        )));
                    }
                    output.extend_from_slice(&chunk);
                }
                Ok(other) => {
                    self.shutdown(true);
                    return Err(Error::UnsupportedRepository(format!(
                        "unexpected pkt-line packet {other:?} in process filter payload stream"
                    )));
                }
                Err(err) => {
                    self.shutdown(true);
                    return Err(err);
                }
            }
        }
    }

    fn filter(
        &mut self,
        direction: FilterDirection,
        path: &[u8],
        input: &[u8],
        max_output_bytes: usize,
        required: bool,
    ) -> Result<Option<Vec<u8>>> {
        let supported = match direction {
            FilterDirection::Clean => self.can_clean,
            FilterDirection::Smudge => self.can_smudge,
        };
        if !supported {
            return Ok(None);
        }
        if path.contains(&b'\n') || path.contains(&0) {
            return Err(Error::UnsupportedRepository(format!(
                "path {} cannot be encoded in pkt-line filter pathname header",
                escape_path_bytes(path)
            )));
        }

        let deadline = Instant::now() + self.timeout;
        self.send_filter_request(direction, path, input, deadline)?;

        let status = match self.read_status_meta(deadline) {
            Ok(status) => status,
            Err(err) => {
                self.shutdown(true);
                return Err(err);
            }
        };
        match status {
            FilterStatus::Success => {}
            FilterStatus::Error => {
                if required {
                    return Err(Error::UnsupportedRepository(format!(
                        "required process {} filter returned status=error for {}",
                        direction.label(),
                        escape_path_bytes(path)
                    )));
                }
                return Ok(None);
            }
            FilterStatus::Abort => {
                self.shutdown(true);
                return Err(Error::UnsupportedRepository(format!(
                    "process {} filter returned status=abort for {}",
                    direction.label(),
                    escape_path_bytes(path)
                )));
            }
        }

        let output = self.read_payload_stream(direction, path, max_output_bytes, deadline)?;

        // Trailing status list (zero or more key=value lines followed by `0000`).
        match self.read_trailing_status_opt(deadline) {
            Ok(None | Some(FilterStatus::Success)) => Ok(Some(output)),
            Ok(Some(FilterStatus::Error)) => {
                if required {
                    Err(Error::UnsupportedRepository(format!(
                        "required process {} filter failed after streaming {} (status=error)",
                        direction.label(),
                        escape_path_bytes(path)
                    )))
                } else {
                    Ok(None)
                }
            }
            Ok(Some(FilterStatus::Abort)) => {
                self.shutdown(true);
                Err(Error::UnsupportedRepository(format!(
                    "process {} filter aborted after streaming {} (status=abort)",
                    direction.label(),
                    escape_path_bytes(path)
                )))
            }
            Err(err) => {
                self.shutdown(true);
                Err(err)
            }
        }
    }

    fn read_status_meta(&mut self, deadline: Instant) -> Result<FilterStatus> {
        let meta = self.read_meta_block(deadline)?;
        parse_status_from_meta(&meta)?.ok_or_else(|| {
            Error::UnsupportedRepository(
                "malformed pkt-line response: missing `status=` header from process filter"
                    .to_owned(),
            )
        })
    }

    fn read_trailing_status_opt(&mut self, deadline: Instant) -> Result<Option<FilterStatus>> {
        let meta = self.read_meta_block(deadline)?;
        parse_status_from_meta(&meta)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FilterStatus {
    Success,
    Error,
    Abort,
}

fn parse_status_from_meta(meta: &[(BString, BString)]) -> Result<Option<FilterStatus>> {
    let mut found = None;
    for (k, v) in meta {
        if k == b"status" {
            found = Some(match v.as_slice() {
                b"success" => FilterStatus::Success,
                b"error" => FilterStatus::Error,
                b"abort" => FilterStatus::Abort,
                other => {
                    return Err(Error::UnsupportedRepository(format!(
                        "unknown process filter status {:?}",
                        String::from_utf8_lossy(other)
                    )));
                }
            });
        }
    }
    Ok(found)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PktHeader {
    Flush,
    Delim,
    ResponseEnd,
    DataLen(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PktLine {
    Flush,
    Delim,
    ResponseEnd,
    Data(Vec<u8>),
}

fn parse_pkt_header(header: [u8; 4]) -> Result<PktHeader> {
    let Ok(hex) = std::str::from_utf8(&header) else {
        return Err(Error::UnsupportedRepository(
            "non-UTF8 pkt-line length prefix".to_owned(),
        ));
    };
    if !header.iter().all(u8::is_ascii_hexdigit) {
        return Err(Error::UnsupportedRepository(format!(
            "invalid hex pkt-line length prefix {hex:?}"
        )));
    }
    let total = usize::from_str_radix(hex, 16)
        .map_err(|_| Error::UnsupportedRepository(format!("invalid pkt-line length {hex:?}")))?;
    match total {
        0 => Ok(PktHeader::Flush),
        1 => Ok(PktHeader::Delim),
        2 => Ok(PktHeader::ResponseEnd),
        3 => Err(Error::UnsupportedRepository(
            "invalid reserved pkt-line length 0003".to_owned(),
        )),
        4..=MAX_PKT_LEN => Ok(PktHeader::DataLen(total - 4)),
        other => Err(Error::UnsupportedRepository(format!(
            "pkt-line packet length {other} exceeds {MAX_PKT_LEN}"
        ))),
    }
}

fn append_pkt_line(out: &mut Vec<u8>, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_PKT_DATA {
        return Err(Error::UnsupportedRepository(format!(
            "pkt-line payload of {} bytes exceeds {MAX_PKT_DATA}",
            payload.len()
        )));
    }
    let total = payload.len() + 4;
    out.extend_from_slice(format!("{total:04x}").as_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Panic-free fuzz helper exercising shallow parsing and `pkt-line` v2 frame decoding.
pub(crate) fn fuzz_shallow_and_pktline(data: &[u8]) {
    let _ = crate::shallow::parse_shallow_bytes(data, crate::object::ObjectFormat::Sha1);
    let _ = crate::shallow::parse_shallow_bytes(data, crate::object::ObjectFormat::Sha256);
    if let Ok(policy) = std::str::from_utf8(data) {
        let _ = FilterPolicy::parse(BStr::new(policy));
    }

    let mut cursor = data;
    let mut meta = Vec::new();
    while cursor.len() >= 4 {
        let header = [cursor[0], cursor[1], cursor[2], cursor[3]];
        cursor = &cursor[4..];
        let Ok(pkt_hdr) = parse_pkt_header(header) else {
            break;
        };
        match pkt_hdr {
            PktHeader::Flush | PktHeader::Delim | PktHeader::ResponseEnd => {
                let _ = parse_status_from_meta(&meta);
                meta.clear();
            }
            PktHeader::DataLen(n) => {
                if cursor.len() < n {
                    break;
                }
                let payload = &cursor[..n];
                cursor = &cursor[n..];
                let trimmed = payload.strip_suffix(b"\n").unwrap_or(payload);
                if meta.len() < MAX_META_PACKETS {
                    if let Some(eq) = trimmed.iter().position(|&b| b == b'=') {
                        meta.push((
                            BString::from(&trimmed[..eq]),
                            BString::from(&trimmed[eq + 1..]),
                        ));
                    } else {
                        meta.push((BString::from(trimmed), BString::default()));
                    }
                }
            }
        }
    }
    let _ = parse_status_from_meta(&meta);
}
