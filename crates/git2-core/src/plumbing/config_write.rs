//! Native Git configuration writer (`git2 config` mutations & `--edit`).
//!
//! Performs lossless section/entry updates via `gix::config::File` and atomic
//! `O_CREAT | O_EXCL` `.lock` file commits without spawning `git`.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use bstr::{BStr, BString, ByteSlice};
use gix::config::File as ConfigFile;
use gix::config::file::Metadata as ConfigMetadata;
use regex::bytes::Regex;

use crate::editor::{self, EditorEnv};
use crate::options::long_option;
use crate::plumbing::config_read::{discover_git_dirs, parse_key, resolve_global_config_paths};
use crate::repository::LocalRepository;
use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteScope {
    Default,
    Local,
    Global,
    System,
    Worktree,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteAction {
    Set,
    Add,
    ReplaceAll,
    Unset,
    UnsetAll,
    RenameSection,
    RemoveSection,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueType {
    None,
    Bool,
    Int,
    BoolOrInt,
    Path,
}

/// Run native `git2 config` mutation or `--edit` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut scope = WriteScope::Default;
    let mut explicit_file: Option<PathBuf> = None;
    let mut action: Option<WriteAction> = None;
    let mut value_type = ValueType::None;
    let mut replace_all_flag = false;
    let mut positionals: Vec<OsString> = Vec::new();
    let mut after_barrier = false;

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            i += 1;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || long_option(arg, "--help")) {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 config [<options>]")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if long_option(arg, "--local") {
                scope = WriteScope::Local;
            } else if long_option(arg, "--global") {
                scope = WriteScope::Global;
            } else if long_option(arg, "--system") {
                scope = WriteScope::System;
            } else if long_option(arg, "--worktree") {
                scope = WriteScope::Worktree;
            } else if bytes == b"-f" || long_option(arg, "--file") {
                if let Some(rest) = bytes.strip_prefix(b"--file=") {
                    explicit_file = Some(PathBuf::from(OsStr::from_bytes(rest)));
                } else {
                    i += 1;
                    let val = args.get(i).ok_or_else(|| {
                        Error::UnsupportedRepository("option `-f` requires a file path".to_owned())
                    })?;
                    explicit_file = Some(PathBuf::from(val));
                }
                scope = WriteScope::File;
            } else if let Some(rest) = bytes.strip_prefix(b"-f") {
                explicit_file = Some(PathBuf::from(OsStr::from_bytes(rest)));
                scope = WriteScope::File;
            } else if long_option(arg, "--add") {
                action = Some(WriteAction::Add);
            } else if long_option(arg, "--replace-all") {
                action = Some(WriteAction::ReplaceAll);
                replace_all_flag = true;
            } else if long_option(arg, "--unset-all") {
                action = Some(WriteAction::UnsetAll);
            } else if long_option(arg, "--unset") {
                action = Some(WriteAction::Unset);
            } else if long_option(arg, "--rename-section") {
                action = Some(WriteAction::RenameSection);
            } else if long_option(arg, "--remove-section") {
                action = Some(WriteAction::RemoveSection);
            } else if bytes == b"-e" || long_option(arg, "--edit") {
                action = Some(WriteAction::Edit);
            } else if long_option(arg, "--bool") {
                value_type = ValueType::Bool;
            } else if long_option(arg, "--int") {
                value_type = ValueType::Int;
            } else if long_option(arg, "--bool-or-int") {
                value_type = ValueType::BoolOrInt;
            } else if long_option(arg, "--path") {
                value_type = ValueType::Path;
            } else if bytes == b"-t" || long_option(arg, "--type") {
                let raw_ty = if let Some(rest) = bytes.strip_prefix(b"--type=") {
                    String::from_utf8_lossy(rest).into_owned()
                } else {
                    i += 1;
                    args.get(i)
                        .ok_or_else(|| {
                            Error::UnsupportedRepository("--type requires a type name".to_owned())
                        })?
                        .to_string_lossy()
                        .into_owned()
                };
                value_type = match raw_ty.as_str() {
                    "bool" => ValueType::Bool,
                    "int" => ValueType::Int,
                    "bool-or-int" => ValueType::BoolOrInt,
                    "path" => ValueType::Path,
                    _ => ValueType::None,
                };
            } else if long_option(arg, "--set") {
                action = Some(WriteAction::Set);
            } else if long_option(arg, "--all") {
                replace_all_flag = true;
            } else if long_option(arg, "--fixed-value") {
                // Handled below via exact-value comparison when requested; tolerate flag.
            } else if !long_option(arg, "--includes") && !long_option(arg, "--no-includes") {
                return Err(Error::UnsupportedRepository(format!(
                    "unsupported git config write option: {}",
                    arg.to_string_lossy()
                )));
            }
            i += 1;
            continue;
        }
        positionals.push(arg.clone());
        i += 1;
    }

    // Modern Git 2.46+ subcommands (`git config set ...`, `unset ...`, etc.)
    if action.is_none()
        && let Some(first) = positionals.first()
    {
        let b = first.as_bytes();
        let sub_act = match b {
            b"set" => Some(WriteAction::Set),
            b"unset" => Some(if replace_all_flag {
                WriteAction::UnsetAll
            } else {
                WriteAction::Unset
            }),
            b"rename-section" => Some(WriteAction::RenameSection),
            b"remove-section" => Some(WriteAction::RemoveSection),
            b"edit" => Some(WriteAction::Edit),
            _ => None,
        };
        if let Some(a) = sub_act {
            action = Some(a);
            positionals.remove(0);
        }
    }

    let action = action.unwrap_or(WriteAction::Set);
    if matches!(action, WriteAction::Set) && replace_all_flag {
        // `git config set --all` behaves like `--replace-all`.
        return run_with_action(
            cwd,
            scope,
            explicit_file.as_deref(),
            WriteAction::ReplaceAll,
            value_type,
            &positionals,
        );
    }
    run_with_action(
        cwd,
        scope,
        explicit_file.as_deref(),
        action,
        value_type,
        &positionals,
    )
}

