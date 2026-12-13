//! Command-line argument definitions and parsers for `git2`.

use std::ffi::OsString;
use std::path::PathBuf;
use std::str::FromStr;

use clap::{Args, Parser, Subcommand};
use git2_core::object::GitOid;

#[cfg(unix)]
#[derive(Clone, Copy)]
pub(crate) struct HookCliFlags {
    pub(crate) run_hooks: bool,
    pub(crate) no_verify: bool,
}

#[cfg(unix)]
#[derive(Clone, Copy, Default, Args)]
pub(crate) struct FilterCliFlags {
    /// Allow repository-local external clean/smudge/process filters for this command.
    #[arg(long = "run-filters", global = true, conflicts_with = "no_filters")]
    pub(crate) run_filters: bool,

    /// Disable external clean/smudge/process filters (skips optional, refuses required).
    #[arg(long = "no-filters", global = true, conflicts_with = "run_filters")]
    pub(crate) no_filters: bool,
}

#[cfg(unix)]
impl FilterCliFlags {
    pub(crate) const fn policy_override(self) -> Option<git2_core::filter::FilterPolicy> {
        if self.run_filters {
            Some(git2_core::filter::FilterPolicy::AllowAll)
        } else if self.no_filters {
            Some(git2_core::filter::FilterPolicy::DenyAll)
        } else {
            None
        }
    }
}

/// A learning-first Git-compatible client with local recovery.
#[derive(Parser)]
#[command(name = "git2", version, about)]
pub(crate) struct Cli {
    /// Run as if git2 was started in `<path>` (as `-C <path>`); may be repeated (each relative to the previous).
    #[arg(short = 'C', value_name = "PATH", allow_hyphen_values = true)]
    pub(crate) change_directory: Vec<OsString>,

    /// Set a configuration value (`name=value`, or `name` meaning `name=true`).
    #[arg(short = 'c', value_name = "NAME=VALUE", allow_hyphen_values = true)]
    pub(crate) config: Vec<OsString>,

    /// Use this Git directory instead of discovering one.
    #[arg(long = "git-dir", value_name = "PATH")]
    pub(crate) git_dir: Option<PathBuf>,

    /// Use this working tree instead of the one inferred from the repository.
    #[arg(long = "work-tree", value_name = "PATH")]
    pub(crate) work_tree: Option<PathBuf>,

    /// Do not pipe output into a pager.
    #[arg(long = "no-pager", conflicts_with = "paginate")]
    pub(crate) no_pager: bool,

    /// Pipe output into a pager even when the command would not page by default.
    #[arg(short = 'p', long = "paginate", conflicts_with = "no_pager")]
    pub(crate) paginate: bool,

    #[command(subcommand)]
    pub(crate) command: Command,
}

/// Similarity threshold accepted by `git2 status -M` / `--find-renames`.
///
/// The value is a fraction in `0.0..=1.0`, parsed exactly like Git's
/// `parse_rename_score`: digits form `num / 10^digits` (so `-M9` is `0.9` and
/// `-M100` is `0.1`), a `.` restarts the fraction, and `%` sets the scale to
/// `100` (`100%` therefore requires an exact rename).
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct RenameThreshold(pub(crate) f32);

#[cfg(unix)]
impl FromStr for RenameThreshold {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // Direct port of Git's `parse_rename_score` in diff.c.
        let bytes = value.as_bytes();
        let mut num: u64 = 0;
        let mut scale: u64 = 1;
        let mut dot = false;
        let mut index = 0;
        while index < bytes.len() {
            let byte = bytes[index];
            if !dot && byte == b'.' {
                scale = 1;
                dot = true;
            } else if byte == b'%' {
                scale = if dot { scale * 100 } else { 100 };
                index += 1;
                break;
            } else if byte.is_ascii_digit() {
                if scale < 100_000 {
                    scale *= 10;
                    num = num * 10 + u64::from(byte - b'0');
                }
            } else {
                break;
            }
            index += 1;
        }
        if index != bytes.len() {
            return Err(format!(
                "invalid rename similarity '{value}'; expected a percentage"
            ));
        }
        // Git's internal score is `num >= scale ? MAX_SCORE : num * MAX_SCORE / scale`.
        // Permille keeps sub-percent thresholds exact and converts losslessly to f32.
        let permille = if num >= scale {
            1000_u16
        } else {
            u16::try_from(num * 1000 / scale).expect("num < scale bounds the quotient")
        };
        // Git treats a parsed score of zero as "unset" and falls back to its
        // 50% default, so `-M0` and `-M0%` behave like a bare `-M`.
        let permille = if permille == 0 { 500 } else { permille };
        Ok(Self(f32::from(permille) / 1000.0))
    }
}

/// Options for the rich `git2 log` command.
#[cfg(unix)]
#[allow(clippy::struct_excessive_bools)] // Each field mirrors an independent Git CLI flag.
#[derive(Args)]
pub(crate) struct LogArgs {
    /// Limit the number of commits shown.
    #[arg(short = 'n', long = "max-count", value_name = "N")]
    pub(crate) max_count: Option<usize>,

    /// Skip this many selected commits before showing output.
    #[arg(long, value_name = "N")]
    pub(crate) skip: Option<usize>,

    /// Include all refs under refs/ plus HEAD.
    #[arg(long)]
    pub(crate) all: bool,

    /// Include local branches.
    #[arg(long)]
    pub(crate) branches: bool,

    /// Include tags.
    #[arg(long)]
    pub(crate) tags: bool,

    /// Include remote-tracking branches.
    #[arg(long)]
    pub(crate) remotes: bool,

    /// One line per commit.
    #[arg(long)]
    pub(crate) oneline: bool,

    /// Show abbreviated commit IDs.
    #[arg(long = "abbrev-commit")]
    pub(crate) abbrev_commit: bool,

    /// Show full commit IDs on the oneline header.
    #[arg(long = "no-abbrev-commit", conflicts_with = "abbrev_commit")]
    pub(crate) no_abbrev_commit: bool,

    /// Abbreviation width for abbreviated IDs.
    #[arg(long, value_name = "N")]
    pub(crate) abbrev: Option<usize>,

    /// Decorate commits with ref names (short, full, auto, or no).
    #[arg(
        long,
        value_name = "WHEN",
        num_args = 0..=1,
        default_missing_value = "short",
        conflicts_with = "no_decorate"
    )]
    pub(crate) decorate: Option<String>,

    /// Do not decorate commits with ref names.
    #[arg(long = "no-decorate")]
    pub(crate) no_decorate: bool,

    /// Draw an ASCII history graph.
    #[arg(long)]
    pub(crate) graph: bool,

    /// Show a diffstat.
    #[arg(long)]
    pub(crate) stat: bool,

    /// Show unified patches.
    #[arg(short = 'p', short_alias = 'u', long = "patch")]
    pub(crate) patch: bool,

    /// Show changed path names.
    #[arg(long = "name-only")]
    pub(crate) name_only: bool,

    /// Show changed path names with status letters.
    #[arg(long = "name-status")]
    pub(crate) name_status: bool,

    /// Show added and deleted line counts per file.
    #[arg(long)]
    pub(crate) numstat: bool,

    /// Show raw mode and object ID records.
    #[arg(long)]
    pub(crate) raw: bool,

    /// Detect renames with an optional similarity threshold (default 50%).
    #[arg(
        short = 'M',
        long = "find-renames",
        num_args = 0..=1,
        default_missing_value = "50",
        value_name = "n"
    )]
    pub(crate) find_renames: Option<RenameThreshold>,

    /// Detect copies with an optional similarity threshold (default 50%).
    #[arg(
        short = 'C',
        long = "find-copies",
        num_args = 0..=1,
        default_missing_value = "50",
        value_name = "n"
    )]
    pub(crate) find_copies: Option<RenameThreshold>,

    /// Search every source file for copies, not only modified or deleted files.
    #[arg(long)]
    pub(crate) find_copies_harder: bool,

    /// Disable rename and copy detection.
    #[arg(long = "no-renames")]
    pub(crate) no_renames: bool,

    /// Limit history to authors matching this regular expression.
    #[arg(long, value_name = "PATTERN")]
    pub(crate) author: Vec<String>,

    /// Limit history to committers matching this regular expression.
    #[arg(long, value_name = "PATTERN")]
    pub(crate) committer: Vec<String>,

    /// Limit history to commit messages matching this regular expression.
    #[arg(long, value_name = "PATTERN")]
    pub(crate) grep: Vec<String>,

    /// Require every grep/author/committer pattern to match.
    #[arg(long = "all-match")]
    pub(crate) all_match: bool,

    /// Match regexes case-insensitively.
    #[arg(short = 'i', long = "regexp-ignore-case")]
    pub(crate) ignore_case: bool,

    /// Show commits newer than this date.
    #[arg(long, visible_alias = "after", value_name = "DATE")]
    pub(crate) since: Option<String>,

    /// Show commits older than this date.
    #[arg(long, visible_alias = "before", value_name = "DATE")]
    pub(crate) until: Option<String>,

    /// Follow only first parents.
    #[arg(long = "first-parent")]
    pub(crate) first_parent: bool,

    /// Show only merge commits.
    #[arg(long, conflicts_with = "no_merges")]
    pub(crate) merges: bool,

    /// Skip merge commits.
    #[arg(long = "no-merges")]
    pub(crate) no_merges: bool,

    /// Reverse the final output order.
    #[arg(long)]
    pub(crate) reverse: bool,

    /// Show no parent before all of its children.
    #[arg(long = "topo-order")]
    pub(crate) topo_order: bool,

    /// Show commits in commit-date order with children before parents.
    #[arg(long = "date-order")]
    pub(crate) date_order: bool,

    /// Use the given pretty format (oneline, short, medium, full, fuller, raw, format:...).
    #[arg(
        long,
        value_name = "FORMAT",
        num_args = 0..=1,
        default_missing_value = "medium"
    )]
    pub(crate) pretty: Option<String>,

    /// Use the given pretty format (same values as --pretty).
    #[arg(long, value_name = "FORMAT")]
    pub(crate) format: Option<String>,

    /// Date format (default, iso, iso-strict, relative, short, raw, unix).
    #[arg(long, value_name = "FORMAT")]
    pub(crate) date: Option<String>,

    /// Keep every parent instead of simplifying TREESAME merges.
    #[arg(long = "full-history")]
    pub(crate) full_history: bool,

    /// Walk reflog entries instead of commit parents.
    #[arg(short = 'g', long = "walk-reflogs")]
    pub(crate) walk_reflogs: bool,

    /// Limit to reflog messages matching this regular expression.
    #[arg(long = "grep-reflog", value_name = "PATTERN")]
    pub(crate) grep_reflog: Vec<String>,

    /// Revisions, ranges, or pathspecs; disambiguation applies without an explicit --.
    #[arg(value_name = "ARG")]
    pub(crate) args: Vec<OsString>,

    /// Git pathspecs relative to the current directory (after --).
    #[arg(last = true, value_name = "PATHSPEC")]
    pub(crate) paths: Vec<OsString>,

    /// Color output (`always`, `never`, or `auto`).
    #[arg(
        long,
        value_name = "WHEN",
        num_args = 0..=1,
        default_missing_value = "always",
        require_equals = true,
        conflicts_with = "no_color"
    )]
    pub(crate) color: Option<git2_core::color::ColorWhen>,

    /// Disable colored output.
    #[arg(long = "no-color")]
    pub(crate) no_color: bool,
}

