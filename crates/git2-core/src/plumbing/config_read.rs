//! Native read-only `git2 config` queries.
//!
//! Honors system, global, local, worktree, environment (`GIT_CONFIG_*`), and `-c` overrides
//! without shelling out or creating `.git/git2/`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use bstr::{BStr, BString, ByteSlice};
use gix::config::File as ConfigFile;

use crate::context::{self, ConfigOverride};
use crate::options::long_option;
use crate::repository::{LocalRepository, common_dir_from_git_dir};
use crate::{Error, Result};

/// Return true if `args` requests a config mutation or editor invocation.
pub(crate) fn is_write_invocation(args: &[OsString]) -> bool {
    const WRITE_FLAGS: [&str; 9] = [
        "--add",
        "--replace-all",
        "--unset",
        "--unset-all",
        "--rename-section",
        "--remove-section",
        "--edit",
        "-e",
        "set",
    ];
    let mut after_barrier = false;
    let mut skip_next = false;
    let mut has_action = false;
    let mut positionals = 0_usize;

    for (idx, arg) in args.iter().enumerate() {
        let bytes = arg.as_bytes();
        if skip_next {
            skip_next = false;
            continue;
        }
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if WRITE_FLAGS
                .iter()
                .any(|f| arg == OsStr::new(f) || (f.starts_with("--") && long_option(arg, f)))
            {
                return true;
            }
            if matches!(
                bytes,
                b"--get" | b"--get-all" | b"--get-regexp" | b"--get-urlmatch" | b"--list" | b"-l"
            ) || long_option(arg, "--get")
                || long_option(arg, "--get-all")
                || long_option(arg, "--get-regexp")
                || long_option(arg, "--list")
            {
                has_action = true;
                continue;
            }
            if matches!(
                bytes,
                b"-f"
                    | b"--file"
                    | b"--blob"
                    | b"--default"
                    | b"--type"
                    | b"-t"
                    | b"--get-color"
                    | b"--get-colorbool"
            ) {
                skip_next = true;
            }
            continue;
        }
        if idx == 0
            && matches!(
                bytes,
                b"get"
                    | b"list"
                    | b"set"
                    | b"unset"
                    | b"rename-section"
                    | b"remove-section"
                    | b"edit"
            )
        {
            if matches!(
                bytes,
                b"set" | b"unset" | b"rename-section" | b"remove-section" | b"edit"
            ) {
                return true;
            }
            has_action = true;
            continue;
        }
        positionals += 1;
    }

    !has_action && positionals >= 2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScopeFilter {
    All,
    Local,
    Global,
    System,
    Worktree,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    DefaultGetOrSet,
    Get,
    GetAll,
    GetRegexp,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueType {
    None,
    Bool,
    Int,
    BoolOrInt,
    Path,
}

#[derive(Debug, Clone)]
pub(crate) struct ConfigEntry {
    pub(crate) scope: &'static str,
    pub(crate) origin: BString,
    pub(crate) raw_key: BString,
    pub(crate) value: Option<BString>,
}

/// Run read-only `git2 config` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut action = Action::DefaultGetOrSet;
    let mut scope_filter = ScopeFilter::All;
    let mut explicit_file: Option<PathBuf> = None;
    let mut show_origin = false;
    let mut show_scope = false;
    let mut name_only = false;
    let mut nul_terminated = false;
    let mut value_type = ValueType::None;
    let mut default_val: Option<BString> = None;
    let mut includes: Option<bool> = None;
    let mut positionals: Vec<OsString> = Vec::new();

    let mut i = 0;
    let mut after_barrier = false;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 config [<options>]")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-l" || long_option(arg, "--list") {
                action = Action::List;
            } else if bytes == b"-z" || long_option(arg, "--null") {
                nul_terminated = true;
            } else if long_option(arg, "--get-all") {
                action = Action::GetAll;
            } else if long_option(arg, "--get-regexp") {
                action = Action::GetRegexp;
            } else if long_option(arg, "--get") {
                action = Action::Get;
            } else if long_option(arg, "--show-origin") {
                show_origin = true;
            } else if long_option(arg, "--show-scope") {
                show_scope = true;
            } else if long_option(arg, "--name-only") {
                name_only = true;
            } else if long_option(arg, "--local") {
                scope_filter = ScopeFilter::Local;
            } else if long_option(arg, "--global") {
                scope_filter = ScopeFilter::Global;
            } else if long_option(arg, "--system") {
                scope_filter = ScopeFilter::System;
            } else if long_option(arg, "--worktree") {
                scope_filter = ScopeFilter::Worktree;
            } else if long_option(arg, "--bool") {
                value_type = ValueType::Bool;
            } else if long_option(arg, "--int") {
                value_type = ValueType::Int;
            } else if long_option(arg, "--bool-or-int") {
                value_type = ValueType::BoolOrInt;
            } else if long_option(arg, "--path") {
                value_type = ValueType::Path;
            } else if long_option(arg, "--includes") {
                includes = Some(true);
            } else if long_option(arg, "--no-includes") {
                includes = Some(false);
            } else if let Some(val) = take_opt_val(args, &mut i, "-f", "--file")? {
                scope_filter = ScopeFilter::File;
                let p = PathBuf::from(OsStr::from_bytes(&val));
                explicit_file = Some(if p.is_absolute() { p } else { cwd.join(p) });
            } else if let Some(val) = take_opt_val(args, &mut i, "-t", "--type")? {
                value_type = match val.as_slice() {
                    b"bool" => ValueType::Bool,
                    b"int" => ValueType::Int,
                    b"bool-or-int" => ValueType::BoolOrInt,
                    b"path" => ValueType::Path,
                    b"color" | b"expiry-date" => ValueType::None,
                    other => {
                        let mut err = std::io::stderr().lock();
                        writeln!(
                            err,
                            "error: unrecognized --type argument, {}",
                            String::from_utf8_lossy(other)
                        )?;
                        return Ok(129);
                    }
                };
            } else if let Some(val) = take_opt_val(args, &mut i, "", "--default")? {
                default_val = Some(BString::from(val));
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(
                    err,
                    "error: unknown option `{}`\nusage: git2 config [<options>]",
                    arg.to_string_lossy()
                )?;
                return Ok(129);
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }

    if action == Action::DefaultGetOrSet {
        if let Some(first) = positionals.first() {
            if first == "list" && positionals.len() == 1 {
                action = Action::List;
                positionals.clear();
            } else if first == "get" {
                action = Action::Get;
                positionals.remove(0);
            } else {
                action = Action::Get;
            }
        } else {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 config [<options>]")?;
            return Ok(129);
        }
    }

    let follow_includes = includes.unwrap_or(scope_filter == ScopeFilter::All);
    let loaded = match load_entries(cwd, scope_filter, explicit_file.as_deref(), follow_includes) {
        Ok(entries) => entries,
        Err(ConfigLoadError::Code { code, message }) => {
            if !message.is_empty() {
                let mut err = std::io::stderr().lock();
                writeln!(err, "{message}")?;
            }
            return Ok(code);
        }
        Err(ConfigLoadError::Other(e)) => return Err(e),
    };

    let mut out = std::io::stdout().lock();
    match action {
        Action::List => {
            for entry in &loaded {
                write_entry(
                    &mut out,
                    entry,
                    true,
                    name_only,
                    show_origin,
                    show_scope,
                    nul_terminated,
                    value_type,
                )?;
            }
            Ok(0)
        }
        Action::Get | Action::GetAll => {
            let Some(key_os) = positionals.first() else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "usage: git2 config [<options>]")?;
                return Ok(129);
            };
            let Some((target_sec, target_sub, target_var)) = parse_key(key_os.as_bytes()) else {
                let mut err = std::io::stderr().lock();
                writeln!(
                    err,
                    "error: key does not contain a section: {}",
                    key_os.to_string_lossy()
                )?;
                return Ok(1);
            };
            let matches: Vec<&ConfigEntry> = loaded
                .iter()
                .filter(|entry| {
                    key_matches(
                        entry.raw_key.as_slice(),
                        target_sec.as_slice(),
                        target_sub.as_deref().map(Vec::as_slice),
                        target_var.as_slice(),
                    )
                })
                .collect();
            if matches.is_empty() {
                if let Some(def) = default_val {
                    let formatted = format_typed_value(Some(&def), value_type)?;
                    write_formatted_single(
                        &mut out,
                        formatted.as_bstr(),
                        key_os.as_bytes(),
                        false,
                        name_only,
                        show_origin,
                        show_scope,
                        nul_terminated,
                        "command",
                        b"",
                    )?;
                    return Ok(0);
                }
                return Ok(1);
            }
            if action == Action::Get {
                let last = matches[matches.len() - 1];
                write_entry(
                    &mut out,
                    last,
                    false,
                    name_only,
                    show_origin,
                    show_scope,
                    nul_terminated,
                    value_type,
                )?;
            } else {
                for entry in matches {
                    write_entry(
                        &mut out,
                        entry,
                        false,
                        name_only,
                        show_origin,
                        show_scope,
                        nul_terminated,
                        value_type,
                    )?;
                }
            }
            Ok(0)
        }
        Action::GetRegexp => {
            let Some(pat_os) = positionals.first() else {
                return Ok(129);
            };
            let pat = String::from_utf8_lossy(pat_os.as_bytes());
            let Ok(re) = regex::bytes::Regex::new(&pat) else {
                return Ok(6);
            };
            let mut matched = false;
            for entry in &loaded {
                if re.is_match(entry.raw_key.as_slice()) {
                    matched = true;
                    write_entry(
                        &mut out,
                        entry,
                        true,
                        name_only,
                        show_origin,
                        show_scope,
                        nul_terminated,
                        value_type,
                    )?;
                }
            }
            Ok(i32::from(!matched))
        }
        Action::DefaultGetOrSet => unreachable!(),
    }
}

