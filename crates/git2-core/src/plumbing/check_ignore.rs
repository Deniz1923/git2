//! Native `git2 check-ignore` without spawning `git`.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bstr::{BStr, BString, ByteSlice};
use gix::ignore::parse as parse_ignore_lines;

use crate::Result;
use crate::options::long_option;
use crate::pathspec;
use crate::repository::LocalRepository;
use crate::transaction::escape_path_bytes;

#[derive(Debug, Clone)]
pub(crate) struct IgnoreRule {
    pub(crate) source: BString,
    pub(crate) line_num: usize,
    pub(crate) raw_pattern: BString,
    pub(crate) base_dir: BString,
    pub(crate) pattern: gix::glob::Pattern,
}

#[derive(Debug, Clone)]
pub(crate) struct IgnoreMatcher {
    rules_in_precedence_order: Vec<IgnoreRule>,
}

/// Match result for a repository-relative path.
#[derive(Debug, Clone)]
pub(crate) struct IgnoreMatch {
    pub(crate) source: BString,
    pub(crate) line_num: usize,
    pub(crate) raw_pattern: BString,
    pub(crate) is_negated: bool,
}

impl IgnoreMatcher {
    /// Load global (`core.excludesFile` / default XDG), repo `.git/info/exclude`, and per-dir `.gitignore` rules.
    pub(crate) fn load_for_repo(repo: &LocalRepository) -> Result<Self> {
        let mut groups_low_to_high: Vec<Vec<IgnoreRule>> = Vec::new();

        // 1. Lowest priority: global excludesFile.
        if let Some((path, bytes)) = load_global_excludes(repo) {
            groups_low_to_high.push(parse_rule_file(&bytes, path.as_os_str().as_bytes(), b""));
        }

        // 2. Repo-local `.git/info/exclude`.
        let info_exclude = repo.common_dir().join("info/exclude");
        if let Ok(bytes) = fs::read(&info_exclude) {
            let source = if repo.layout().is_linked() {
                info_exclude.as_os_str().as_bytes().to_vec()
            } else {
                b".git/info/exclude".to_vec()
            };
            groups_low_to_high.push(parse_rule_file(&bytes, &source, b""));
        }

        // 3. `.gitignore` files across the worktree, sorted shallow-to-deep.
        let mut gitignore_files = Vec::new();
        collect_gitignore_files(repo.workdir(), b"", &mut gitignore_files)?;
        gitignore_files.sort_by(|a, b| a.0.len().cmp(&b.0.len()).then(a.0.cmp(&b.0)));
        for (base_dir, bytes) in gitignore_files {
            let source = if base_dir.is_empty() {
                b".gitignore".to_vec()
            } else {
                [base_dir.as_slice(), b"/.gitignore"].concat()
            };
            groups_low_to_high.push(parse_rule_file(&bytes, &source, base_dir.as_slice()));
        }

        // Within each file, later lines have higher precedence. Across files, deeper files override shallower.
        // Flatten in reverse (highest precedence first) so first match wins!
        let mut rules_in_precedence_order = Vec::new();
        for group in groups_low_to_high.into_iter().rev() {
            for rule in group.into_iter().rev() {
                rules_in_precedence_order.push(rule);
            }
        }
        Ok(Self {
            rules_in_precedence_order,
        })
    }

    /// Evaluate whether `rel_path` (repo-relative) is ignored, returning the winning rule (even if negated).
    pub(crate) fn match_path(&self, rel_path: &[u8], is_dir: bool) -> Option<IgnoreMatch> {
        let case = gix::glob::pattern::Case::Sensitive;
        for rule in &self.rules_in_precedence_order {
            if !rule.base_dir.is_empty() {
                let prefix = [rule.base_dir.as_slice(), b"/"].concat();
                if !rel_path.starts_with(&prefix) {
                    continue;
                }
            }
            let sub_rel = if rule.base_dir.is_empty() {
                rel_path
            } else {
                &rel_path[rule.base_dir.len() + 1..]
            };
            let basename_start = sub_rel.rfind_byte(b'/').map(|p| p + 1);
            let matched = rule.pattern.matches_repo_relative_path(
                BStr::new(sub_rel),
                basename_start,
                Some(is_dir),
                case,
                gix::glob::wildmatch::Mode::NO_MATCH_SLASH_LITERAL,
            );
            if matched {
                return Some(IgnoreMatch {
                    source: rule.source.clone(),
                    line_num: rule.line_num,
                    raw_pattern: rule.raw_pattern.clone(),
                    is_negated: rule.pattern.is_negative(),
                });
            }
        }
        None
    }
}