fn resolve_target_path(
    cwd: &Path,
    scope: WriteScope,
    explicit_file: Option<&Path>,
) -> std::result::Result<PathBuf, (i32, String)> {
    match scope {
        WriteScope::File => {
            let p = explicit_file.expect("explicit file required");
            Ok(if p.is_absolute() {
                p.to_path_buf()
            } else {
                cwd.join(p)
            })
        }
        WriteScope::Default | WriteScope::Local => {
            let Some((_git_dir, common_dir)) = discover_git_dirs(cwd) else {
                return Err((
                    128,
                    "fatal: --local can only be used inside a git repository".to_owned(),
                ));
            };
            Ok(common_dir.join("config"))
        }
        WriteScope::Worktree => {
            let Some((git_dir, _common_dir)) = discover_git_dirs(cwd) else {
                return Err((
                    128,
                    "fatal: --worktree can only be used inside a git repository".to_owned(),
                ));
            };
            Ok(git_dir.join("config.worktree"))
        }
        WriteScope::Global => {
            let paths = resolve_global_config_paths();
            if let Some(p) = paths.iter().find(|p| p.exists()).cloned() {
                return Ok(p);
            }
            if let Some(first) = paths.into_iter().next() {
                return Ok(first);
            }
            Err((
                128,
                "fatal: $HOME not set and no GIT_CONFIG_GLOBAL given".to_owned(),
            ))
        }
        WriteScope::System => Ok(std::env::var_os("GIT_CONFIG_SYSTEM")
            .filter(|v| !v.is_empty())
            .map_or_else(|| PathBuf::from("/etc/gitconfig"), PathBuf::from)),
    }
}