fn take_opt_val(
    args: &[OsString],
    i: &mut usize,
    short: &str,
    long: &str,
) -> Result<Option<Vec<u8>>> {
    let bytes = args[*i].as_bytes();
    if !long.is_empty() && long_option(&args[*i], long) {
        if let Some(eq) = bytes.iter().position(|b| *b == b'=') {
            return Ok(Some(bytes[eq + 1..].to_vec()));
        }
        if let Some(next) = args.get(*i + 1) {
            *i += 1;
            return Ok(Some(next.as_bytes().to_vec()));
        }
        return Err(Error::UnsupportedRepository(format!(
            "option `{long}` requires a value"
        )));
    }
    if !short.is_empty() && bytes == short.as_bytes() {
        if let Some(next) = args.get(*i + 1) {
            *i += 1;
            return Ok(Some(next.as_bytes().to_vec()));
        }
        return Err(Error::UnsupportedRepository(format!(
            "option `{short}` requires a value"
        )));
    }
    Ok(None)
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn write_entry(
    out: &mut impl std::io::Write,
    entry: &ConfigEntry,
    include_key: bool,
    name_only: bool,
    show_origin: bool,
    show_scope: bool,
    nul: bool,
    value_type: ValueType,
) -> Result<()> {
    let val = if name_only {
        BString::new(Vec::new())
    } else {
        format_typed_value(entry.value.as_ref(), value_type)?
    };
    write_formatted_single(
        out,
        val.as_bstr(),
        entry.raw_key.as_slice(),
        include_key,
        name_only,
        show_origin,
        show_scope,
        nul,
        entry.scope,
        entry.origin.as_slice(),
    )
}

#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
fn write_formatted_single(
    out: &mut impl std::io::Write,
    val: &BStr,
    key: &[u8],
    include_key: bool,
    name_only: bool,
    show_origin: bool,
    show_scope: bool,
    nul: bool,
    scope: &str,
    origin: &[u8],
) -> Result<()> {
    if show_scope {
        out.write_all(scope.as_bytes())?;
        out.write_all(if nul { b"\0" } else { b"\t" })?;
    }
    if show_origin {
        out.write_all(origin)?;
        out.write_all(if nul { b"\0" } else { b"\t" })?;
    }
    if name_only {
        out.write_all(key)?;
    } else if include_key {
        out.write_all(key)?;
        out.write_all(if nul { b"\n" } else { b"=" })?;
        out.write_all(val)?;
    } else {
        out.write_all(val)?;
    }
    out.write_all(if nul { b"\0" } else { b"\n" })?;
    Ok(())
}

fn format_typed_value(value: Option<&BString>, ty: ValueType) -> Result<BString> {
    let Some(raw) = value else {
        return match ty {
            ValueType::Bool => Ok(BString::from(b"true".as_slice())),
            ValueType::None | ValueType::Path => Ok(BString::new(Vec::new())),
            ValueType::Int | ValueType::BoolOrInt => Err(Error::UnsupportedRepository(
                "missing value for integer config".to_owned(),
            )),
        };
    };
    match ty {
        ValueType::None => Ok(raw.clone()),
        ValueType::Bool => {
            let b = gix::config::Boolean::try_from(raw.as_bstr()).map_err(|_| {
                Error::UnsupportedRepository(format!(
                    "fatal: bad boolean config value '{}'",
                    raw.to_str_lossy()
                ))
            })?;
            Ok(BString::from(if b.0 {
                b"true".as_slice()
            } else {
                b"false".as_slice()
            }))
        }
        ValueType::Int => {
            let parsed = gix::config::Integer::try_from(raw.as_bstr()).map_err(|_| {
                Error::UnsupportedRepository(format!(
                    "fatal: bad numeric config value '{}'",
                    raw.to_str_lossy()
                ))
            })?;
            let n = parsed.to_decimal().ok_or_else(|| {
                Error::UnsupportedRepository(format!(
                    "fatal: bad numeric config value '{}'",
                    raw.to_str_lossy()
                ))
            })?;
            Ok(BString::from(n.to_string()))
        }
        ValueType::BoolOrInt => {
            if let Ok(b) = gix::config::Boolean::try_from(raw.as_bstr()) {
                Ok(BString::from(if b.0 {
                    b"true".as_slice()
                } else {
                    b"false".as_slice()
                }))
            } else {
                let parsed = gix::config::Integer::try_from(raw.as_bstr()).map_err(|_| {
                    Error::UnsupportedRepository(format!(
                        "fatal: bad numeric config value '{}'",
                        raw.to_str_lossy()
                    ))
                })?;
                let n = parsed.to_decimal().ok_or_else(|| {
                    Error::UnsupportedRepository(format!(
                        "fatal: bad numeric config value '{}'",
                        raw.to_str_lossy()
                    ))
                })?;
                Ok(BString::from(n.to_string()))
            }
        }
        ValueType::Path => {
            if let Some(rest) = raw.strip_prefix(b"~/")
                && let Some(home) = std::env::var_os("HOME")
            {
                let mut p = home.into_vec();
                if !p.ends_with(b"/") {
                    p.push(b'/');
                }
                p.extend_from_slice(rest);
                return Ok(BString::from(p));
            }
            Ok(raw.clone())
        }
    }
}

pub(crate) fn parse_key(raw: &[u8]) -> Option<(BString, Option<BString>, BString)> {
    let first_dot = raw.iter().position(|b| *b == b'.')?;
    let last_dot = raw.iter().rposition(|b| *b == b'.')?;
    let sec = &raw[..first_dot];
    let var = &raw[last_dot + 1..];
    if sec.is_empty() || var.is_empty() {
        return None;
    }
    let sub = if first_dot < last_dot {
        Some(BString::from(&raw[first_dot + 1..last_dot]))
    } else {
        None
    };
    Some((
        BString::from(sec.to_ascii_lowercase()),
        sub,
        BString::from(var.to_ascii_lowercase()),
    ))
}

fn key_matches(raw_key: &[u8], sec: &[u8], sub: Option<&[u8]>, var: &[u8]) -> bool {
    let Some((e_sec, e_sub, e_var)) = parse_key(raw_key) else {
        return false;
    };
    e_sec.as_slice() == sec
        && e_sub.as_ref().map(|v| v.as_slice()) == sub
        && e_var.as_slice() == var
}

enum ConfigLoadError {
    Code { code: i32, message: String },
    Other(Error),
}

/// Resolve the `git_dir`/`common_dir` from context or `cwd` without requiring a full repo.
pub(crate) fn discover_git_dirs(cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let ctx = context::global();
    if let Some(gd) = ctx.git_dir().map(Path::to_path_buf).or_else(|| {
        std::env::var_os("GIT_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    }) {
        let gd = if gd.is_absolute() { gd } else { cwd.join(gd) };
        if gd.is_dir() {
            let common = common_dir_from_git_dir(&gd)
                .ok()
                .unwrap_or_else(|| gd.clone());
            return Some((gd, common));
        }
        return None;
    }
    if let Ok(repo) = LocalRepository::discover(cwd) {
        return Some((
            repo.git_dir().to_path_buf(),
            repo.common_dir().to_path_buf(),
        ));
    }
    let mut dir = Some(cwd);
    while let Some(cur) = dir {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            let common = common_dir_from_git_dir(&dot_git)
                .ok()
                .unwrap_or_else(|| dot_git.clone());
            return Some((dot_git, common));
        }
        if dot_git.is_file()
            && let Ok(bytes) = fs::read(&dot_git)
            && let Some(rest) = bytes.strip_prefix(b"gitdir:")
        {
            let trimmed = rest.trim();
            let target = PathBuf::from(OsStr::from_bytes(trimmed));
            let gd = if target.is_absolute() {
                target
            } else {
                cur.join(target)
            };
            if gd.is_dir() {
                let common = common_dir_from_git_dir(&gd)
                    .ok()
                    .unwrap_or_else(|| gd.clone());
                return Some((gd, common));
            }
        }
        dir = cur.parent();
    }
    None
}

#[allow(clippy::too_many_lines)]
fn load_entries(
    cwd: &Path,
    scope_filter: ScopeFilter,
    explicit_file: Option<&Path>,
    follow_includes: bool,
) -> std::result::Result<Vec<ConfigEntry>, ConfigLoadError> {
    let mut entries = Vec::new();
    let mut seen_includes = BTreeSet::new();
    let dirs = discover_git_dirs(cwd);

    if scope_filter == ScopeFilter::File {
        let path = explicit_file.expect("explicit file");
        let display = path.as_os_str().as_bytes();
        let bytes = fs::read(path).map_err(|e| ConfigLoadError::Code {
            code: 128,
            message: format!(
                "fatal: unable to read config file '{}': {e}",
                path.display()
            ),
        })?;
        append_file_entries(
            &bytes,
            "file",
            &[b"file:", display].concat(),
            Some(path),
            follow_includes,
            dirs.as_ref().map(|(g, _)| g.as_path()),
            &mut seen_includes,
            &mut entries,
        )
        .map_err(ConfigLoadError::Other)?;
        return Ok(entries);
    }

    if matches!(scope_filter, ScopeFilter::All | ScopeFilter::System)
        && std::env::var_os("GIT_CONFIG_NOSYSTEM").is_none_or(|v| v.is_empty() || v == "0")
    {
        let sys_path = std::env::var_os("GIT_CONFIG_SYSTEM")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("/etc/gitconfig"), PathBuf::from);
        if let Ok(bytes) = fs::read(&sys_path) {
            let origin = [b"file:", sys_path.as_os_str().as_bytes()].concat();
            append_file_entries(
                &bytes,
                "system",
                &origin,
                Some(&sys_path),
                follow_includes,
                dirs.as_ref().map(|(g, _)| g.as_path()),
                &mut seen_includes,
                &mut entries,
            )
            .map_err(ConfigLoadError::Other)?;
        }
    }

    if matches!(scope_filter, ScopeFilter::All | ScopeFilter::Global) {
        let global_paths = resolve_global_config_paths();
        for gp in global_paths {
            if let Ok(bytes) = fs::read(&gp) {
                let origin = [b"file:", gp.as_os_str().as_bytes()].concat();
                append_file_entries(
                    &bytes,
                    "global",
                    &origin,
                    Some(&gp),
                    follow_includes,
                    dirs.as_ref().map(|(g, _)| g.as_path()),
                    &mut seen_includes,
                    &mut entries,
                )
                .map_err(ConfigLoadError::Other)?;
            }
        }
    }

    if matches!(scope_filter, ScopeFilter::All | ScopeFilter::Local) {
        if let Some((git_dir, common_dir)) = &dirs {
            let local_path = common_dir.join("config");
            let origin: Vec<u8> =
                if *git_dir == *common_dir && local_path == cwd.join(".git/config") {
                    b"file:.git/config".to_vec()
                } else {
                    [b"file:", local_path.as_os_str().as_bytes()].concat()
                };
            if let Ok(bytes) = fs::read(&local_path) {
                append_file_entries(
                    &bytes,
                    "local",
                    &origin,
                    Some(&local_path),
                    follow_includes,
                    Some(git_dir.as_path()),
                    &mut seen_includes,
                    &mut entries,
                )
                .map_err(ConfigLoadError::Other)?;
            }
        } else if scope_filter == ScopeFilter::Local {
            return Err(ConfigLoadError::Code {
                code: 128,
                message: "fatal: --local can only be used inside a git repository".to_owned(),
            });
        }
    }

    if matches!(scope_filter, ScopeFilter::All | ScopeFilter::Worktree) {
        if let Some((git_dir, common_dir)) = &dirs {
            let wt_config = git_dir.join("config.worktree");
            let worktree_cfg_enabled = has_worktree_config_enabled(common_dir);
            if worktree_cfg_enabled && let Ok(bytes) = fs::read(&wt_config) {
                let origin = [b"file:", wt_config.as_os_str().as_bytes()].concat();
                append_file_entries(
                    &bytes,
                    "worktree",
                    &origin,
                    Some(&wt_config),
                    follow_includes,
                    Some(git_dir.as_path()),
                    &mut seen_includes,
                    &mut entries,
                )
                .map_err(ConfigLoadError::Other)?;
            }
        } else if scope_filter == ScopeFilter::Worktree {
            return Err(ConfigLoadError::Code {
                code: 128,
                message: "fatal: --worktree can only be used inside a git repository".to_owned(),
            });
        }
    }

    if scope_filter == ScopeFilter::All {
        append_env_config_entries(&mut entries);
        for ov in context::global().config_overrides() {
            append_override_entry(ov, &mut entries);
        }
    }

    Ok(entries)
}

fn has_worktree_config_enabled(common_dir: &Path) -> bool {
    let Ok(bytes) = fs::read(common_dir.join("config")) else {
        return false;
    };
    let Ok(file) = ConfigFile::from_bytes_no_includes(
        &bytes,
        gix::config::file::Metadata::api(),
        gix::config::file::init::Options::default(),
    ) else {
        return false;
    };
    file.boolean("extensions.worktreeConfig")
        .and_then(std::result::Result::ok)
        .unwrap_or(false)
}

pub(crate) fn resolve_global_config_paths() -> Vec<PathBuf> {
    if let Some(env_global) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        if env_global.is_empty() || env_global == "/dev/null" {
            return Vec::new();
        }
        return vec![PathBuf::from(env_global)];
    }
    let mut out = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(xdg).join("git/config"));
    } else if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(home).join(".config/git/config"));
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        out.push(PathBuf::from(home).join(".gitconfig"));
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn append_file_entries(
    bytes: &[u8],
    scope: &'static str,
    origin: &[u8],
    file_path: Option<&Path>,
    follow_includes: bool,
    git_dir: Option<&Path>,
    seen_includes: &mut BTreeSet<PathBuf>,
    out: &mut Vec<ConfigEntry>,
) -> Result<()> {
    let file = ConfigFile::from_bytes_no_includes(
        bytes,
        gix::config::file::Metadata::api(),
        gix::config::file::init::Options::default(),
    )
    .map_err(|e| Error::UnsupportedRepository(format!("invalid git config: {e}")))?;

    for section in file.sections() {
        let sec_name = section.header().name().to_ascii_lowercase();
        let sub_name = section.header().subsection_name().map(|s| s.to_vec());
        // Preserve declaration order while deduplicating multi-value keys.
        let mut seen_keys: BTreeSet<BString> = BTreeSet::new();
        for key_name in section.value_names() {
            let mut full = sec_name.clone();
            if let Some(sub) = &sub_name {
                full.push(b'.');
                full.extend_from_slice(sub);
            }
            full.push(b'.');
            full.extend_from_slice(key_name.as_ref().to_ascii_lowercase().as_bytes());
            let full_b = BString::from(full.clone());
            if !seen_keys.insert(full_b) {
                continue;
            }
            for val in section.values(key_name.as_ref()) {
                let raw_val = BString::from(val.to_vec());
                out.push(ConfigEntry {
                    scope,
                    origin: BString::from(origin),
                    raw_key: BString::from(full.clone()),
                    value: Some(raw_val.clone()),
                });
                if follow_includes
                    && sec_name == b"include"
                    && sub_name.is_none()
                    && key_name.as_ref().eq_ignore_ascii_case("path")
                {
                    let inc_path = resolve_include_path(file_path, raw_val.as_slice());
                    if let Some(inc) = inc_path
                        && seen_includes.insert(inc.clone())
                        && let Ok(inc_bytes) = fs::read(&inc)
                    {
                        let inc_origin = [b"file:", inc.as_os_str().as_bytes()].concat();
                        append_file_entries(
                            &inc_bytes,
                            scope,
                            &inc_origin,
                            Some(&inc),
                            true,
                            git_dir,
                            seen_includes,
                            out,
                        )?;
                    }
                }
                if follow_includes
                    && sec_name == b"includeif"
                    && key_name.as_ref().eq_ignore_ascii_case("path")
                    && let Some(cond) = &sub_name
                    && include_if_matches(cond, git_dir)
                {
                    let inc_path = resolve_include_path(file_path, raw_val.as_slice());
                    if let Some(inc) = inc_path
                        && seen_includes.insert(inc.clone())
                        && let Ok(inc_bytes) = fs::read(&inc)
                    {
                        let inc_origin = [b"file:", inc.as_os_str().as_bytes()].concat();
                        append_file_entries(
                            &inc_bytes,
                            scope,
                            &inc_origin,
                            Some(&inc),
                            true,
                            git_dir,
                            seen_includes,
                            out,
                        )?;
                    }
                }
            }
        }
    }
    Ok(())
}

