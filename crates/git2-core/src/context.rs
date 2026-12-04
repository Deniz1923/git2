//! Process-wide Git invocation context.
//!
//! The CLI installs one context before dispatch so repository discovery and delegated `git`
//! children see the same `-c`, `--git-dir`, and `--work-tree` choices. Library and test users
//! get an empty default, so existing behaviour is unchanged unless a caller opts in.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use bstr::{BStr, BString};

/// Whether the caller asked for paging, left it to config, or disabled it.
///
/// Paging itself is not implemented yet; the context records the choice so later milestones can
/// honour it without changing the command line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PagerChoice {
    /// Follow configuration and terminal detection (the eventual default).
    #[default]
    Default,
    /// `--no-pager`
    Never,
    /// `-p` / `--paginate`
    Always,
}

/// One `-c name=value` override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOverride {
    name: BString,
    value: BString,
}

impl ConfigOverride {
    /// Parse a raw `-c` argument. A missing `=` means `name=true`, matching Git.
    ///
    /// Returns `None` when the name is empty, which Git refuses.
    #[must_use]
    pub fn parse(raw: &[u8]) -> Option<Self> {
        let (name, value) = match raw.iter().position(|byte| *byte == b'=') {
            Some(index) => (&raw[..index], &raw[index + 1..]),
            None => (raw, b"true".as_slice()),
        };
        if name.is_empty() {
            return None;
        }
        Some(Self {
            name: BString::from(name),
            value: BString::from(value),
        })
    }

    /// The configuration key bytes.
    #[must_use]
    pub fn name(&self) -> &BStr {
        BStr::new(self.name.as_slice())
    }

    /// The configuration value bytes.
    #[must_use]
    pub fn value(&self) -> &BStr {
        BStr::new(self.value.as_slice())
    }

    /// Render the canonical `name=value` form used by gix and by child `git -c` arguments.
    #[must_use]
    pub fn as_argument(&self) -> BString {
        let mut rendered = Vec::with_capacity(self.name.len() + 1 + self.value.len());
        rendered.extend_from_slice(self.name.as_slice());
        rendered.push(b'=');
        rendered.extend_from_slice(self.value.as_slice());
        BString::from(rendered)
    }
}

/// Process-wide options that affect repository discovery and delegated commands.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    config_overrides: Vec<ConfigOverride>,
    git_dir: Option<PathBuf>,
    work_tree: Option<PathBuf>,
    pager: PagerChoice,
}

impl Context {
    /// Build a context from already-validated global options.
    #[must_use]
    pub fn new(
        config_overrides: Vec<ConfigOverride>,
        git_dir: Option<PathBuf>,
        work_tree: Option<PathBuf>,
        pager: PagerChoice,
    ) -> Self {
        Self {
            config_overrides,
            git_dir,
            work_tree,
            pager,
        }
    }

    /// All `-c` overrides, in command-line order.
    #[must_use]
    pub fn config_overrides(&self) -> &[ConfigOverride] {
        &self.config_overrides
    }

    /// Return the latest `-c` value for `key`, if the caller supplied one.
    #[must_use]
    pub fn config_override(&self, key: &[u8]) -> Option<&BStr> {
        self.config_overrides
            .iter()
            .rev()
            .find(|entry| entry.name() == key)
            .map(ConfigOverride::value)
    }

    /// The explicit Git directory, if any.
    #[must_use]
    pub fn git_dir(&self) -> Option<&Path> {
        self.git_dir.as_deref()
    }

    /// The explicit working tree, if any.
    #[must_use]
    pub fn work_tree(&self) -> Option<&Path> {
        self.work_tree.as_deref()
    }

    /// The requested pager behaviour (recorded but not yet acted on).
    #[must_use]
    pub fn pager(&self) -> PagerChoice {
        self.pager
    }
}

static CONTEXT: OnceLock<Context> = OnceLock::new();

/// Anchor inherited relative `GIT_DIR`/`GIT_WORK_TREE` values to the parent's current directory.
///
/// Child commands are often spawned from the worktree root while the caller ran elsewhere, so a
/// still-relative inherited value would resolve against the child's directory instead.
pub(crate) fn anchor_inherited_git_environment(cmd: &mut Command) {
    for name in ["GIT_DIR", "GIT_WORK_TREE"] {
        let Some(value) = std::env::var_os(name) else {
            continue;
        };
        if value.is_empty() {
            continue;
        }
        let path = PathBuf::from(&value);
        if path.is_relative()
            && let Ok(cwd) = std::env::current_dir()
        {
            cmd.env(name, cwd.join(path));
        }
    }
}

/// Install the process-wide context. Returns `false` if one was already installed.
pub fn set(context: Context) -> bool {
    CONTEXT.set(context).is_ok()
}

/// Return the process-wide context, defaulting to an empty one for library and test use.
#[must_use]
pub fn global() -> &'static Context {
    CONTEXT.get_or_init(Context::default)
}