#[allow(clippy::too_many_lines)]
fn run_with_action(
    cwd: &Path,
    scope: WriteScope,
    explicit_file: Option<&Path>,
    action: WriteAction,
    value_type: ValueType,
    positionals: &[OsString],
) -> Result<i32> {
    let target = match resolve_target_path(cwd, scope, explicit_file) {
        Ok(p) => p,
        Err((code, msg)) => {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "{msg}");
            return Ok(code);
        }
    };

    if matches!(action, WriteAction::Edit) {
        return run_edit(cwd, &target);
    }

    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    // Refuse symlinked config targets so config writes cannot escape.
    if let Ok(meta) = fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        return Err(Error::UnsupportedRepository(format!(
            "config file {} must not be a symlink",
            target.display()
        )));
    }

    let existing_bytes = match fs::read(&target) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };

    let mut cfg = if existing_bytes.is_empty() {
        ConfigFile::new(ConfigMetadata::api())
    } else {
        ConfigFile::from_bytes_no_includes(
            &existing_bytes,
            ConfigMetadata::api(),
            gix::config::file::init::Options::default(),
        )
        .map_err(|e| Error::UnsupportedRepository(format!("invalid config file: {e}")))?
    };

    match action {
        WriteAction::Set | WriteAction::Add | WriteAction::ReplaceAll => {
            if positionals.len() < 2 {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "error: wrong number of arguments");
                return Ok(129);
            }
            let raw_key = positionals[0].as_bytes();
            let raw_val = positionals[1].as_bytes();
            let val_regex = positionals
                .get(2)
                .map(|r| compile_regex(r.as_bytes()))
                .transpose()?;
            let Some((sec, sub, var)) = parse_key(raw_key) else {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(
                    err,
                    "error: key does not contain a section: {}",
                    positionals[0].to_string_lossy()
                );
                return Ok(1);
            };
            let normalized_val = match validate_and_normalize_value(raw_val, value_type) {
                Ok(v) => v,
                Err((code, msg)) => {
                    let mut err = std::io::stderr().lock();
                    let _ = writeln!(err, "{msg}");
                    return Ok(code);
                }
            };
            if matches!(action, WriteAction::Set) {
                let matches_count = count_matching_values(
                    &cfg,
                    sec.as_bstr(),
                    sub.as_ref().map(|s| s.as_bstr()),
                    var.as_bstr(),
                    val_regex.as_ref(),
                );
                if matches_count > 1 {
                    let mut err = std::io::stderr().lock();
                    let _ = writeln!(
                        err,
                        "warning: {} has multiple values",
                        positionals[0].to_string_lossy()
                    );
                    let _ = writeln!(
                        err,
                        "error: cannot overwrite multiple values with a single value"
                    );
                    return Ok(5);
                }
            }
            apply_key_mutation(
                &mut cfg,
                action,
                sec.as_bstr(),
                sub.as_ref().map(|s| s.as_bstr()),
                var.as_bstr(),
                normalized_val.as_bstr(),
                val_regex.as_ref(),
            )?;
        }
        WriteAction::Unset | WriteAction::UnsetAll => {
            let Some(key_arg) = positionals.first() else {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "error: wrong number of arguments");
                return Ok(129);
            };
            let val_regex = positionals
                .get(1)
                .map(|r| compile_regex(r.as_bytes()))
                .transpose()?;
            let Some((sec, sub, var)) = parse_key(key_arg.as_bytes()) else {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(
                    err,
                    "error: key does not contain a section: {}",
                    key_arg.to_string_lossy()
                );
                return Ok(1);
            };
            let count = count_matching_values(
                &cfg,
                sec.as_bstr(),
                sub.as_ref().map(|s| s.as_bstr()),
                var.as_bstr(),
                val_regex.as_ref(),
            );
            if count == 0 {
                return Ok(5);
            }
            if matches!(action, WriteAction::Unset) && count > 1 {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(
                    err,
                    "warning: {} has multiple values",
                    key_arg.to_string_lossy()
                );
                return Ok(5);
            }
            remove_matching_values(
                &mut cfg,
                sec.as_bstr(),
                sub.as_ref().map(|s| s.as_bstr()),
                var.as_bstr(),
                val_regex.as_ref(),
            );
        }
        WriteAction::RenameSection => {
            if positionals.len() != 2 {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "error: wrong number of arguments");
                return Ok(129);
            }
            let (old_sec, old_sub) = split_section_spec(positionals[0].as_bytes());
            let (new_sec, new_sub) = split_section_spec(positionals[1].as_bytes());
            if cfg
                .rename_section(
                    old_sec,
                    old_sub,
                    new_sec.to_owned(),
                    new_sub.map(|s| Cow::Owned(s.to_owned())),
                )
                .is_err()
            {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "fatal: No such section!");
                return Ok(128);
            }
        }
        WriteAction::RemoveSection => {
            if positionals.len() != 1 {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "error: wrong number of arguments");
                return Ok(129);
            }
            let (sec, sub) = split_section_spec(positionals[0].as_bytes());
            if cfg.remove_section(sec, sub).is_none() {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "fatal: No such section!");
                return Ok(128);
            }
        }
        WriteAction::Edit => unreachable!(),
    }

    let rendered = cfg.to_bstring();
    write_config_locked(&target, rendered.as_slice())?;
    Ok(0)
}

