//! Git-style automatic pager selection and process wiring.

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Write};
use std::os::unix::ffi::OsStrExt as _;
use std::process::{Child, ChildStdin, Command, Stdio};

use anyhow::Context as _;
use git2_core::context::{self, PagerChoice};

use crate::color;

static PAGER_USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Return true after this process has started a pager.
pub(crate) fn was_used() -> bool {
    PAGER_USED.load(std::sync::atomic::Ordering::Relaxed)
}

/// Return true when Git would start a pager for this command.
///
/// `default_page` is true for `diff`, `log`, `show`, and `oplog`; `status`
/// passes false because Git only pages it when `pager.status` is enabled.
pub(crate) fn should_page(command: &str, default_page: bool) -> bool {
    match context::global().pager() {
        PagerChoice::Never => false,
        PagerChoice::Always => true,
        PagerChoice::Default => {
            if !io::stdout().is_terminal() {
                return false;
            }
            match per_command_pager(command) {
                Some(PagerSetting::Disabled) => false,
                Some(PagerSetting::Command(_) | PagerSetting::Enabled) => true,
                None => default_page,
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PagerSetting {
    Disabled,
    Enabled,
    Command(Vec<u8>),
}

fn per_command_pager(command: &str) -> Option<PagerSetting> {
    let value = color::config_bytes_for(&format!("pager.{command}"))?;
    Some(settings_from_value(&value))
}

fn settings_from_value(value: &[u8]) -> PagerSetting {
    match String::from_utf8_lossy(value).trim() {
        "" | "false" | "never" | "no" | "off" | "0" => PagerSetting::Disabled,
        "true" | "always" | "yes" | "on" | "1" => PagerSetting::Enabled,
        _ => PagerSetting::Command(value.to_vec()),
    }
}

/// Pure selection helper shared by the unit test and the process wiring.
fn choose_command(
    _command: &str,
    git_pager: Option<&OsStr>,
    core_pager: Option<&[u8]>,
    pager_env: Option<&OsStr>,
    per_command: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let selected = match per_command.map(settings_from_value) {
        Some(PagerSetting::Disabled) => return None,
        Some(PagerSetting::Command(value)) => value,
        Some(PagerSetting::Enabled) | None => {
            if let Some(value) = git_pager {
                value.as_bytes().to_vec()
            } else if let Some(value) = core_pager {
                value.to_vec()
            } else if let Some(value) = pager_env {
                value.as_bytes().to_vec()
            } else {
                b"less".to_vec()
            }
        }
    };
    let trimmed = trim_bytes(&selected);
    if trimmed.is_empty() || trimmed == b"cat" {
        None
    } else {
        Some(selected)
    }
}

fn trim_bytes(value: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = value.len();
    while start < end && value[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && value[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &value[start..end]
}

/// Start the pager for `command` when Git would, redirecting this process's stdout to it.
pub(crate) fn start(command: &str, default_page: bool) -> anyhow::Result<Option<Pager>> {
    if !should_page(command, default_page) {
        return Ok(None);
    }
    let per_command = per_command_pager(command);
    if per_command == Some(PagerSetting::Disabled) {
        return Ok(None);
    }
    let per_command_value = match per_command {
        Some(PagerSetting::Command(value)) => Some(value),
        _ => None,
    };
    let core_pager = color::config_bytes_for("core.pager");
    let Some(command_value) = choose_command(
        command,
        std::env::var_os("GIT_PAGER").as_deref(),
        core_pager.as_deref(),
        std::env::var_os("PAGER").as_deref(),
        per_command_value.as_deref(),
    ) else {
        return Ok(None);
    };
    let mut pager = Command::new("sh");
    pager.arg("-c").arg(OsStr::from_bytes(&command_value));
    if std::env::var_os("LESS").is_none() {
        pager.env("LESS", "FRX");
    }
    if std::env::var_os("LV").is_none() {
        pager.env("LV", "-c");
    }
    pager
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    let mut child = pager.spawn().with_context(|| {
        format!(
            "could not start pager {:?}",
            String::from_utf8_lossy(&command_value)
        )
    })?;
    let stdin = child.stdin.take().expect("piped pager stdin");
    rustix::stdio::dup2_stdout(&stdin).context("could not redirect output to the pager")?;
    PAGER_USED.store(true, std::sync::atomic::Ordering::Relaxed);
    Ok(Some(Pager {
        child,
        stdin: Some(stdin),
    }))
}

/// A running pager; dropping it closes the pipe and waits for the pager.
pub(crate) struct Pager {
    child: Child,
    stdin: Option<ChildStdin>,
}

impl Drop for Pager {
    fn drop(&mut self) {
        let _ = io::stdout().flush();
        // Replace our stdout with /dev/null so the pager sees EOF without
        // closing a descriptor that Rust's stdlib still owns.
        if let Ok(devnull) = std::fs::File::open("/dev/null") {
            let _ = rustix::stdio::dup2_stdout(&devnull);
        }
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    fn os(value: &str) -> OsString {
        OsString::from(value)
    }

    #[test]
    fn pager_selection_follows_git_order() {
        assert_eq!(
            choose_command(
                "log",
                Some(&os("git-pager")),
                Some(b"core-pager"),
                Some(&os("env-pager")),
                None
            ),
            Some(b"git-pager".to_vec())
        );
        assert_eq!(
            choose_command(
                "log",
                None,
                Some(b"core-pager"),
                Some(&os("env-pager")),
                None
            ),
            Some(b"core-pager".to_vec())
        );
        assert_eq!(
            choose_command("log", None, None, Some(&os("env-pager")), None),
            Some(b"env-pager".to_vec())
        );
        assert_eq!(
            choose_command("log", None, None, None, None),
            Some(b"less".to_vec())
        );
    }

    #[test]
    fn pager_settings_disable_or_override() {
        assert_eq!(settings_from_value(b"false"), PagerSetting::Disabled);
        assert_eq!(settings_from_value(b"true"), PagerSetting::Enabled);
        assert_eq!(
            settings_from_value(b"less -R"),
            PagerSetting::Command(b"less -R".to_vec())
        );
        assert_eq!(
            choose_command("status", None, None, None, Some(b"false")),
            None
        );
        assert_eq!(choose_command("log", None, None, None, Some(b"cat")), None);
        assert_eq!(
            choose_command("log", None, None, None, Some(b"more")),
            Some(b"more".to_vec())
        );
        assert_eq!(choose_command("log", Some(&os("")), None, None, None), None);
        assert_eq!(
            choose_command("log", Some(&os("cat")), None, None, None),
            None
        );
    }
}