/// Word-diff rendering mode accepted by `--word-diff`.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum WordDiffArg {
    Plain,
    Porcelain,
    Color,
    None,
}

#[cfg(unix)]
impl FromStr for WordDiffArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "plain" => Ok(Self::Plain),
            "porcelain" => Ok(Self::Porcelain),
            "none" => Ok(Self::None),
            "color" => Ok(Self::Color),
            other => Err(format!(
                "invalid word-diff mode {other:?}; expected plain, porcelain, color, or none"
            )),
        }
    }
}

/// Submodule rendering mode accepted by `--submodule`.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum SubmoduleArg {
    Short,
    Log,
    Diff,
}

#[cfg(unix)]
impl FromStr for SubmoduleArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "short" => Ok(Self::Short),
            "log" => Ok(Self::Log),
            "diff" => Ok(Self::Diff),
            other => Err(format!(
                "invalid submodule format {other:?}; expected short, log, or diff"
            )),
        }
    }
}

#[cfg(unix)]
impl From<SubmoduleArg> for git2_core::diff::SubmoduleMode {
    fn from(value: SubmoduleArg) -> Self {
        match value {
            SubmoduleArg::Short => Self::Short,
            SubmoduleArg::Log => Self::Log,
            SubmoduleArg::Diff => Self::Diff,
        }
    }
}

/// Line diff algorithm accepted by `--diff-algorithm`.
#[cfg(unix)]
#[derive(Debug, Clone, Copy)]
pub(crate) enum DiffAlgorithmArg {
    Myers,
    Minimal,
    Histogram,
}

#[cfg(unix)]
impl FromStr for DiffAlgorithmArg {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "myers" | "default" => Ok(Self::Myers),
            "minimal" => Ok(Self::Minimal),
            "histogram" => Ok(Self::Histogram),
            "patience" => Err(
                "--diff-algorithm=patience is not supported by the bundled diff engine".to_owned(),
            ),
            other => Err(format!(
                "invalid diff algorithm {other:?}; expected myers, minimal, or histogram"
            )),
        }
    }
}

/// Shared `diff`/`show` formatting and rename-detection flags.
#[cfg(unix)]
#[allow(clippy::struct_excessive_bools)]
#[derive(Args, Debug, Clone)]
pub(crate) struct DiffCliArgs {
    /// Show a compact diffstat instead of the full patch.
    #[arg(
        long,
        num_args = 0..=1,
        default_missing_value = "0",
        require_equals = true,
        value_name = "WIDTH"
    )]
    pub(crate) stat: Option<usize>,

    /// Show only changed path names.
    #[arg(long)]
    pub(crate) name_only: bool,

    /// Show a status letter and path for each change.
    #[arg(long)]
    pub(crate) name_status: bool,

    /// Show added and deleted line counts per file.
    #[arg(long)]
    pub(crate) numstat: bool,

    /// Show raw mode and object ID records.
    #[arg(long)]
    pub(crate) raw: bool,

    /// Show only the one-line diffstat summary.
    #[arg(long)]
    pub(crate) shortstat: bool,

    /// Show create, delete, mode-change, rename, and copy summaries.
    #[arg(long)]
    pub(crate) summary: bool,

    /// Detect renames with an optional similarity threshold (default 50%).
    #[arg(
        short = 'M',
        long = "find-renames",
        num_args = 0..=1,
        default_missing_value = "50",
        value_name = "n"
    )]
    pub(crate) find_renames: Option<RenameThreshold>,

    /// Detect copies with an optional similarity threshold (default 50%).
    #[arg(
        short = 'C',
        long = "find-copies",
        num_args = 0..=1,
        default_missing_value = "50",
        value_name = "n"
    )]
    pub(crate) find_copies: Option<RenameThreshold>,

    /// Search every source file for copies, not only modified or deleted files.
    #[arg(long)]
    pub(crate) find_copies_harder: bool,

    /// Disable rename and copy detection.
    #[arg(long = "no-renames")]
    pub(crate) no_renames: bool,

    /// Number of context lines in unified hunks.
    #[arg(short = 'U', long = "unified", value_name = "n")]
    pub(crate) unified: Option<usize>,

    /// Render word-level changes (`plain`, `porcelain`, or `none`).
    #[arg(
        long = "word-diff",
        num_args = 0..=1,
        default_missing_value = "plain",
        require_equals = true,
        value_name = "MODE"
    )]
    pub(crate) word_diff: Option<WordDiffArg>,

    /// Regex defining words for `--word-diff`.
    #[arg(long = "word-diff-regex", value_name = "RE")]
    pub(crate) word_diff_regex: Option<String>,

    /// Use the minimal Myers diff algorithm.
    #[arg(long, conflicts_with_all = ["histogram", "diff_algorithm"])]
    pub(crate) minimal: bool,

    /// Use the patience diff algorithm (unsupported by the bundled engine).
    #[arg(long, conflicts_with_all = ["minimal", "histogram", "diff_algorithm"])]
    pub(crate) patience: bool,

    /// Use the histogram diff algorithm.
    #[arg(long, conflicts_with_all = ["minimal", "diff_algorithm"])]
    pub(crate) histogram: bool,

    /// Select the line diff algorithm (`myers`, `minimal`, or `histogram`).
    #[arg(long = "diff-algorithm", value_name = "ALGORITHM", conflicts_with_all = ["minimal", "histogram"])]
    pub(crate) diff_algorithm: Option<DiffAlgorithmArg>,

    /// Render submodule changes (`short`, `log`, or refuse `diff`).
    #[arg(
        long = "submodule",
        num_args = 0..=1,
        default_missing_value = "short",
        require_equals = true,
        value_name = "MODE"
    )]
    pub(crate) submodule: Option<SubmoduleArg>,

    /// Suppress patch and stat output (`-s`).
    #[arg(short = 's', long = "no-patch")]
    pub(crate) no_patch: bool,

    /// Color output (`always`, `never`, or `auto`).
    #[arg(
        long,
        value_name = "WHEN",
        num_args = 0..=1,
        default_missing_value = "always",
        require_equals = true,
        conflicts_with = "no_color"
    )]
    pub(crate) color: Option<git2_core::color::ColorWhen>,

    /// Disable colored output.
    #[arg(long = "no-color")]
    pub(crate) no_color: bool,
}

#[cfg(unix)]
impl DiffCliArgs {
    pub(crate) fn has_format(&self) -> bool {
        self.stat.is_some()
            || self.name_only
            || self.name_status
            || self.numstat
            || self.raw
            || self.shortstat
            || self.summary
            || self.no_patch
    }

    pub(crate) fn explicit_renames(&self) -> Option<git2_core::diff::RewriteMode> {
        use git2_core::diff::RewriteMode;
        if self.no_renames {
            Some(RewriteMode::Off)
        } else if self.find_copies_harder {
            Some(RewriteMode::CopiesHarder)
        } else if self.find_copies.is_some() {
            Some(RewriteMode::Copies)
        } else if self.find_renames.is_some() {
            Some(RewriteMode::Renames)
        } else {
            None
        }
    }