fn load_global_excludes(repo: &LocalRepository) -> Option<(PathBuf, Vec<u8>)> {
    let config = repo.inner.config_snapshot();
    if let Some(raw) = config.string("core.excludesFile") {
        let p = expand_tilde(raw.as_ref());
        return fs::read(&p).ok().map(|bytes| (p, bytes));
    }
    if std::env::var_os("GIT_CONFIG_GLOBAL").is_some_and(|v| v == "/dev/null") {
        return None;
    }
    let default_path =
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg).join("git/ignore")
        } else {
            let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
            PathBuf::from(home).join(".config/git/ignore")
        };
    fs::read(&default_path).ok().map(|b| (default_path, b))
}

fn expand_tilde(raw: &[u8]) -> PathBuf {
    if let Some(rest) = raw.strip_prefix(b"~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(OsStr::from_bytes(rest));
    }
    PathBuf::from(OsStr::from_bytes(raw))
}

fn collect_gitignore_files(
    dir: &Path,
    rel: &[u8],
    out: &mut Vec<(BString, Vec<u8>)>,
) -> Result<()> {
    let gi = dir.join(".gitignore");
    if let Ok(meta) = fs::symlink_metadata(&gi)
        && meta.is_file()
        && let Ok(bytes) = fs::read(&gi)
    {
        out.push((BString::from(rel), bytes));
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry?;
        if entry.file_name().as_bytes() == b".git" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            let sub_rel = if rel.is_empty() {
                entry.file_name().as_bytes().to_vec()
            } else {
                [rel, b"/", entry.file_name().as_bytes()].concat()
            };
            collect_gitignore_files(&entry.path(), &sub_rel, out)?;
        }
    }
    Ok(())
}

fn parse_rule_file(bytes: &[u8], source: &[u8], base_dir: &[u8]) -> Vec<IgnoreRule> {
    let mut rules = Vec::new();
    for (pattern, line_num, _kind) in parse_ignore_lines(bytes, false) {
        let raw_line = extract_line(bytes, line_num);
        rules.push(IgnoreRule {
            source: BString::from(source),
            line_num,
            raw_pattern: BString::from(raw_line),
            base_dir: BString::from(base_dir),
            pattern,
        });
    }
    rules
}

fn extract_line(bytes: &[u8], one_based_line: usize) -> Vec<u8> {
    bytes
        .split(|&b| b == b'\n')
        .nth(one_based_line.saturating_sub(1))
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
        .unwrap_or_default()
}

/// Run `git2 check-ignore` in `cwd`.
#[allow(clippy::too_many_lines)]
pub(crate) fn run(cwd: &Path, args: &[OsString]) -> Result<i32> {
    let mut verbose = false;
    let mut non_matching = false;
    let mut quiet = false;
    let mut no_index = false;
    let mut from_stdin = false;
    let mut nul = false;
    let mut paths: Vec<OsString> = Vec::new();
    let mut after_barrier = false;

    for arg in args {
        let bytes = arg.as_bytes();
        if !after_barrier && bytes == b"--" {
            after_barrier = true;
            continue;
        }
        if !after_barrier && (bytes == b"-h" || bytes == b"--help") {
            let mut err = std::io::stderr().lock();
            writeln!(err, "usage: git2 check-ignore [<options>] <pathname>...")?;
            return Ok(129);
        }
        if !after_barrier && bytes.starts_with(b"-") && bytes.len() > 1 {
            if bytes == b"-v" || long_option(arg, "--verbose") {
                verbose = true;
            } else if bytes == b"-n" || long_option(arg, "--non-matching") {
                non_matching = true;
            } else if bytes == b"-q" || long_option(arg, "--quiet") {
                quiet = true;
            } else if long_option(arg, "--no-index") {
                no_index = true;
            } else if long_option(arg, "--stdin") {
                from_stdin = true;
            } else if bytes == b"-z" {
                nul = true;
            } else {
                let mut err = std::io::stderr().lock();
                writeln!(err, "error: unknown option `{}`", arg.to_string_lossy())?;
                return Ok(129);
            }
            continue;
        }
        paths.push(arg.clone());
    }

    if from_stdin {
        let mut stdin_bytes = Vec::new();
        std::io::stdin().read_to_end(&mut stdin_bytes)?;
        let delim = if nul { b'\0' } else { b'\n' };
        for part in stdin_bytes.split(|&b| b == delim) {
            if part.is_empty() {
                continue;
            }
            paths.push(OsStr::from_bytes(part).to_os_string());
        }
    }

    if paths.is_empty() {
        let mut err = std::io::stderr().lock();
        writeln!(err, "fatal: no path specified")?;
        return Ok(128);
    }

    let repo = LocalRepository::discover(cwd)?;
    let matcher = IgnoreMatcher::load_for_repo(&repo)?;
    let tracked: BTreeSet<BString> = if no_index {
        BTreeSet::new()
    } else {
        load_tracked_paths(&repo)?
    };

    let mut out = std::io::stdout().lock();
    let mut any_ignored = false;

    for raw_arg in &paths {
        let resolved =
            pathspec::resolve_literal_args(repo.workdir(), cwd, std::slice::from_ref(raw_arg))?;
        let rel = &resolved[0];
        let is_tracked = !no_index && tracked.contains(rel);
        let full_fs = repo.workdir().join(OsStr::from_bytes(rel.as_slice()));
        let is_dir = fs::symlink_metadata(&full_fs).is_ok_and(|m| m.is_dir());

        let hit = if is_tracked {
            None
        } else {
            // Check both the path and any ignored parent directory.
            find_ignore_match(&matcher, rel.as_slice(), is_dir)
        };

        let ignored = hit.as_ref().is_some_and(|m| !m.is_negated);
        if ignored {
            any_ignored = true;
        }

        if quiet {
            continue;
        }

        if let Some(m) = hit {
            if !m.is_negated || non_matching {
                write_ignore_line(&mut out, verbose, Some(&m), raw_arg.as_bytes(), nul)?;
            }
        } else if non_matching {
            write_ignore_line(&mut out, verbose, None, raw_arg.as_bytes(), nul)?;
        }
    }

    Ok(i32::from(!any_ignored))
}

