//! CLI color resolution and terminal sizing.

use std::ffi::OsStr;
use std::io::IsTerminal;

use git2_core::color::{ColorWhen, Palette};
use git2_core::repository::{LocalRepository, ReadOnlyRepository, global_config_string};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColorKind {
    Diff,
    Status,
    Branch,
    Interactive,
    Oplog,
}

/// Minimal configuration lookup shared by writable and read-only repository handles.
pub(crate) trait ConfigSource {
    fn config_bytes(&self, key: &str) -> Option<Vec<u8>>;
}

impl ConfigSource for LocalRepository {
    fn config_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.config_string(key)
            .map(|value| value.as_slice().to_vec())
    }
}

impl ConfigSource for ReadOnlyRepository {
    fn config_bytes(&self, key: &str) -> Option<Vec<u8>> {
        self.config_string(key)
            .map(|value| value.as_slice().to_vec())
    }
}

fn config_bytes<R: ConfigSource + ?Sized>(repo: Option<&R>, key: &str) -> Option<Vec<u8>> {
    if let Some(value) = git2_core::context::global().config_override(key.as_bytes()) {
        return Some(value.to_vec());
    }
    if let Some(value) = repo.and_then(|repo| repo.config_bytes(key)) {
        return Some(value);
    }
    global_config_string(key).map(|value| value.as_slice().to_vec())
}

pub(crate) fn config_bytes_for(key: &str) -> Option<Vec<u8>> {
    config_bytes(LocalRepository::discover(".").as_ref().ok(), key)
}

pub(crate) fn stdout_is_tty() -> bool {
    std::io::stdout().is_terminal()
}

fn terminal_is_dumb() -> bool {
    std::env::var_os("TERM").is_some_and(|term| term == OsStr::new("dumb"))
}

fn auto_color() -> bool {
    stdout_is_tty() && !terminal_is_dumb()
}

fn configured_when<R: ConfigSource + ?Sized>(repo: Option<&R>, key: &str) -> Option<ColorWhen> {
    config_bytes(repo, key).and_then(|value| ColorWhen::parse(&value))
}

/// Decide whether a native renderer should emit ANSI color.
pub(crate) fn resolve_color<R: ConfigSource + ?Sized>(
    explicit: Option<ColorWhen>,
    no_color: bool,
    kind: ColorKind,
    repo: Option<&R>,
    word_diff_color: bool,
) -> bool {
    if no_color {
        return false;
    }
    if let Some(choice) = explicit {
        return match choice {
            ColorWhen::Always => true,
            ColorWhen::Never => false,
            ColorWhen::Auto => auto_color(),
        };
    }
    if word_diff_color {
        // `--word-diff=color` implies color even when `color.ui=never`, but an
        // explicit `--no-color` above still wins, matching Git.
        return true;
    }
    let when = match kind {
        ColorKind::Diff => configured_when(repo, "color.diff")
            .or_else(|| configured_when(repo, "color.ui"))
            .unwrap_or(ColorWhen::Auto),
        ColorKind::Status => configured_when(repo, "color.status")
            .or_else(|| configured_when(repo, "color.ui"))
            .unwrap_or(ColorWhen::Auto),
        ColorKind::Branch => configured_when(repo, "color.branch")
            .or_else(|| configured_when(repo, "color.ui"))
            .unwrap_or(ColorWhen::Auto),
        ColorKind::Interactive => configured_when(repo, "color.interactive")
            .or_else(|| configured_when(repo, "color.ui"))
            .unwrap_or(ColorWhen::Auto),
        ColorKind::Oplog => configured_when(repo, "color.ui").unwrap_or(ColorWhen::Auto),
    };
    match when {
        ColorWhen::Always => true,
        ColorWhen::Never => false,
        ColorWhen::Auto => auto_color(),
    }
}

pub(crate) fn palette<R: ConfigSource + ?Sized>(
    repo: Option<&R>,
    enabled: bool,
) -> Option<Palette> {
    enabled.then(|| Palette::from_lookup(|key| config_bytes(repo, key)))
}

/// Git's stat width: `COLUMNS`, then the terminal width, then 80.
pub(crate) fn terminal_width() -> usize {
    if let Some(value) = std::env::var_os("COLUMNS")
        && let Some(text) = value.to_str()
        && let Ok(width) = text.parse::<usize>()
        && width > 0
    {
        return width;
    }
    if let Ok(size) = rustix::termios::tcgetwinsize(rustix::stdio::stdout())
        && size.ws_col > 0
    {
        return usize::from(size.ws_col);
    }
    80
}