    pub(crate) fn apply<'a>(
        &'a self,
        options: &mut git2_core::diff::DiffOptions<'a>,
    ) -> Result<(), String> {
        use git2_core::diff::{DiffAlgorithm, DiffFormat, WordDiffMode};
        options.stat = self.stat.is_some();
        options.stat_width = self.stat.unwrap_or(0);
        options.format = if self.raw {
            DiffFormat::Raw
        } else if self.name_status {
            DiffFormat::NameStatus
        } else if self.name_only {
            DiffFormat::NameOnly
        } else if self.numstat {
            DiffFormat::Numstat
        } else {
            DiffFormat::Patch
        };
        options.patch = !self.has_format();
        options.summary = self.summary;
        options.shortstat = self.shortstat;
        if let Some(unified) = self.unified {
            options.unified = unified;
        }
        if let Some(mode) = self.explicit_renames() {
            options.renames = mode;
        }
        options.rename_threshold = self.find_renames.map(|value| value.0);
        options.copy_threshold = self
            .find_copies
            .map(|value| value.0)
            .or(options.rename_threshold);
        options.word_diff = match self.word_diff {
            Some(WordDiffArg::Plain) => WordDiffMode::Plain,
            Some(WordDiffArg::Porcelain) => WordDiffMode::Porcelain,
            Some(WordDiffArg::Color) => WordDiffMode::Color,
            None if self.word_diff_regex.is_some() => WordDiffMode::Plain,
            Some(WordDiffArg::None) | None => WordDiffMode::None,
        };
        options.word_diff_regex = self.word_diff_regex.as_deref();
        options.submodule = self.submodule.map(Into::into);
        if self.patience {
            return Err(
                "--patience is not supported by the bundled diff engine; use --histogram or --minimal"
                    .to_owned(),
            );
        }
        options.algorithm = if self.minimal {
            DiffAlgorithm::Minimal
        } else if self.histogram {
            DiffAlgorithm::Histogram
        } else {
            match self.diff_algorithm {
                Some(DiffAlgorithmArg::Minimal) => DiffAlgorithm::Minimal,
                Some(DiffAlgorithmArg::Histogram) => DiffAlgorithm::Histogram,
                Some(DiffAlgorithmArg::Myers) | None => DiffAlgorithm::Myers,
            }
        };
        Ok(())
    }
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum Command {
    /// Capture a recovery baseline for an existing supported Git repository.
    #[cfg(unix)]
    Adopt {
        /// Refuse eligible files larger than this many MiB.
        #[arg(long, default_value_t = 100)]
        max_file_mib: u64,
    },

    /// Create a repository and adopt it into local `.git/git2/` recovery storage.
    #[cfg(unix)]
    Init(InitArgs),

    /// Save an explicit checkpoint of an adopted repository, or manage checkpoint tags.
    #[cfg(unix)]
    Checkpoint(CheckpointArgs),

    /// Stage CWD-relative Git pathspecs (including deletions) or `--all` into the index.
    #[cfg(unix)]
    Add {
        /// Stage all non-ignored and tracked changes, including deletions, across the repository.
        #[arg(short = 'A', long, conflicts_with_all = ["paths", "patch"])]
        all: bool,

        /// Interactively select hunks to stage (line-based; j/k navigation is not implemented).
        #[arg(short = 'p', long)]
        patch: bool,

        #[command(flatten)]
        filters: FilterCliFlags,

        /// Git pathspecs relative to the current directory (use `--` for leading `-`).
        #[arg(value_name = "PATHSPEC")]
        paths: Vec<OsString>,
    },

    /// Remove tracked files from the index and worktree (journaled and undoable).
    #[cfg(unix)]
    Rm {
        /// Allow removing directories' tracked contents recursively.
        #[arg(short = 'r')]
        recursive: bool,

        /// Override the up-to-date safety checks.
        #[arg(short = 'f', long)]
        force: bool,

        /// Remove only from the index; leave worktree files untouched.
        #[arg(long)]
        cached: bool,

        /// Show what would be removed without changing anything.
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Suppress the `rm '<path>'` output.
        #[arg(short = 'q', long)]
        quiet: bool,

        /// Succeed even when a pathspec matches no tracked path.
        #[arg(long)]
        ignore_unmatch: bool,

        #[command(flatten)]
        filters: FilterCliFlags,

        /// Git pathspecs relative to the current directory (use `--` for leading `-`).
        #[arg(value_name = "PATHSPEC")]
        paths: Vec<OsString>,
    },

    /// Remove captured non-ignored untracked files (dry run unless `-f` is given).
    #[cfg(unix)]
    Clean {
        /// Preview removals without touching the worktree (implied without `-f`).
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Actually remove the in-scope untracked entries.
        #[arg(short = 'f', long)]
        force: bool,

        /// Include wholly-untracked directories recursively.
        #[arg(short = 'd')]
        dirs: bool,

        /// Git pathspecs relative to the current directory (use `--` for leading `-`).
        #[arg(value_name = "PATHSPEC")]
        paths: Vec<OsString>,
    },

    /// Move or rename tracked files and directories, journaled and undoable.
    #[cfg(unix)]
    Mv {
        /// Overwrite an existing non-directory destination.
        #[arg(short = 'f', long)]
        force: bool,

        /// Skip sources that would fail instead of aborting.
        #[arg(short = 'k')]
        keep_going: bool,

        /// Report what would happen without changing anything.
        #[arg(short = 'n', long)]
        dry_run: bool,

        /// Print one `Renaming ...` line per moved entry.
        #[arg(short = 'v', long)]
        verbose: bool,

        /// Sources followed by the destination (use `--` for leading `-`).
        #[arg(value_name = "PATH", required = true, num_args = 2..)]
        paths: Vec<OsString>,
    },

    /// Stash local changes, or manage the stash list (`push`, `list`, `show`, `apply`, `pop`, `drop`).
    #[cfg(unix)]
    Stash(StashArgs),

    /// Record staged changes as a new commit, or amend the current commit.
    #[cfg(unix)]
    #[allow(clippy::struct_excessive_bools)]
    Commit {
        /// Replace the current commit instead of creating a new one.
        #[arg(long)]
        amend: bool,

        /// Commit message describing the staged snapshot (repeatable; paragraphs are joined).
        #[arg(
            short = 'm',
            long = "message",
            value_name = "MESSAGE",
            conflicts_with = "file"
        )]
        message: Vec<String>,

        /// Read the commit message from a file (`-` reads standard input).
        #[arg(short = 'F', long = "file", value_name = "FILE")]
        file: Option<OsString>,

        /// Open the message in the configured editor even when `-m`/`-F` was given.
        #[arg(short = 'e', long)]
        edit: bool,

        /// Reuse the current commit's message without opening an editor (requires --amend).
        #[arg(long)]
        no_edit: bool,

        /// Message cleanup mode: strip, whitespace, verbatim, scissors, or default.
        #[arg(
            long,
            value_name = "MODE",
            value_parser = ["strip", "whitespace", "verbatim", "scissors", "default"]
        )]
        cleanup: Option<String>,

        /// Sign the commit with GPG or SSH, optionally using the given key ID.
        ///
        /// Three states matter: absent (follow config), present without a value (`-S`), and
        /// present with a key (`-S<keyid>`).
        #[allow(clippy::option_option)]
        #[arg(short = 'S', long = "gpg-sign", value_name = "KEYID", num_args = 0..=1)]
        gpg_sign: Option<Option<String>>,

        /// Do not sign, overriding `commit.gpgSign`.
        #[arg(long = "no-gpg-sign", conflicts_with = "gpg_sign")]
        no_gpg_sign: bool,

        /// Run opt-in client hooks (also enabled by `git2.runHooks = true`).
        #[arg(long)]
        run_hooks: bool,

        /// Skip all commit hooks without needing an opt-in (like git commit --no-verify).
        #[arg(long)]
        no_verify: bool,
    },

    /// Show commit history with Git-compatible formatting, filtering, and graph options.
    #[cfg(unix)]
    Log(LogArgs),

    /// List, create, rename, or delete local branches.
    #[cfg(unix)]
    Branch(BranchArgs),

    /// Switch branches or detach HEAD safely with dirty-worktree overwrite protection.
    #[cfg(unix)]
    Switch(SwitchArgs),

    /// Strict, unambiguous compatibility shim that forwards to `switch`/`restore`.
    #[cfg(unix)]
    Checkout(CheckoutArgs),

    /// List, create (lightweight or annotated), or delete tags.
    #[cfg(unix)]
    Tag(TagArgs),

    /// Restore pathspecs from the index or a revision, or a recorded recovery view.
    #[cfg(unix)]
    Restore(RestoreArgs),

    /// Move HEAD (or the current branch), optionally resetting index and worktree paths.
    #[cfg(unix)]
    Reset {
        /// Move only HEAD or the current branch without changing index or working tree.
        #[arg(long, group = "mode")]
        soft: bool,

        /// Reset HEAD (or its branch) and the index without changing working tree (default).
        #[arg(long, group = "mode")]
        mixed: bool,

        /// Reset HEAD (or its branch), index, and tracked working tree paths.
        #[arg(long, group = "mode")]
        hard: bool,

        /// Commit target (`HEAD`, local branch, full commit ID, and optional `~N`).
        #[arg(default_value = "HEAD")]
        commit: String,

        #[command(flatten)]
        filters: FilterCliFlags,
    },

    /// Undo the latest eligible completed git2 mutation (or undo an undo to redo).
    #[cfg(unix)]
    Undo {
        /// Preview changes without modifying Git state or recovery history.
        #[arg(long)]
        dry_run: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Redo the latest undone operation by re-applying its view as a new operation.
    #[cfg(unix)]
    Redo {
        /// Preview changes without modifying Git state or recovery history.
        #[arg(long)]
        dry_run: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Inspect, reconcile, or roll back an interrupted pending transaction.
    #[cfg(unix)]
    Recover {
        /// Inspect pending transaction status without modifying anything.
        #[arg(long, conflicts_with = "rollback")]
        status: bool,

        /// Roll back an un-selected pending transaction to its pre-operation view.
        #[arg(long, conflicts_with = "status")]
        rollback: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Show the immutable local operation history, newest first.
    #[cfg(unix)]
    Oplog(OplogArgs),

    /// Report the on-disk footprint of the private recovery sidecar.
    #[cfg(unix)]
    Storage {
        /// Emit stable `key value` lines for scripts.
        #[arg(long, conflicts_with = "json")]
        porcelain: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long, conflicts_with = "porcelain")]
        json: bool,
    },

    /// Audit the integrity of the private .git/git2/ recovery store read-only.
    #[cfg(unix)]
    Verify {
        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Export or import a verified `.git/git2/` recovery sidecar archive.
    #[cfg(unix)]
    Sidecar(SidecarArgs),

    /// Remove unreachable recovery records, optionally past a retention horizon.
    #[cfg(unix)]
    Gc {
        /// Preview removals without writing anything or taking the advisory lock.
        #[arg(long)]
        dry_run: bool,

        /// Keep only the newest N operations (never drops the selected operation).
        #[arg(long, group = "horizon", value_name = "N")]
        keep_last: Option<usize>,

        /// Keep operations newer than this many days (never drops the selected operation).
        #[arg(long, group = "horizon", value_name = "DAYS")]
        keep_days: Option<u64>,

        /// Pack loose CAS payloads >= 64 KiB and compact existing packs.
        #[arg(long)]
        pack: bool,

        /// Emit stable `key value` lines for scripts.
        #[arg(long, conflicts_with = "json")]
        porcelain: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long, conflicts_with = "porcelain")]
        json: bool,
    },

    /// Pack native Git objects cleanly without pruning recovery refs.
    #[cfg(unix)]
    Repack {
        /// Pack objects from existing packs as well as loose objects.
        #[arg(short = 'a', long)]
        all: bool,

        /// Prune loose objects (and superseded packs with -a) after verification.
        #[arg(short = 'd', long)]
        prune_loose: bool,

        /// Report what would be repacked without writing or deleting files.
        #[arg(long)]
        dry_run: bool,

        /// Sliding-window size for `OFS_DELTA` base selection.
        #[arg(long, default_value_t = 10)]
        window: usize,

        /// Maximum `OFS_DELTA` chain depth (clamped to <= 50).
        #[arg(long, default_value_t = 50)]
        depth: usize,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Run undo-safe repository maintenance (native repack, sidecar compaction, verify).
    #[cfg(unix)]
    Maintenance {
        /// Skip native Git object repacking.
        #[arg(long)]
        no_repack: bool,

        /// Skip packing/compacting Format 5 sidecar CAS storage.
        #[arg(long)]
        no_pack_sidecar: bool,

        /// Verify sidecar and pack integrity after maintenance (default true).
        #[arg(long, conflicts_with = "no_verify")]
        verify: bool,

        /// Skip post-maintenance sidecar verification.
        #[arg(long, conflicts_with = "verify")]
        no_verify: bool,

        /// Report planned maintenance work without modifying disk.
        #[arg(long)]
        dry_run: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },

    /// Opt-in foreground filesystem monitor and auto-checkpoint daemon.
    #[cfg(unix)]
    Watch {
        /// Idle settle window in milliseconds before recording a `git2:watch` checkpoint.
        #[arg(long, default_value_t = 500, value_name = "MS")]
        debounce_ms: u64,

        /// Maximum automatic `git2:watch` checkpoints per rolling minute.
        #[arg(long, default_value_t = 12, value_name = "N")]
        max_checkpoints_per_min: u32,

        /// Serve `fsmonitor` queries on `.git/git2/watch.sock` without auto-checkpointing.
        #[arg(long)]
        no_checkpoint: bool,

        /// Query live watcher status and exit.
        #[arg(long, conflicts_with = "stop")]
        status: bool,

        /// Stop the running watcher daemon and exit.
        #[arg(long, conflicts_with = "status")]
        stop: bool,

        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },
    #[cfg(unix)]
    Status {
        /// Terminate records with NUL for byte-safe scripting.
        #[arg(short = 'z', long, conflicts_with = "json")]
        nul: bool,

        /// Detect renames between HEAD and the index (default 50% similarity).
        ///
        /// Values follow Git: `-M9` is 90%, `-M100` is 10%, and only a trailing
        /// `%` makes the number a literal percentage (`-M100%` is exact).
        /// Examples: `-M90`, `-M90%`, `--find-renames=90`, `-M.9`.
        #[arg(
            short = 'M',
            long = "find-renames",
            num_args = 0..=1,
            default_missing_value = "50",
            value_name = "n"
        )]
        find_renames: Option<RenameThreshold>,

        /// Emit versioned RFC 8259 JSON instead of porcelain output.
        #[arg(long, conflicts_with = "nul")]
        json: bool,

        /// Show the short status format.
        #[arg(short = 's', long = "short")]
        short: bool,

        /// Force the human-readable long format.
        #[arg(long, conflicts_with_all = ["short", "porcelain"])]
        long: bool,

        /// Use a porcelain format, which is never colored.
        #[arg(
            long,
            value_name = "VERSION",
            num_args = 0..=1,
            default_missing_value = "v1",
            value_parser = ["v1", "v2"],
            require_equals = true,
            conflicts_with = "json"
        )]
        porcelain: Option<String>,

        /// Show branch information in short and porcelain v2 output.
        #[arg(short = 'b', long = "branch")]
        branch: bool,

        /// Show ignored files (`no`, `traditional`, or `matching`).
        #[arg(
            long,
            value_name = "MODE",
            num_args = 0..=1,
            default_missing_value = "traditional",
            value_parser = ["no", "traditional", "matching"]
        )]
        ignored: Option<String>,

        /// Show untracked files (`no`, `normal`, or `all`).
        #[arg(
            short = 'u',
            long = "untracked-files",
            value_name = "MODE",
            num_args = 0..=1,
            default_missing_value = "all",
            value_parser = ["no", "normal", "all"]
        )]
        untracked_files: Option<String>,

        /// Git pathspecs limiting which changes are reported (use `--` for leading `-`).
        #[arg(value_name = "PATHSPEC")]
        paths: Vec<OsString>,

        /// Color output (`always`, `never`, or `auto`).
        #[arg(
            long,
            value_name = "WHEN",
            num_args = 0..=1,
            default_missing_value = "always",
            require_equals = true,
            conflicts_with = "no_color"
        )]
        color: Option<git2_core::color::ColorWhen>,

        /// Disable colored output.
        #[arg(long = "no-color")]
        no_color: bool,
    },

    /// Show Git-style unified diffs or a compact change summary.
    #[cfg(unix)]
    Diff {
        /// Compare HEAD (or the given commit) with the index instead of the working tree.
        #[arg(long, visible_alias = "cached", conflicts_with = "view")]
        staged: bool,

        /// Compare a saved recovery view against another view or the live repository.
        #[arg(long, value_name = "VIEW", conflicts_with = "staged")]
        view: Option<String>,

        /// Rich patch, rename, and formatting options.
        #[command(flatten)]
        format: DiffCliArgs,

        /// Force the default dense combined diff for merge commits (`--cc`).
        #[arg(long)]
        cc: bool,

        /// Emit versioned RFC 8259 JSON diffstat (`--stat` is required).
        #[arg(long, requires = "stat")]
        json: bool,

        #[command(flatten)]
        filters: FilterCliFlags,

        /// Commit revisions, target view, or pathspecs; disambiguation applies without `--`.
        #[arg(value_name = "ARG")]
        args: Vec<OsString>,

        /// Git pathspecs relative to the current directory (after `--`).
        #[arg(last = true, value_name = "PATHSPEC")]
        paths: Vec<OsString>,
    },

    /// Inspect a commit, tag, tree, or blob object (defaults to HEAD), or a recovery view.
    #[cfg(unix)]
    Show {
        /// Inspect metadata or a captured file from a saved recovery view (tag, full ID, or 8+ hex prefix).
        #[arg(long, value_name = "VIEW")]
        view: Option<String>,

        /// Emit versioned RFC 8259 JSON (`--view` is required).
        #[arg(long, requires = "view")]
        json: bool,

        /// Rich patch, rename, and formatting options for commit diffs.
        #[command(flatten)]
        format: DiffCliArgs,

        /// Print the oneline header instead of the medium commit header.
        #[arg(long)]
        oneline: bool,

        /// Print a custom commit header (supports `%H`, `%h`, `%s`, `%an`, `%ae`, `%ad`, `%n`, `%%`).
        #[arg(long = "format", value_name = "FORMAT", conflicts_with = "oneline")]
        pretty: Option<String>,

        /// Show a separate diff against each parent of a merge commit.
        #[arg(short = 'm')]
        separate: bool,

        /// Compare a merge commit only with its first parent.
        #[arg(long)]
        first_parent: bool,

        /// Force the default dense combined diff for merge commits (`--cc`).
        #[arg(long)]
        cc: bool,

        /// Revision or object ID to inspect, or pathspecs; disambiguation applies without `--`.
        #[arg(value_name = "ARG")]
        args: Vec<OsString>,

        /// Git pathspecs relative to the current directory (after `--`).
        #[arg(last = true, value_name = "PATHSPEC")]
        paths: Vec<OsString>,
    },

    /// Compare two commit ranges, or the before/after of one git2 operation.
    ///
    /// Without `--op`, every argument is forwarded unchanged to read-only `git range-diff`.
    /// With `--op <operation-id|prefix> [<ref>]`, the operation's before/after views supply
    /// the two tips of `<ref>` (default: the ref `HEAD` pointed to before the operation).
    ///
    /// The native implementation is planned for Milestone 30; the diff itself is currently
    /// delegated to installed Git. The operation's old commits must still exist in the object
    /// database, which git2 retention normally guarantees because views keep their objects.
    #[cfg(unix)]
    RangeDiff {
        /// Compare the before and after views of this operation (full ID or 8+ hex prefix).
        #[arg(long, value_name = "OPERATION")]
        op: Option<String>,

        /// Git `range-diff` arguments, or the optional `<ref>` used with `--op`.
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Manage linked worktrees, archiving recovery sidecars before removal.
    ///
    /// `add` delegates to Git and adopts every new worktree unless `--no-adopt`.
    /// `remove` and `prune` export a worktree's sidecar to
    /// `<common>/git2-archives/worktree-<id>-<unix-ts>.git2a` before Git deletes its
    /// admin directory; restore it later with `git2 sidecar import <archive>`.
    /// `list`, `lock`, `unlock`, and `move` are direct Git passthroughs.
    #[cfg(unix)]
    Worktree(WorktreeArgs),

    /// Manage configured remote repositories (`list`, `add`, `remove`, `rename`, `get-url`, `set-url`).
    #[cfg(unix)]
    Remote(RemoteArgs),

    /// Clone a repository and adopt it into local `.git/git2/` recovery storage.
    #[cfg(unix)]
    Clone {
        /// Check out this branch instead of the remote's HEAD branch.
        #[arg(short = 'b', long)]
        branch: Option<String>,

        /// Name to assign the upstream remote instead of `origin`.
        #[arg(short = 'o', long, value_name = "NAME")]
        origin: Option<String>,

        /// Skip automatic `.git/git2/` recovery adoption after cloning.
        #[arg(long)]
        no_adopt: bool,

        /// Refuse eligible files larger than this many MiB when auto-adopting.
        #[arg(long, default_value_t = 100)]
        max_file_mib: u64,

        /// Source repository URL or path.
        #[arg(value_name = "URL")]
        url: String,

        /// Destination working directory.
        #[arg(value_name = "DIRECTORY")]
        directory: Option<PathBuf>,
    },

    /// Fetch objects and refs from a remote into an adopted repository.
    #[cfg(unix)]
    Fetch {
        /// Fetch from all configured remotes.
        #[arg(long)]
        all: bool,

        /// Prune deleted remote-tracking branches.
        #[arg(short = 'p', long)]
        prune: bool,

        /// Fetch all tags from the remote.
        #[arg(short = 't', long)]
        tags: bool,

        /// Remote name or URL to fetch from.
        #[arg(value_name = "REMOTE")]
        remote: Option<String>,

        /// Explicit refspecs to fetch.
        #[arg(value_name = "REFSPEC")]
        refspecs: Vec<String>,
    },

    /// Fetch and update the current branch (`--ff-only` by default; `--merge`/`--rebase` are conflict-recoverable).
    #[cfg(unix)]
    Pull(PullArgs),

    /// Push local refs to a remote repository (not undoable by local `git2 undo`).
    #[cfg(unix)]
    Push(PushArgs),

    /// Merge a commit into the current branch (native, conflict-recoverable).
    #[cfg(unix)]
    Merge(MergeArgs),

    /// Rebase the current branch onto an upstream (native, conflict-recoverable).
    #[cfg(unix)]
    Rebase(RebaseArgs),

    /// Cherry-pick commits onto the current branch (native, conflict-recoverable).
    #[cfg(unix)]
    CherryPick(PickArgs),

    /// Revert commits on the current branch (native, conflict-recoverable).
    #[cfg(unix)]
    Revert(PickArgs),

    /// Reuse recorded conflict resolutions in `.git/rr-cache/`.
    #[cfg(unix)]
    Rerere(RerereArgs),

    /// Automatically route staged (or `--all`) hunks into unpushed stack commits as `fixup!` commits.
    #[cfg(unix)]
    Absorb(AbsorbArgs),

    /// Replay stacked local descendant branches onto amended or rebased parent branches.
    #[cfg(unix)]
    Restack(RestackArgs),

    /// Split `HEAD` (or an earlier commit) into two sequential commits by pathspec.
    #[cfg(unix)]
    Split(SplitArgs),

    /// Fold `HEAD` into its parent, a commit range into one commit, or staged changes `--into <rev>`.
    #[cfg(unix)]
    Squash(SquashArgs),

    /// Drive a binary-search session (delegated to Git, interruption-recoverable).
    #[cfg(unix)]
    Bisect(BisectArgs),
    /// Inspect, add, or update submodules (delegated to installed git).
    ///
    /// `status` and `summary` are read-only. `init` and `sync` only write `.git/config` and are
    /// not undoable. `add` and `update` record the superproject change; nested submodule
    /// repository contents (`.git/modules/...` and the submodule worktree files) are outside
    /// recovery views and are not rolled back by `git2 undo`.
    #[cfg(unix)]
    Submodule(SubmoduleArgs),

    /// Read or write Git config (delegated to installed git; changes are not undoable by `git2 undo`).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Config(PlumbingArgs),

    /// Resolve revisions and paths (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    RevParse(PlumbingArgs),

    /// Show reference logs (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Reflog(PlumbingArgs),

    /// Search tracked file contents (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Grep(PlumbingArgs),

    /// Show line-by-line revision attribution (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Blame(PlumbingArgs),

    /// Describe a commit using the most recent tag (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Describe(PlumbingArgs),

    /// Report ignored paths (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    CheckIgnore(PlumbingArgs),

    /// Find common ancestors (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    MergeBase(PlumbingArgs),

    /// List index and worktree files (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    LsFiles(PlumbingArgs),

    /// List references in a remote repository (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    LsRemote(PlumbingArgs),

    /// Summarize commit history by author (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Shortlog(PlumbingArgs),

    /// Verify repository object and ref integrity (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Fsck(PlumbingArgs),

    /// Create an archive of repository files (delegated to installed git (read-only)).
    #[cfg(unix)]
    #[command(disable_help_flag = true)]
    Archive(PlumbingArgs),
    /// Print a shell completion script for the full command tree.
    Completion(CompletionArgs),

    /// Write manpages for `git2` and every subcommand into a directory.
    Manpage(ManpageArgs),
    /// Apply a patch to files and/or to the index (mutating runs are undoable).
    #[cfg(unix)]
    Apply {
        /// `apply` options and patch paths, forwarded unchanged after `--`.
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Prepare patches for e-mail submission (read-only).
    #[cfg(unix)]
    FormatPatch {
        /// `format-patch` options and revisions.
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Apply a series of patches from a mailbox (conflict-recoverable).
    #[cfg(unix)]
    Am {
        /// `am` options and mailbox paths, forwarded unchanged after `--`.
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Inspect the object layer while the user-facing commands are built.
    Debug(DebugArgs),

    /// An unknown command, resolved through `[alias]` before reporting an error.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

/// Arguments passed verbatim to an installed Git plumbing command.
#[cfg(unix)]
#[derive(Args)]
pub(crate) struct PlumbingArgs {
    /// Arguments forwarded verbatim to installed git.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "ARG"
    )]
    pub(crate) args: Vec<OsString>,
}

#[cfg(unix)]
impl Command {
    /// Return the delegated plumbing command name and verbatim arguments, if this is one.
    pub(crate) fn plumbing_name(&self) -> Option<(&'static str, &[OsString])> {
        match self {
            Self::Config(args) => Some(("config", &args.args)),
            Self::RevParse(args) => Some(("rev-parse", &args.args)),
            Self::Reflog(args) => Some(("reflog", &args.args)),
            Self::Grep(args) => Some(("grep", &args.args)),
            Self::Blame(args) => Some(("blame", &args.args)),
            Self::Describe(args) => Some(("describe", &args.args)),
            Self::CheckIgnore(args) => Some(("check-ignore", &args.args)),
            Self::MergeBase(args) => Some(("merge-base", &args.args)),
            Self::LsFiles(args) => Some(("ls-files", &args.args)),
            Self::LsRemote(args) => Some(("ls-remote", &args.args)),
            Self::Shortlog(args) => Some(("shortlog", &args.args)),
            Self::Fsck(args) => Some(("fsck", &args.args)),
            Self::Archive(args) => Some(("archive", &args.args)),
            _ => None,
        }
    }
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct StashArgs {
    /// Include non-ignored untracked files in the stash (default push only).
    #[arg(short = 'u', long = "include-untracked")]
    pub(crate) include_untracked: bool,

    /// Stash message, producing `On <branch>: <msg>` instead of `WIP on ...`.
    #[arg(short = 'm', long = "message", value_name = "MESSAGE")]
    pub(crate) message: Option<String>,

    #[command(flatten)]
    pub(crate) filters: FilterCliFlags,

    #[command(subcommand)]
    pub(crate) command: Option<StashCommand>,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum StashCommand {
    /// Save local changes to a new stash entry (the default).
    Push {
        /// Include non-ignored untracked files.
        #[arg(short = 'u', long = "include-untracked")]
        include_untracked: bool,
        /// Stash message.
        #[arg(short = 'm', long = "message", value_name = "MESSAGE")]
        message: Option<String>,
    },
    /// List stash entries, newest first.
    List,
    /// Show a stash's diffstat (default) or unified patch.
    Show {
        /// Print the patch instead of the diffstat.
        #[arg(short = 'p')]
        patch: bool,
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
    /// Apply a stash without dropping it.
    Apply {
        /// Also restore the index state recorded by the stash.
        #[arg(long = "index")]
        index: bool,
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
    /// Apply a stash and drop it in one journaled transaction.
    Pop {
        /// Also restore the index state recorded by the stash.
        #[arg(long = "index")]
        index: bool,
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
    /// Drop a stash entry from the stash list.
    Drop {
        /// Stash entry (`stash@{N}` or `N`); defaults to `stash@{0}`.
        stash: Option<String>,
    },
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct SidecarArgs {
    #[command(subcommand)]
    pub(crate) command: SidecarCommand,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum SidecarCommand {
    /// Export the verified `.git/git2/` sidecar to a new SHA-256-checked archive file.
    Export {
        /// Destination archive file path (must not already exist).
        archive: PathBuf,
    },
    /// Import and verify a sidecar archive into an unadopted repository.
    Import {
        /// Source archive file path created by `git2 sidecar export`.
        archive: PathBuf,
    },
    /// Upgrade sidecar format (`4 -> 5`) cleanly and optionally pack loose CAS payloads.
    Migrate {
        /// Pack loose CAS payloads `>= 64 KiB` into Format 5 `.g2p`/`.g2i` packs and recipes.
        #[arg(long)]
        pack: bool,
        /// Verify Format 4 store and report impact without modifying disk.
        #[arg(long)]
        dry_run: bool,
        /// Emit versioned RFC 8259 JSON instead of human-readable output.
        #[arg(long)]
        json: bool,
    },
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct CheckpointArgs {
    /// Optional human or script label recorded on the checkpoint operation.
    #[arg(short = 'm', long = "message", value_name = "LABEL", conflicts_with_all = ["list_tags", "delete_tag"])]
    pub(crate) message: Option<String>,

    /// Assign a named session tag under `.git/git2/tags/<TAG>` pointing at this checkpoint view.
    #[arg(long, value_name = "TAG", conflicts_with_all = ["list_tags", "delete_tag"])]
    pub(crate) tag: Option<String>,

    /// Overwrite an existing checkpoint tag with `--tag`.
    #[arg(long, requires = "tag", conflicts_with_all = ["list_tags", "delete_tag"])]
    pub(crate) force: bool,

    /// List all named checkpoint tags in the recovery sidecar.
    #[arg(long, conflicts_with_all = ["message", "tag", "force", "delete_tag"])]
    pub(crate) list_tags: bool,

    /// Delete one named checkpoint tag (keeps the underlying view and operations).
    #[arg(long, value_name = "TAG", conflicts_with_all = ["message", "tag", "force", "list_tags"])]
    pub(crate) delete_tag: Option<String>,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct OplogArgs {
    /// Limit the number of matching operations shown (newest first).
    #[arg(short = 'n', long = "max-count", value_name = "N")]
    pub(crate) max_count: Option<usize>,

    /// Print one abbreviated line per operation.
    #[arg(long, conflicts_with = "json")]
    pub(crate) oneline: bool,

    /// Show only this exact kind (`reset` also matches `git2:reset`).
    #[arg(long, value_name = "KIND")]
    pub(crate) kind: Option<String>,

    /// Show operations at or after Unix seconds, YYYY-MM-DD, or YYYY-MM-DDTHH:MM:SSZ.
    #[arg(long, value_name = "TIME")]
    pub(crate) since: Option<String>,

    /// Show only operations touching these Git pathspecs.
    #[arg(long = "path", value_name = "PATHSPEC", num_args = 1.., action = clap::ArgAction::Append)]
    pub(crate) paths: Vec<OsString>,

    /// Emit versioned RFC 8259 JSON instead of human-readable text.
    #[arg(long, conflicts_with = "oneline")]
    pub(crate) json: bool,

    /// Color output (`always`, `never`, or `auto`).
    #[arg(
        long,
        value_name = "WHEN",
        num_args = 0..=1,
        default_missing_value = "always",
        require_equals = true,
        conflicts_with = "no_color"
    )]
    pub(crate) color: Option<git2_core::color::ColorWhen>,

    /// Disable colored output.
    #[arg(long = "no-color")]
    pub(crate) no_color: bool,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct InitArgs {
    /// Suppress the initialization and adoption output.
    #[arg(short = 'q', long)]
    pub(crate) quiet: bool,

    /// Name for the initial branch (defaults to init.defaultBranch, then master).
    #[arg(short = 'b', long = "initial-branch", value_name = "NAME")]
    pub(crate) initial_branch: Option<String>,

    /// Git object format (`sha1` or `sha256`).
    #[arg(
        long = "object-format",
        value_name = "FORMAT",
        value_parser = ["sha1", "sha256"]
    )]
    pub(crate) object_format: Option<String>,

    /// Skip automatic `.git/git2/` recovery adoption after initialization.
    #[arg(long)]
    pub(crate) no_adopt: bool,

    /// Bare repositories are not supported.
    #[arg(long)]
    pub(crate) bare: bool,

    /// Template directories are not supported.
    #[arg(long, value_name = "DIRECTORY")]
    pub(crate) template: Option<OsString>,

    /// Separate Git directories are not supported.
    #[arg(long = "separate-git-dir", value_name = "DIRECTORY")]
    pub(crate) separate_git_dir: Option<OsString>,

    /// Shared repository permissions are not supported.
    #[arg(long, num_args = 0..=1, default_missing_value = "", value_name = "PERMISSIONS")]
    pub(crate) shared: Option<String>,

    /// Destination working directory (defaults to the current directory).
    #[arg(value_name = "DIRECTORY")]
    pub(crate) directory: Option<OsString>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct BranchArgs {
    /// Show commit hash and subject alongside each branch (`-vv` also shows upstream).
    #[arg(short = 'v', long, action = clap::ArgAction::Count, conflicts_with_all = ["delete", "force_delete", "move_branch"])]
    pub(crate) verbose: u8,

    /// List remote-tracking branches.
    #[arg(short = 'r', long = "remotes", conflicts_with = "all")]
    pub(crate) remotes: bool,

    /// List both local and remote-tracking branches.
    #[arg(short = 'a', long = "all")]
    pub(crate) all: bool,

    /// Color output (`always`, `never`, or `auto`).
    #[arg(
        long,
        value_name = "WHEN",
        num_args = 0..=1,
        default_missing_value = "always",
        require_equals = true,
        conflicts_with = "no_color"
    )]
    pub(crate) color: Option<git2_core::color::ColorWhen>,

    /// Disable colored output.
    #[arg(long = "no-color")]
    pub(crate) no_color: bool,

    /// Delete a fully merged branch.
    #[arg(short = 'd', long, conflicts_with_all = ["force_delete", "move_branch"])]
    pub(crate) delete: bool,

    /// Force-delete a branch regardless of merge status.
    #[arg(short = 'D', conflicts_with_all = ["delete", "move_branch"])]
    pub(crate) force_delete: bool,

    /// Rename a branch (`[<old>] <new>`).
    #[arg(short = 'm', long = "move", conflicts_with_all = ["delete", "force_delete"])]
    pub(crate) move_branch: bool,

    /// List branch names, optionally filtered by `<pattern>...`.
    #[arg(short = 'l', long = "list", conflicts_with_all = ["delete", "force_delete", "move_branch"])]
    pub(crate) list: bool,

    /// Branch name(s) or start point.
    #[arg(value_name = "ARG")]
    pub(crate) args: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct RestoreArgs {
    /// Recovery view identifier: full 64-character ID or a unique prefix of at least 8 hex
    /// characters (whole view when `<PATH>...` is omitted, or surgical path recovery with `-- <PATH>...`).
    #[arg(
        long,
        value_name = "VIEW",
        conflicts_with_all = ["staged", "worktree", "source"]
    )]
    pub(crate) view: Option<String>,

    /// Restore index entries for the matched paths (source defaults to HEAD).
    #[arg(long, conflicts_with = "view")]
    pub(crate) staged: bool,

    /// Restore worktree files for the matched paths (source defaults to the index).
    #[arg(long, conflicts_with = "view")]
    pub(crate) worktree: bool,

    /// Interactively select hunks to restore (line-based; j/k navigation is not implemented).
    #[arg(
        short = 'p',
        long,
        conflicts_with_all = ["view", "dry_run", "json"]
    )]
    pub(crate) patch: bool,

    /// Revision whose tree supplies the restored blobs.
    #[arg(short = 's', long, value_name = "REV", conflicts_with = "view")]
    pub(crate) source: Option<String>,

    /// Preview changes without modifying Git state or recovery history.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    #[command(flatten)]
    pub(crate) filters: FilterCliFlags,

    /// Git pathspecs relative to the current directory (use `--` for leading `-`).
    #[arg(value_name = "PATHSPEC")]
    pub(crate) paths: Vec<OsString>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct SwitchArgs {
    /// Run opt-in client hooks such as `post-checkout` (also enabled by `git2.runHooks = true`).
    #[arg(long)]
    pub(crate) run_hooks: bool,

    #[command(flatten)]
    pub(crate) filters: FilterCliFlags,

    /// Create a new branch at `<start-point>` (or `HEAD`) and switch to it.
    #[arg(short = 'c', long, value_name = "NEW_BRANCH", conflicts_with_all = ["force_create", "detach"])]
    pub(crate) create: Option<String>,

    /// Create or reset `<NEW_BRANCH>` to `<start-point>` (or `HEAD`) and switch to it.
    #[arg(short = 'C', long, value_name = "NEW_BRANCH", conflicts_with_all = ["create", "detach"])]
    pub(crate) force_create: Option<String>,

    /// Detach `HEAD` at a commit, branch, or tag instead of switching to a branch.
    #[arg(short = 'd', long, conflicts_with_all = ["create", "force_create"])]
    pub(crate) detach: bool,

    /// Target branch or commit/tag revision.
    #[arg(value_name = "TARGET")]
    pub(crate) target: Option<String>,
}

/// Raw arguments for the strict `checkout` shim.
///
/// The shim deliberately parses its own arguments so it can refuse ambiguous branch-vs-path
/// forms with one exact `switch`/`restore` hint instead of guessing.
#[cfg(unix)]
#[derive(Args)]
pub(crate) struct CheckoutArgs {
    /// Checkout arguments (`<branch>`, `-b <new>`, `--detach`, or `[<tree-ish>] -- <path>...`).
    #[arg(
        value_name = "ARG",
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    pub(crate) args: Vec<OsString>,
}

#[derive(Args)]
pub(crate) struct CompletionArgs {
    /// Shell whose completion script should be printed.
    #[arg(value_name = "SHELL", value_enum)]
    pub(crate) shell: clap_complete::Shell,
}

#[derive(Args)]
pub(crate) struct ManpageArgs {
    /// Destination directory for `git2.1` and `git2-<subcommand>.1`.
    #[arg(value_name = "DIRECTORY")]
    pub(crate) directory: PathBuf,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct TagArgs {
    /// List tags.
    #[arg(short = 'l', long, conflicts_with_all = ["annotate", "message", "file", "delete", "edit"])]
    pub(crate) list: bool,

    /// Create an annotated tag object (opens the editor without -m/-F).
    #[arg(short = 'a', long, conflicts_with = "delete")]
    pub(crate) annotate: bool,

    /// Create a signed annotated tag (implies `-a`; opens the editor without -m/-F).
    #[arg(short = 's', long, conflicts_with_all = ["delete", "list"])]
    pub(crate) sign: bool,

    /// Sign an annotated tag with the given key (implies `-s`).
    #[arg(
        short = 'u',
        long = "local-user",
        value_name = "KEYID",
        conflicts_with_all = ["delete", "list", "sign"]
    )]
    pub(crate) local_user: Option<String>,

    /// Tag message for an annotated tag (repeatable; paragraphs are joined).
    #[arg(
        short = 'm',
        long = "message",
        value_name = "MESSAGE",
        conflicts_with_all = ["delete", "file"]
    )]
    pub(crate) message: Vec<String>,

    /// Read the tag message from a file (`-` reads standard input).
    #[arg(short = 'F', long = "file", value_name = "FILE")]
    pub(crate) file: Option<OsString>,

    /// Open the tag message in the configured editor.
    #[arg(short = 'e', long, conflicts_with = "delete")]
    pub(crate) edit: bool,

    /// Message cleanup mode: strip, whitespace, verbatim, or scissors.
    #[arg(
        long,
        value_name = "MODE",
        value_parser = ["strip", "whitespace", "verbatim", "scissors"]
    )]
    pub(crate) cleanup: Option<String>,

    /// Delete a tag.
    #[arg(short = 'd', long, conflicts_with_all = ["annotate", "message", "file", "list", "edit"])]
    pub(crate) delete: bool,

    /// Tag name and optional target commit/object.
    #[arg(value_name = "ARG")]
    pub(crate) args: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct PullArgs {
    /// Only allow fast-forward updates (default).
    #[arg(long, group = "pull_mode")]
    pub(crate) ff_only: bool,

    /// Allow non-fast-forward merge commits (conflict-recoverable).
    #[arg(long, group = "pull_mode")]
    pub(crate) merge: bool,

    /// Rebase local commits onto upstream (conflict-recoverable).
    #[arg(long, group = "pull_mode")]
    pub(crate) rebase: bool,

    /// Prune deleted remote-tracking branches during fetch.
    #[arg(short = 'p', long)]
    pub(crate) prune: bool,

    /// Remote name or URL to pull from.
    #[arg(value_name = "REMOTE")]
    pub(crate) remote: Option<String>,

    /// Explicit refspecs to pull.
    #[arg(value_name = "REFSPEC")]
    pub(crate) refspecs: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct PushArgs {
    /// Set upstream tracking reference for pushed branches.
    #[arg(short = 'u', long)]
    pub(crate) set_upstream: bool,

    /// Push all local tags.
    #[arg(long)]
    pub(crate) tags: bool,

    /// Delete the named remote refs.
    #[arg(short = 'd', long)]
    pub(crate) delete: bool,

    /// Protect remote branch tips with `--force-with-lease`.
    #[arg(long, conflicts_with = "force")]
    pub(crate) force_with_lease: bool,

    /// Force-update remote refs without lease protection.
    #[arg(short = 'f', long, conflicts_with = "force_with_lease")]
    pub(crate) force: bool,

    /// Preview push updates without sending refs to the remote.
    #[arg(short = 'n', long)]
    pub(crate) dry_run: bool,

    /// Remote name or URL to push to.
    #[arg(value_name = "REMOTE")]
    pub(crate) remote: Option<String>,

    /// Explicit refspecs to push.
    #[arg(value_name = "REFSPEC")]
    pub(crate) refspecs: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct WorktreeArgs {
    #[command(subcommand)]
    pub(crate) command: WorktreeCommand,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum WorktreeCommand {
    /// Add a linked worktree and adopt it unless `--no-adopt` is given.
    Add {
        /// Skip automatic `.git/git2/` recovery adoption of the new worktree.
        #[arg(long)]
        no_adopt: bool,

        /// Git `worktree add` arguments: `[<git args>...] <path> [<commit-ish>]`.
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// List worktrees.
    List {
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Remove a worktree, archiving its recovery sidecar first.
    Remove {
        /// Force removal of a dirty or locked worktree (pass twice to remove a locked worktree).
        #[arg(short = 'f', long, action = clap::ArgAction::Count)]
        force: u8,

        /// Remove without archiving the worktree's recovery sidecar.
        #[arg(long)]
        discard_recovery: bool,

        /// Worktree path.
        #[arg(value_name = "WORKTREE")]
        worktree: OsString,
    },

    /// Move a worktree; its recovery sidecar follows the admin directory.
    Move {
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Prune stale worktree admin files, archiving their sidecars first.
    Prune {
        /// Prune without archiving any recovery sidecars.
        #[arg(long)]
        discard_recovery: bool,

        /// Additional `worktree prune` arguments.
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Lock a worktree.
    Lock {
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },

    /// Unlock a worktree.
    Unlock {
        #[arg(
            value_name = "ARG",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct RemoteArgs {
    /// Show URLs alongside remote names when listing remotes.
    #[arg(short = 'v', long)]
    pub(crate) verbose: bool,

    #[command(subcommand)]
    pub(crate) command: Option<RemoteCommand>,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum RemoteCommand {
    /// Add a new remote repository.
    Add { name: String, url: String },
    /// Remove a configured remote repository.
    Remove { name: String },
    /// Rename a configured remote repository.
    Rename { old: String, new: String },
    /// Print configured URLs for a remote repository.
    GetUrl {
        #[arg(long)]
        push: bool,
        #[arg(long)]
        all: bool,
        name: String,
    },
    /// Change the URL of an existing remote repository.
    SetUrl {
        #[arg(long)]
        push: bool,
        name: String,
        new_url: String,
        old_url: Option<String>,
    },
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct SubmoduleArgs {
    #[command(subcommand)]
    pub(crate) command: SubmoduleCommand,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum SubmoduleCommand {
    /// Show the status of submodules (read-only `git submodule status`).
    Status(SubmodulePassthroughArgs),
    /// Summarize submodule commits (read-only `git submodule summary`).
    Summary(SubmodulePassthroughArgs),
    /// Initialize submodule configuration (not undoable; writes `.git/config` only).
    Init(SubmodulePassthroughArgs),
    /// Synchronize submodule URLs (not undoable; writes `.git/config` only).
    Sync(SubmodulePassthroughArgs),
    /// Add a submodule through Git and record the superproject change when it differs.
    Add(SubmodulePassthroughArgs),
    /// Update submodules through Git after refusing dirty target worktrees.
    Update(SubmodulePassthroughArgs),
    /// Refused: runs arbitrary commands inside nested repositories.
    Foreach(SubmodulePassthroughArgs),
    /// Refused: deletes nested repository content git2 cannot restore.
    Deinit(SubmodulePassthroughArgs),
    /// Refused: moves nested Git directories git2 cannot restore.
    #[command(name = "absorbgitdirs")]
    AbsorbGitdirs(SubmodulePassthroughArgs),
}

/// Arguments forwarded verbatim to `git submodule <action>`.
#[cfg(unix)]
#[derive(Args)]
pub(crate) struct SubmodulePassthroughArgs {
    /// Arguments forwarded verbatim to installed git.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "ARG"
    )]
    pub(crate) args: Vec<OsString>,
}

/// Shared `--continue` / `--abort` lifecycle flags for delegated history commands.
#[cfg(unix)]
#[derive(Args)]
pub(crate) struct ContinueAbortArgs {
    /// Finish a stopped operation after resolving conflicts in Git.
    #[arg(long = "continue", conflicts_with = "abort")]
    pub(crate) continue_op: bool,

    /// Abort a stopped operation and restore the pre-command view byte-for-byte.
    #[arg(long, conflicts_with = "continue_op")]
    pub(crate) abort: bool,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct MergeArgs {
    /// Refuse a non-fast-forward merge instead of creating a merge commit.
    #[arg(long, group = "merge_mode", conflicts_with_all = ["continue_op", "abort"])]
    pub(crate) ff_only: bool,

    /// Always create a merge commit, even for a fast-forward update.
    #[arg(long, group = "merge_mode", conflicts_with_all = ["continue_op", "abort"])]
    pub(crate) no_ff: bool,

    /// Merge commit message (passed to Git as `-m <msg>`).
    #[arg(short = 'm', long = "message", value_name = "MESSAGE", conflicts_with_all = ["continue_op", "abort"])]
    pub(crate) message: Option<String>,

    #[command(flatten)]
    pub(crate) action: ContinueAbortArgs,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    /// Commit, branch, tag, or revision to merge.
    #[arg(value_name = "COMMIT", required_unless_present_any = ["continue_op", "abort"])]
    pub(crate) commit: Option<String>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct RebaseArgs {
    /// Edit the todo list with the configured editor before replaying commits.
    #[arg(short = 'i', long)]
    pub(crate) interactive: bool,

    /// Move `fixup!`/`squash!` commits under their target (requires `--interactive`).
    #[arg(long, conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"])]
    pub(crate) autosquash: bool,

    /// Insert `exec <CMD>` after each commit in the todo list.
    #[arg(
        short = 'x',
        long = "exec",
        value_name = "CMD",
        conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"]
    )]
    pub(crate) exec: Vec<String>,

    /// Rebase all reachable commits up to the root instead of using an upstream.
    #[arg(long, conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"])]
    pub(crate) root: bool,

    /// Update local branches that point at commits being rebased.
    #[arg(long, conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"])]
    pub(crate) update_refs: bool,

    /// Recreate merge commits instead of linearizing history.
    #[arg(
        short = 'r',
        long = "rebase-merges",
        value_name = "MODE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"]
    )]
    pub(crate) rebase_merges: Option<String>,

    /// Replay commits onto `<NEWBASE>` instead of `<UPSTREAM>`.
    #[arg(long, value_name = "NEWBASE", conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"])]
    pub(crate) onto: Option<String>,

    #[command(flatten)]
    pub(crate) action: ContinueAbortArgs,

    /// Skip the current patch and continue.
    #[arg(long, conflicts_with_all = ["continue_op", "abort", "edit_todo", "quit"])]
    pub(crate) skip: bool,

    /// Edit the todo list of a stopped interactive rebase.
    #[arg(long = "edit-todo", conflicts_with_all = ["continue_op", "abort", "skip", "quit"])]
    pub(crate) edit_todo: bool,

    /// Refused: abort but keep HEAD where it is.
    #[arg(long, conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo"])]
    pub(crate) quit: bool,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    /// Upstream revision to rebase onto.
    #[arg(
        value_name = "UPSTREAM",
        required_unless_present_any = ["continue_op", "abort", "skip", "edit_todo", "quit", "root"],
        conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"]
    )]
    pub(crate) upstream: Option<String>,

    /// Branch to check out before rebasing.
    #[arg(
        value_name = "BRANCH",
        conflicts_with_all = ["continue_op", "abort", "skip", "edit_todo", "quit"]
    )]
    pub(crate) branch: Option<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct RerereArgs {
    #[command(subcommand)]
    pub(crate) action: Option<RerereAction>,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum RerereAction {
    /// Reset the metadata used by rerere if a merge was aborted.
    Clear,
    /// Forget recorded resolutions for the named paths.
    Forget {
        /// Pathspecs whose recorded resolution should be forgotten.
        #[arg(required = true)]
        paths: Vec<OsString>,
    },
    /// Show the diff between the preimage and current resolution.
    Diff,
    /// Print paths with unresolved conflicts tracked by rerere.
    Remaining,
    /// Print paths currently tracked by rerere.
    Status,
    /// Prune expired entries from `.git/rr-cache/`.
    Gc,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct AbsorbArgs {
    /// Explicit base revision bounding the mutable stack (`<BASE>..HEAD`).
    #[arg(short = 'b', long, value_name = "REV")]
    pub(crate) base: Option<String>,

    /// Immediately run an autosquash rebase to fold the created `fixup!` commits.
    #[arg(short = 'r', long = "and-rebase")]
    pub(crate) and_rebase: bool,

    /// Absorb unstaged tracked modifications in addition to staged changes.
    #[arg(short = 'a', long)]
    pub(crate) all: bool,

    /// Override the pushed-commit safety boundary (`refs/remotes/*`).
    #[arg(short = 'f', long)]
    pub(crate) force: bool,

    /// Preview hunk assignments without modifying the repository.
    #[arg(short = 'n', long = "dry-run")]
    pub(crate) dry_run: bool,

    /// Maximum number of commits to walk in the mutable stack.
    #[arg(long = "max-stack", default_value_t = 20)]
    pub(crate) max_stack: usize,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct RestackArgs {
    /// Optional base revision restricting which stacked branches are restacked.
    #[arg(long, value_name = "REV", conflicts_with_all = ["continue_op", "abort"])]
    pub(crate) base: Option<String>,

    /// Preview the restack plan without mutating branches.
    #[arg(short = 'n', long = "dry-run", conflicts_with_all = ["continue_op", "abort"])]
    pub(crate) dry_run: bool,

    /// Continue a paused restack after resolving conflicts.
    #[arg(long = "continue", conflicts_with = "abort")]
    pub(crate) continue_op: bool,

    /// Abort a paused restack and restore every branch and file to the pre-restack view.
    #[arg(long, conflicts_with = "continue_op")]
    pub(crate) abort: bool,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    /// Optional subset of local branch names to restack.
    #[arg(value_name = "BRANCH", conflicts_with_all = ["continue_op", "abort"])]
    pub(crate) branches: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct SplitArgs {
    /// Commit to split (defaults to `HEAD`).
    #[arg(long, value_name = "REV")]
    pub(crate) target: Option<String>,

    /// Commit message for the first split commit.
    #[arg(long = "first-message", value_name = "MSG")]
    pub(crate) first_message: Option<String>,

    /// Commit message for the second split commit.
    #[arg(long = "second-message", value_name = "MSG")]
    pub(crate) second_message: Option<String>,

    /// Update stacked local branches pointing at replayed descendants.
    #[arg(long = "update-refs")]
    pub(crate) update_refs: bool,

    /// Preview the split without modifying the repository.
    #[arg(short = 'n', long = "dry-run")]
    pub(crate) dry_run: bool,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    /// Pathspecs selecting changes for the first split commit (remaining changes go into the second).
    #[arg(required = true, value_name = "PATH")]
    pub(crate) paths: Vec<OsString>,
}

#[cfg(unix)]
#[derive(Args)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct SquashArgs {
    /// Squash staged changes directly into an earlier commit `<REV>`.
    #[arg(long, value_name = "REV")]
    pub(crate) into: Option<String>,

    /// Explicit commit message for the squashed commit.
    #[arg(short = 'm', long, value_name = "MSG")]
    pub(crate) message: Option<String>,

    /// Keep the target/base commit message without combining folded messages.
    #[arg(long = "no-edit")]
    pub(crate) no_edit: bool,

    /// Update stacked local branches pointing at replayed descendants.
    #[arg(long = "update-refs")]
    pub(crate) update_refs: bool,

    /// Preview the squash without modifying the repository.
    #[arg(short = 'n', long = "dry-run")]
    pub(crate) dry_run: bool,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    /// Commits or range (`<from>..<to>`) to squash; omit to squash `HEAD` into `HEAD~1`.
    #[arg(value_name = "REV")]
    pub(crate) targets: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct PickArgs {
    #[command(flatten)]
    pub(crate) action: ContinueAbortArgs,

    /// Emit versioned RFC 8259 JSON instead of human-readable output.
    #[arg(long)]
    pub(crate) json: bool,

    /// Commits or commit ranges to apply, in order.
    #[arg(value_name = "COMMIT", required_unless_present_any = ["continue_op", "abort"])]
    pub(crate) commits: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectArgs {
    #[command(subcommand)]
    pub(crate) command: BisectCommand,
}

#[cfg(unix)]
#[derive(Subcommand)]
pub(crate) enum BisectCommand {
    /// Start a bisect session (`start [<bad> [<good>...]]`).
    Start(BisectStartArgs),
    /// Mark commits as good.
    Good(BisectRevisionArgs),
    /// Mark commits as bad.
    Bad(BisectRevisionArgs),
    /// Mark commits as old (custom term for good).
    Old(BisectRevisionArgs),
    /// Mark commits as new (custom term for bad).
    New(BisectRevisionArgs),
    /// Skip commits that cannot be tested.
    Skip(BisectRevisionArgs),
    /// End the session and return to the original branch.
    Reset(BisectResetArgs),
    /// Show the session log.
    Log(BisectPassthroughArgs),
    /// Show the current old/new terms.
    Terms(BisectPassthroughArgs),
    /// Show the remaining candidate commits through `git log`.
    Visualize(BisectPassthroughArgs),
    /// Alias for `visualize`.
    View(BisectPassthroughArgs),
    /// Replay a saved `bisect log` file.
    Replay(BisectReplayArgs),
    /// Run a command for every step of the session.
    ///
    /// Interrupting the run (Ctrl-C or kill) leaves `pending/delegated` active; `git2 recover
    /// --rollback` restores the pre-run state.
    Run(BisectRunArgs),
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectStartArgs {
    /// Replacement for the `good`/`old` term.
    #[arg(long = "term-old", alias = "term-good", value_name = "TERM")]
    pub(crate) term_old: Option<String>,

    /// Replacement for the `bad`/`new` term.
    #[arg(long = "term-new", alias = "term-bad", value_name = "TERM")]
    pub(crate) term_new: Option<String>,

    /// Follow only the first parent when walking merge commits.
    #[arg(long)]
    pub(crate) first_parent: bool,

    /// Prepare the bisect without checking out the next commit.
    #[arg(long)]
    pub(crate) no_checkout: bool,

    /// `<bad> [<good>...]` revisions; empty starts a session without marks.
    #[arg(value_name = "REV")]
    pub(crate) revisions: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectRevisionArgs {
    /// Revisions to mark; empty marks the current checkout.
    #[arg(value_name = "REV")]
    pub(crate) revisions: Vec<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectResetArgs {
    /// Commit or branch to return to instead of the original branch.
    #[arg(value_name = "COMMIT")]
    pub(crate) commit: Option<String>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectPassthroughArgs {
    /// Arguments forwarded verbatim to `git bisect`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "ARG"
    )]
    pub(crate) args: Vec<OsString>,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectReplayArgs {
    /// Saved `git bisect log` file.
    #[arg(value_name = "LOGFILE", allow_hyphen_values = true)]
    pub(crate) file: OsString,
}

#[cfg(unix)]
#[derive(Args)]
pub(crate) struct BisectRunArgs {
    /// Command and arguments to run for each step.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "CMD",
        required = true
    )]
    pub(crate) command: Vec<OsString>,
}

/// Split an alias value using Git's `split_cmdline` rules.
///
/// Unquoted whitespace separates arguments, single quotes are literal, double quotes allow
/// backslash escapes, and a backslash outside quotes escapes the next byte. Returns `None` for an
/// unterminated quote or a trailing backslash, which Git also rejects.
#[cfg(unix)]
pub(crate) fn split_alias(value: &[u8]) -> Option<Vec<OsString>> {
    use std::os::unix::ffi::OsStringExt as _;

    let mut arguments = Vec::new();
    let mut current = Vec::new();
    let mut quoted: Option<u8> = None;
    let mut started = false;
    let mut index = 0;
    while index < value.len() {
        let byte = value[index];
        match quoted {
            Some(quote) => {
                if byte == quote {
                    quoted = None;
                    index += 1;
                } else if byte == b'\\' && quote != b'\'' {
                    index += 1;
                    let escaped = *value.get(index)?;
                    current.push(escaped);
                    index += 1;
                } else {
                    current.push(byte);
                    index += 1;
                }
            }
            None => {
                if byte.is_ascii_whitespace() {
                    if started {
                        arguments.push(OsString::from_vec(std::mem::take(&mut current)));
                        started = false;
                    }
                    index += 1;
                } else if byte == b'\'' || byte == b'"' {
                    quoted = Some(byte);
                    started = true;
                    index += 1;
                } else if byte == b'\\' {
                    index += 1;
                    let escaped = *value.get(index)?;
                    current.push(escaped);
                    started = true;
                    index += 1;
                } else {
                    current.push(byte);
                    started = true;
                    index += 1;
                }
            }
        }
    }
    if quoted.is_some() {
        return None;
    }
    if started {
        arguments.push(OsString::from_vec(current));
    }
    Some(arguments)
}

#[derive(Args)]
pub(crate) struct DebugArgs {
    #[command(subcommand)]
    pub(crate) command: DebugCommand,
}

#[derive(Subcommand)]
pub(crate) enum DebugCommand {
    /// Hash a file as a blob without modifying the repository.
    HashObject {
        /// Read object data from standard input.
        #[arg(long, conflicts_with = "path")]
        stdin: bool,

        /// File whose bytes should be hashed.
        path: Option<PathBuf>,
    },

    /// Print an object from the current repository.
    CatObject {
        /// Print only the object's type.
        #[arg(short = 't', long)]
        type_only: bool,

        /// Full 40-character object identifier.
        oid: GitOid,
    },
}