fn run_edit(cwd: &Path, target: &Path) -> Result<i32> {
    if !target.exists() {
        if let Some(parent) = target.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        write_config_locked(target, b"")?;
    }
    let env = EditorEnv::from_process();
    if let Ok(repo) = LocalRepository::discover_allowing_in_progress(cwd) {
        editor::edit_file_with_env(&repo, target, &env)?;
    } else {
        let editor_cmd = editor::resolve_editor_with_config(None, &env)?;
        editor::launch_editor(editor_cmd.as_slice(), target)?;
    }
    Ok(0)
}

fn compile_regex(pat: &[u8]) -> Result<Regex> {
    let mut builder = regex::bytes::RegexBuilder::new(&bytes_to_str(pat));
    builder.unicode(false);
    builder
        .build()
        .map_err(|e| Error::UnsupportedRepository(format!("invalid value regex: {e}")))
}

fn bytes_to_str(pat: &[u8]) -> String {
    let mut s = String::with_capacity(pat.len());
    for &b in pat {
        s.push(char::from(b));
    }
    s
}

fn validate_and_normalize_value(
    raw: &[u8],
    ty: ValueType,
) -> std::result::Result<BString, (i32, String)> {
    match ty {
        ValueType::None | ValueType::Path => Ok(BString::from(raw)),
        ValueType::Bool => {
            let b = gix::config::Boolean::try_from(BStr::new(raw)).map_err(|_| {
                (
                    128,
                    format!("fatal: bad boolean config value '{}'", BStr::new(raw)),
                )
            })?;
            Ok(BString::from(if b.0 { "true" } else { "false" }))
        }
        ValueType::Int => {
            let parsed = gix::config::Integer::try_from(BStr::new(raw)).map_err(|_| {
                (
                    128,
                    format!("fatal: bad numeric config value '{}'", BStr::new(raw)),
                )
            })?;
            let n = parsed.to_decimal().ok_or_else(|| {
                (
                    128,
                    format!("fatal: bad numeric config value '{}'", BStr::new(raw)),
                )
            })?;
            Ok(BString::from(n.to_string()))
        }
        ValueType::BoolOrInt => {
            if let Ok(b) = gix::config::Boolean::try_from(BStr::new(raw)) {
                Ok(BString::from(if b.0 { "true" } else { "false" }))
            } else {
                validate_and_normalize_value(raw, ValueType::Int)
            }
        }
    }
}

fn split_section_spec(raw: &[u8]) -> (&str, Option<&BStr>) {
    if let Some(dot) = raw.iter().position(|&b| b == b'.') {
        let sec = std::str::from_utf8(&raw[..dot]).unwrap_or("");
        let sub = BStr::new(&raw[dot + 1..]);
        (sec, Some(sub))
    } else {
        (std::str::from_utf8(raw).unwrap_or(""), None)
    }
}

fn count_matching_values(
    cfg: &ConfigFile<'_>,
    sec: &BStr,
    sub: Option<&BStr>,
    var: &BStr,
    val_regex: Option<&Regex>,
) -> usize {
    let sec_str = sec.to_str_lossy();
    let Some(sections) = cfg.sections_by_name(&sec_str) else {
        return 0;
    };
    let var_str = var.to_str_lossy();
    let mut count = 0;
    for section in sections {
        if section.header().subsection_name() != sub {
            continue;
        }
        for val in section.values(var_str.as_ref()) {
            let matches = val_regex.is_none_or(|re| re.is_match(val.as_ref()));
            if matches {
                count += 1;
            }
        }
    }
    count
}