pub(crate) fn find_ignore_match(
    matcher: &IgnoreMatcher,
    rel_path: &[u8],
    is_dir: bool,
) -> Option<IgnoreMatch> {
    // Check ancestor directories top-down first (if a parent dir is ignored without negation, child is ignored).
    let mut idx = 0;
    while let Some(pos) = rel_path[idx..].iter().position(|&b| b == b'/') {
        let end = idx + pos;
        let parent = &rel_path[..end];
        if let Some(m) = matcher.match_path(parent, true)
            && !m.is_negated
        {
            return Some(m);
        }
        idx = end + 1;
    }
    matcher.match_path(rel_path, is_dir)
}

fn load_tracked_paths(repo: &LocalRepository) -> Result<BTreeSet<BString>> {
    let mut set = BTreeSet::new();
    let Some(bytes) = repo
        .meta_root()?
        .read_file_raw(b"index", crate::recovery::MAX_CAS_BYTES as u64)?
    else {
        return Ok(set);
    };
    let decoded = crate::repository::decode_index_in(&bytes, repo.object_format())?;
    let expanded = crate::repository::expand_index_from_git_dir(repo.git_dir(), &decoded)?;
    for entry in expanded.entries() {
        set.insert(entry.path(&expanded).into());
    }
    Ok(set)
}

fn write_ignore_line(
    out: &mut impl std::io::Write,
    verbose: bool,
    matched: Option<&IgnoreMatch>,
    display_path: &[u8],
    nul: bool,
) -> Result<()> {
    let sep = if nul {
        b"\0".as_slice()
    } else {
        b"\n".as_slice()
    };
    if verbose {
        if let Some(m) = matched {
            if nul {
                out.write_all(m.source.as_slice())?;
                out.write_all(b"\0")?;
                write!(out, "{}", m.line_num)?;
                out.write_all(b"\0")?;
                out.write_all(m.raw_pattern.as_slice())?;
                out.write_all(b"\0")?;
                out.write_all(display_path)?;
                out.write_all(b"\0")?;
            } else {
                write!(
                    out,
                    "{}:{}:{}\t{}",
                    escape_path_bytes(m.source.as_slice()),
                    m.line_num,
                    escape_path_bytes(m.raw_pattern.as_slice()),
                    escape_path_bytes(display_path)
                )?;
                out.write_all(b"\n")?;
            }
        } else if nul {
            out.write_all(b"\0\0\0")?;
            out.write_all(display_path)?;
            out.write_all(b"\0")?;
        } else {
            writeln!(out, "::\t{}", escape_path_bytes(display_path))?;
        }
    } else if nul {
        out.write_all(display_path)?;
        out.write_all(sep)?;
    } else {
        writeln!(out, "{}", escape_path_bytes(display_path))?;
    }
    Ok(())
}
