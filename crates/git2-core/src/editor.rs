//! Editor resolution and message-file launching for interactive commands.
//!
//! Resolution follows Git: `GIT_EDITOR`, `core.editor`, `VISUAL` (only on a non-dumb
//! terminal), `EDITOR`, and finally `vi`. The environment is passed explicitly so callers and
//! tests never have to mutate this process's environment.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::process::{Command, Stdio};

use bstr::{BStr, BString, ByteSlice};

use crate::recovery::FileKind;
use crate::repository::LocalRepository;
use crate::{Error, Result};

const DEFAULT_EDITOR: &str = "vi";

/// Environment values that influence editor resolution.
#[derive(Debug, Clone, Default)]
pub struct EditorEnv {
    /// `GIT_EDITOR`.
    pub git_editor: Option<OsString>,
    /// `VISUAL`.
    pub visual: Option<OsString>,
    /// `EDITOR`.
    pub editor: Option<OsString>,
    /// `TERM`; an absent or `dumb` value disables `VISUAL` and the `vi` fallback.
    pub term: Option<OsString>,
}

impl EditorEnv {
    /// Capture the current process environment without mutating it.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            git_editor: std::env::var_os("GIT_EDITOR"),
            visual: std::env::var_os("VISUAL"),
            editor: std::env::var_os("EDITOR"),
            term: std::env::var_os("TERM"),
        }
    }

    fn is_dumb(&self) -> bool {
        self.term.as_deref().is_none_or(|term| term == "dumb")
    }
}

/// Resolve the editor command for `repo`.
///
/// # Errors
///
/// Returns an error when no editor is configured and the terminal is dumb, matching Git's
/// `Terminal is dumb, but EDITOR unset` refusal.
pub fn resolve_editor(repo: &LocalRepository, env: &EditorEnv) -> Result<BString> {
    let config_editor = repo.inner.config_snapshot().string("core.editor");
    resolve_editor_with_config(config_editor.as_deref(), env)
}

/// Resolve an editor from an explicit `core.editor` value and environment.
///
/// This is the testable half of [`resolve_editor`]; it avoids reading any repository or process
/// configuration the caller did not pass in.
///
/// # Errors
///
/// Returns an error when no editor is configured and the terminal is dumb.
pub fn resolve_editor_with_config(
    config_editor: Option<&BStr>,
    env: &EditorEnv,
) -> Result<BString> {
    if let Some(editor) = &env.git_editor {
        return Ok(BString::from(editor.as_bytes()));
    }
    if let Some(editor) = config_editor {
        return Ok(BString::from(editor.as_bytes()));
    }
    if !env.is_dumb()
        && let Some(editor) = &env.visual
    {
        return Ok(BString::from(editor.as_bytes()));
    }
    if let Some(editor) = &env.editor {
        return Ok(BString::from(editor.as_bytes()));
    }
    if env.is_dumb() {
        return Err(Error::UnsupportedRepository(
            "Terminal is dumb, but EDITOR unset".to_owned(),
        ));
    }
    Ok(BString::from(DEFAULT_EDITOR))
}

/// Write `template` to `<git-dir>/<name>` and open it in the resolved editor.
///
/// # Errors
///
/// Returns an error if the message file cannot be written, the editor cannot be started, or the
/// editor exits non-zero.
pub(crate) fn write_and_edit(
    repo: &LocalRepository,
    name: &[u8],
    template: &[u8],
    env: &EditorEnv,
) -> Result<()> {
    repo.meta_root()?.write_entry_atomic(
        name,
        FileKind::Regular,
        template,
        "git2-editor-msg.tmp",
    )?;
    let path = repo.git_dir().join(OsStr::from_bytes(name));
    edit_file_with_env(repo, &path, env)
}

/// Open `path` in the editor resolved from the current process environment.
///
/// # Errors
///
/// Returns an error when editor resolution fails, the editor cannot be started, or it exits
/// non-zero.
pub fn edit_file(repo: &LocalRepository, path: &Path) -> Result<()> {
    edit_file_with_env(repo, path, &EditorEnv::from_process())
}

/// Open `path` in the editor resolved from `env`.
///
/// # Errors
///
/// Returns an error when editor resolution fails, the editor cannot be started, or it exits
/// non-zero.
pub fn edit_file_with_env(repo: &LocalRepository, path: &Path, env: &EditorEnv) -> Result<()> {
    let editor = resolve_editor(repo, env)?;
    launch_editor(editor.as_slice(), path)
}

/// Git treats `:` and `true` as no-op editors; every other value is a command.
pub(crate) fn launch_editor(editor: &[u8], path: &Path) -> Result<()> {
    if editor == b":" || editor == b"true" {
        return Ok(());
    }
    let editor_os = OsStr::from_bytes(editor);
    let mut command = if needs_shell(editor) {
        let mut script = editor.to_vec();
        script.extend_from_slice(b" \"$@\"");
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(OsString::from_vec(script))
            .arg(editor_os)
            .arg(path);
        command
    } else {
        let mut command = Command::new(editor_os);
        command.arg(path);
        command
    };
    let status = command
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map_err(|error| {
            Error::UnsupportedRepository(format!(
                "unable to start editor '{}': {error}",
                BStr::new(editor).to_str_lossy()
            ))
        })?;
    if !status.success() {
        return Err(Error::UnsupportedRepository(format!(
            "There was a problem with the editor '{}'",
            BStr::new(editor).to_str_lossy()
        )));
    }
    Ok(())
}

/// Git runs editor commands through the shell when they contain arguments or shell syntax.
fn needs_shell(editor: &[u8]) -> bool {
    editor.iter().any(|byte| {
        byte.is_ascii_whitespace()
            || matches!(
                byte,
                b'\''
                    | b'"'
                    | b'\\'
                    | b'$'
                    | b'&'
                    | b'|'
                    | b';'
                    | b'<'
                    | b'>'
                    | b'('
                    | b')'
                    | b'*'
                    | b'?'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'~'
                    | b'`'
                    | b'!'
                    | b'#'
            )
    })
}