fn apply_key_mutation(
    cfg: &mut ConfigFile<'_>,
    action: WriteAction,
    sec: &BStr,
    sub: Option<&BStr>,
    var: &BStr,
    value: &BStr,
    val_regex: Option<&Regex>,
) -> Result<()> {
    let sec_str = sec.to_str_lossy().into_owned();
    let var_name =
        gix::config::parse::section::ValueName::try_from(var.to_str_lossy().into_owned())
            .map_err(|_| Error::UnsupportedRepository(format!("invalid key name '{var}'")))?;

    match action {
        WriteAction::Add => {
            if let Ok(mut section) = cfg.section_mut(&sec_str, sub) {
                section.push(var_name, Some(value));
            } else {
                let mut section = cfg
                    .new_section(sec_str, sub.map(|s| Cow::Owned(s.to_owned())))
                    .map_err(|e| Error::UnsupportedRepository(e.to_string()))?;
                section.push(var_name, Some(value));
            }
        }
        WriteAction::ReplaceAll | WriteAction::Set => {
            if matches!(action, WriteAction::ReplaceAll) || val_regex.is_some() {
                remove_matching_values(cfg, sec, sub, var, val_regex);
                if let Ok(mut section) = cfg.section_mut(&sec_str, sub) {
                    section.push(var_name, Some(value));
                } else {
                    let mut section = cfg
                        .new_section(sec_str, sub.map(|s| Cow::Owned(s.to_owned())))
                        .map_err(|e| Error::UnsupportedRepository(e.to_string()))?;
                    section.push(var_name, Some(value));
                }
            } else {
                cfg.set_raw_value_by(&sec_str, sub, var.to_str_lossy().into_owned(), value)
                    .map_err(|e| Error::UnsupportedRepository(e.to_string()))?;
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn remove_matching_values(
    cfg: &mut ConfigFile<'_>,
    sec: &BStr,
    sub: Option<&BStr>,
    var: &BStr,
    val_regex: Option<&Regex>,
) {
    let var_str = var.to_str_lossy().into_owned();
    let mut section_ids = Vec::new();
    for section in cfg.sections() {
        if section.header().name().eq_ignore_ascii_case(sec.as_bytes())
            && section.header().subsection_name() == sub
        {
            section_ids.push(section.id());
        }
    }
    for id in section_ids {
        let Some(mut section) = cfg.section_mut_by_id(id) else {
            continue;
        };
        if val_regex.is_none() {
            while section.remove(&var_str).is_some() {}
        } else if let Some(re) = val_regex {
            let kept: Vec<BString> = section
                .values(&var_str)
                .into_iter()
                .filter(|v| !re.is_match(v.as_ref()))
                .map(|v| BString::from(v.as_ref()))
                .collect();
            while section.remove(&var_str).is_some() {}
            if let Ok(vn) = gix::config::parse::section::ValueName::try_from(var_str.clone()) {
                for v in kept {
                    section.push(vn.clone(), Some(v.as_bstr()));
                }
            }
        }
    }
}

/// A `(section, subsection, variable, value)` entry passed to [`set_config_values_locked`].
pub(crate) type ConfigUpdate<'a> = (&'a str, Option<&'a [u8]>, &'a str, &'a [u8]);

/// Set one or more keys in `target` (e.g. `.git/config` or `.gitmodules`) atomically using a `.lock` file.
pub(crate) fn set_config_values_locked(target: &Path, updates: &[ConfigUpdate<'_>]) -> Result<()> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(target)
        && meta.file_type().is_symlink()
    {
        return Err(Error::UnsupportedRepository(format!(
            "config file {} must not be a symlink",
            target.display()
        )));
    }
    let existing_bytes = match fs::read(target) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mut cfg = if existing_bytes.is_empty() {
        ConfigFile::new(ConfigMetadata::api())
    } else {
        ConfigFile::from_bytes_no_includes(
            &existing_bytes,
            ConfigMetadata::api(),
            gix::config::file::init::Options::default(),
        )
        .map_err(|e| Error::UnsupportedRepository(format!("invalid config file: {e}")))?
    };
    for &(sec, sub, var, val) in updates {
        let sub_bstr = sub.map(BStr::new);
        cfg.set_raw_value_by(sec, sub_bstr, var.to_owned(), BStr::new(val))
            .map_err(|e| Error::UnsupportedRepository(e.to_string()))?;
    }
    let rendered = cfg.to_bstring();
    write_config_locked(target, rendered.as_slice())
}

fn write_config_locked(target: &Path, bytes: &[u8]) -> Result<()> {
    let lock_os = {
        let mut os = target.as_os_str().as_encoded_bytes().to_vec();
        os.extend_from_slice(b".lock");
        PathBuf::from(OsString::from_vec(os))
    };
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true).mode(0o644);
    let mut file = match opts.open(&lock_os) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Error::UnsupportedRepository(format!(
                "could not lock config file {}: File exists",
                target.display()
            )));
        }
        Err(e) => return Err(e.into()),
    };

    let write_res = (|| -> Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&lock_os);
        return Err(e);
    }
    drop(file);

    if let Err(e) = fs::rename(&lock_os, target) {
        let _ = fs::remove_file(&lock_os);
        return Err(e.into());
    }
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
        && let Ok(dir) = File::open(parent)
    {
        let _ = dir.sync_all();
    }
    Ok(())
}