fn resolve_include_path(base_file: Option<&Path>, raw: &[u8]) -> Option<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix(b"~/") {
        let home = std::env::var_os("HOME")?;
        PathBuf::from(home).join(OsStr::from_bytes(rest))
    } else {
        let p = PathBuf::from(OsStr::from_bytes(raw));
        if p.is_absolute() {
            p
        } else {
            base_file?.parent()?.join(p)
        }
    };
    Some(expanded)
}

fn include_if_matches(cond: &[u8], git_dir: Option<&Path>) -> bool {
    let Some(gd) = git_dir else {
        return false;
    };
    if let Some(pat) = cond.strip_prefix(b"gitdir:") {
        let pat_str = String::from_utf8_lossy(pat);
        let gd_str = gd.to_string_lossy();
        return gd_str.contains(pat_str.trim_end_matches('/'));
    }
    if let Some(branch) = cond.strip_prefix(b"onbranch:")
        && let Ok(head) = fs::read(gd.join("HEAD"))
        && let Some(rest) = head.strip_prefix(b"ref: refs/heads/")
    {
        let cur = rest.trim_end();
        let target = branch.strip_suffix(b"/").unwrap_or(branch);
        return cur == target || cur.starts_with(&[target, b"/"].concat());
    }
    false
}

fn append_env_config_entries(out: &mut Vec<ConfigEntry>) {
    let Some(count_os) = std::env::var_os("GIT_CONFIG_COUNT") else {
        return;
    };
    let Ok(count) = count_os.to_string_lossy().parse::<usize>() else {
        return;
    };
    for idx in 0..count {
        let Some(k) = std::env::var_os(format!("GIT_CONFIG_KEY_{idx}")) else {
            continue;
        };
        let v = std::env::var_os(format!("GIT_CONFIG_VALUE_{idx}"))
            .map(|os| BString::from(os.into_vec()));
        if let Some((sec, sub, var)) = parse_key(k.as_bytes()) {
            let mut full = sec.to_vec();
            if let Some(s) = sub {
                full.push(b'.');
                full.extend_from_slice(s.as_slice());
            }
            full.push(b'.');
            full.extend_from_slice(var.as_slice());
            out.push(ConfigEntry {
                scope: "command",
                origin: BString::from(b"command line:".as_slice()),
                raw_key: BString::from(full),
                value: v,
            });
        }
    }
}

fn append_override_entry(ov: &ConfigOverride, out: &mut Vec<ConfigEntry>) {
    if let Some((sec, sub, var)) = parse_key(ov.name().as_ref()) {
        let mut full = sec.to_vec();
        if let Some(s) = sub {
            full.push(b'.');
            full.extend_from_slice(s.as_slice());
        }
        full.push(b'.');
        full.extend_from_slice(var.as_slice());
        out.push(ConfigEntry {
            scope: "command",
            origin: BString::from(b"command line:".as_slice()),
            raw_key: BString::from(full),
            value: Some(BString::from(ov.value().to_vec())),
        });
    }
}
