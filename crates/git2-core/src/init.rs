//! Native repository initialization that never invokes an installed Git binary.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bstr::ByteSlice as _;
use rustix::fs::Mode;

use crate::object::ObjectFormat;
use crate::paths::CheckedRoot;
use crate::recovery::RecoveryStore;
use crate::refs::validate_short_ref_name;
use crate::repository::{AdoptOptions, Adoption, LocalRepository};
use crate::{Error, Result};

/// Git's default description written by `git init`.
const DEFAULT_DESCRIPTION: &[u8] =
    b"Unnamed repository; edit this file 'description' to name the repository.\n";

/// Git's default `info/exclude` written by `git init`.
const DEFAULT_EXCLUDE: &[u8] = b"# git ls-files --others --exclude-from=.git/info/exclude\n\
# Lines that start with '#' are comments.\n\
# For a project mostly in C, the following would be a good set of\n\
# exclude patterns (uncomment them if you want to use them):\n\
# *.[oa]\n\
# *~\n";

/// Branch used when neither `-b` nor `init.defaultBranch` is set.
const DEFAULT_BRANCH: &str = "master";

/// Directories every initialized repository contains (sample hooks are intentionally absent).
const LAYOUT_DIRS: &[&[u8]] = &[
    b"hooks",
    b"info",
    b"objects/info",
    b"objects/pack",
    b"refs/heads",
    b"refs/tags",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Options for [`init`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOptions {
    /// Branch name for `HEAD`; `None` reads `init.defaultBranch` and falls back to `master`.
    pub initial_branch: Option<String>,
    /// Requested object format; `None` means SHA-1 on a fresh repository.
    pub object_format: Option<ObjectFormat>,
    /// Capture the initial `.git/git2/` recovery baseline after creation.
    pub adopt: bool,
    /// Per-file capture limit used when adopting.
    pub max_file_bytes: u64,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            initial_branch: None,
            object_format: None,
            adopt: false,
            max_file_bytes: 100 * 1024 * 1024,
        }
    }
}

/// Summary of a successful [`init`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitOutcome {
    /// Absolute Git metadata directory (usually `<workdir>/.git`).
    pub git_dir: PathBuf,
    /// True when an existing repository was reinitialized instead of created.
    pub reinitialized: bool,
    /// The initial recovery baseline, when adoption ran.
    pub adoption: Option<Adoption>,
}

/// Create or reinitialize a Git repository without running `git`.
///
/// Missing worktree directories are created along with a byte-compatible Git metadata layout.
/// Git's sample hook scripts are intentionally not copied: `hooks/` is created empty. When
/// `options.adopt` is set, the new (or previously unadopted) repository also receives its
/// `.git/git2/` recovery baseline.
///
/// # Errors
///
/// Returns an error before writing anything for unsupported states: a destination that is not a
/// directory or is a symlink, a `.git` entry that is a file or symlink, an invalid branch name,
/// an object format that differs from an existing repository's, or an invalid capture policy.
pub fn init(directory: &Path, options: &InitOptions) -> Result<InitOutcome> {
    if options.adopt {
        AdoptOptions {
            max_file_bytes: options.max_file_bytes,
        }
        .validate()?;
    }

    if let Ok(metadata) = fs::symlink_metadata(directory)
        && metadata.file_type().is_symlink()
    {
        return Err(Error::UnsupportedRepository(format!(
            "initialization path {} is a symbolic link",
            directory.display()
        )));
    }
    // Resolve symlinked parents before creating anything so no write travels through a link.
    let directory = resolve_destination(directory)?;
    let directory = directory.as_path();

    let destination_exists = match fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(Error::UnsupportedRepository(format!(
                "initialization path {} is a symbolic link",
                directory.display()
            )));
        }
        Ok(metadata) if metadata.is_dir() => true,
        Ok(metadata) if metadata.is_file() => {
            return Err(Error::UnsupportedRepository(format!(
                "initialization path {} is an existing regular file",
                directory.display()
            )));
        }
        Ok(_) => {
            return Err(Error::UnsupportedRepository(format!(
                "initialization path {} is not a directory",
                directory.display()
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };

    let dot_git = directory.join(".git");
    let existing_git_dir = if destination_exists {
        match fs::symlink_metadata(&dot_git) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::UnsupportedRepository(format!(
                    "{} is a symbolic link; refusing to initialize through it",
                    dot_git.display()
                )));
            }
            Ok(metadata) if metadata.is_file() => {
                return Err(Error::UnsupportedRepository(format!(
                    "{} is a file; refusing to initialize into it",
                    dot_git.display()
                )));
            }
            Ok(metadata) if metadata.is_dir() => true,
            Ok(_) => {
                return Err(Error::UnsupportedRepository(format!(
                    "{} is not a directory",
                    dot_git.display()
                )));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        }
    } else {
        false
    };

    if existing_git_dir {
        reinitialize(directory, &dot_git, options)
    } else {
        create(directory, &dot_git, options)
    }
}

fn create(workdir: &Path, git_dir: &Path, options: &InitOptions) -> Result<InitOutcome> {
    let branch = resolve_branch(options.initial_branch.as_deref())?;
    let format = options.object_format.unwrap_or(ObjectFormat::Sha1);

    create_directory_chain(workdir)?;
    fs::create_dir(git_dir)?;
    sync_directory(workdir)?;

    let root = CheckedRoot::open(git_dir)?;
    write_layout(&root, Some(&branch), format, git_dir)?;
    sync_directory(git_dir)?;

    let adoption = match adopt_if_requested(workdir, options) {
        Ok(adoption) => adoption,
        Err(error) => {
            // This call created `.git`; leaving a half-initialized repository after a
            // reported failure would hide the partial mutation from the caller. Only remove
            // a real directory: `remove_dir_all` never follows a swapped-in symlink.
            match fs::symlink_metadata(git_dir) {
                Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(git_dir)?,
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            sync_directory(workdir)?;
            return Err(error);
        }
    };
    Ok(InitOutcome {
        git_dir: fs::canonicalize(git_dir)?,
        reinitialized: false,
        adoption,
    })
}

fn reinitialize(workdir: &Path, git_dir: &Path, options: &InitOptions) -> Result<InitOutcome> {
    let format = match gix::open(git_dir) {
        Ok(repository) => {
            if repository.workdir().is_none() || repository.is_bare() {
                return Err(Error::UnsupportedRepository(
                    "bare repositories are not supported".to_owned(),
                ));
            }
            let format = ObjectFormat::from_gix(repository.object_hash())?;
            if let Some(requested) = options.object_format
                && requested != format
            {
                return Err(Error::UnsupportedRepository(format!(
                    "attempt to reinitialize repository with a different object format \
                     (existing {format}, requested {requested})"
                )));
            }
            format
        }
        // Git happily (re)initializes an existing `.git` directory that has no usable HEAD
        // or is otherwise incomplete, so a failed discovery is not by itself a refusal.
        Err(_) => existing_format(git_dir, options.object_format)?,
    };

    let root = CheckedRoot::open(git_dir)?;
    let branch = if root.entry_kind(b"HEAD")?.is_none() {
        Some(resolve_branch(options.initial_branch.as_deref())?)
    } else {
        None
    };
    write_layout(&root, branch.as_deref(), format, git_dir)?;
    sync_directory(git_dir)?;

    let adoption = adopt_if_requested(workdir, options)?;
    Ok(InitOutcome {
        git_dir: fs::canonicalize(git_dir)?,
        reinitialized: true,
        adoption,
    })
}

/// Read the object format declared by an existing but not-yet-discoverable Git directory.
fn existing_format(git_dir: &Path, requested: Option<ObjectFormat>) -> Result<ObjectFormat> {
    let declared = gix::config::File::from_git_dir(git_dir.to_path_buf())
        .ok()
        .and_then(|config| {
            config
                .string("extensions.objectformat")
                .and_then(|value| value.to_str().ok().map(str::to_ascii_lowercase))
        });
    let format = match declared.as_deref() {
        Some("sha256") => ObjectFormat::Sha256,
        Some("sha1") | None => ObjectFormat::Sha1,
        Some(other) => {
            return Err(Error::UnsupportedRepository(format!(
                "unsupported extensions.objectFormat {other:?} in {}",
                git_dir.join("config").display()
            )));
        }
    };
    if let Some(requested) = requested
        && requested != format
    {
        return Err(Error::UnsupportedRepository(format!(
            "attempt to reinitialize repository with a different object format \
             (existing {format}, requested {requested})"
        )));
    }
    Ok(format)
}

fn resolve_branch(explicit: Option<&str>) -> Result<String> {
    let branch = if let Some(branch) = explicit {
        branch.to_owned()
    } else {
        let config = gix::config::File::from_globals().map_err(|error| {
            Error::Gix(format!(
                "could not read global configuration for init.defaultBranch: {error}"
            ))
        })?;
        match config.string("init.defaultBranch") {
            Some(value) => value
                .to_str()
                .map_err(|_| {
                    Error::UnsupportedRepository("init.defaultBranch is not valid UTF-8".to_owned())
                })?
                .to_owned(),
            None => DEFAULT_BRANCH.to_owned(),
        }
    };
    validate_short_ref_name("branch", &branch, "refs/heads/")?;
    Ok(branch)
}

fn write_layout(
    root: &CheckedRoot,
    branch: Option<&str>,
    format: ObjectFormat,
    git_dir: &Path,
) -> Result<()> {
    let public_dir_mode = Mode::RWXU | Mode::RGRP | Mode::XGRP | Mode::ROTH | Mode::XOTH;
    for directory in LAYOUT_DIRS {
        root.ensure_dir_with_mode(directory, public_dir_mode)?;
    }

    if root.entry_kind(b"config")?.is_none() {
        let filemode = probe_filemode(git_dir);
        write_missing(root, b"config", &config_bytes(format, filemode))?;
    }
    write_missing(root, b"description", DEFAULT_DESCRIPTION)?;
    write_missing(root, b"info/exclude", DEFAULT_EXCLUDE)?;
    if let Some(branch) = branch {
        write_missing(
            root,
            b"HEAD",
            format!("ref: refs/heads/{branch}\n").as_bytes(),
        )?;
    }
    Ok(())
}

fn write_missing(root: &CheckedRoot, path: &[u8], bytes: &[u8]) -> Result<()> {
    if root.entry_kind(path)?.is_some() {
        return Ok(());
    }
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(".git2-init-tmp-{}-{counter}", std::process::id());
    root.write_new_file_atomic(path, bytes, &temp_name)
}

fn config_bytes(format: ObjectFormat, filemode: bool) -> Vec<u8> {
    let mut config = Vec::new();
    if format == ObjectFormat::Sha256 {
        config.extend_from_slice(b"[extensions]\n\tobjectformat = sha256\n");
    }
    config.extend_from_slice(b"[core]\n");
    let version = match format {
        ObjectFormat::Sha1 => 0,
        ObjectFormat::Sha256 => 1,
    };
    config.extend_from_slice(format!("\trepositoryformatversion = {version}\n").as_bytes());
    config.extend_from_slice(format!("\tfilemode = {filemode}\n").as_bytes());
    config.extend_from_slice(b"\tbare = false\n\tlogallrefupdates = true\n");
    config
}

/// Probe whether this filesystem keeps the executable bit, like Git's initialization probe.
pub(crate) fn probe_filemode(git_dir: &Path) -> bool {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let path = git_dir.join(format!(
        ".git2-init-filemode-{}-{counter}",
        std::process::id()
    ));
    let probe = (|| -> io::Result<bool> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
        let metadata = file.metadata()?;
        Ok(metadata.permissions().mode() & 0o100 != 0)
    })();
    let _ = fs::remove_file(&path);
    let _ = sync_directory(git_dir);
    probe.unwrap_or(false)
}

fn adopt_if_requested(workdir: &Path, options: &InitOptions) -> Result<Option<Adoption>> {
    if !options.adopt {
        return Ok(None);
    }
    let git_dir = workdir.join(".git");
    if RecoveryStore::exists(&git_dir)? {
        return Ok(None);
    }
    let repository = LocalRepository::discover(workdir)?;
    Ok(Some(repository.adopt(AdoptOptions {
        max_file_bytes: options.max_file_bytes,
    })?))
}

fn sync_directory(path: &Path) -> Result<()> {
    let directory = File::open(path)?;
    directory.sync_all()?;
    Ok(())
}

/// Resolve symlinked existing ancestors while keeping missing trailing components.
fn resolve_destination(path: &Path) -> Result<PathBuf> {
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        match fs::symlink_metadata(current) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = current.parent() else {
                    return Ok(path.to_path_buf());
                };
                missing.push(
                    current
                        .file_name()
                        .map_or_else(|| std::ffi::OsString::from(".."), ToOwned::to_owned),
                );
                current = if parent.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    parent
                };
            }
            Err(error) => return Err(error.into()),
        }
    }
    let mut resolved = fs::canonicalize(current)?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

/// Create `path` and missing parents, refusing existing symlinks or non-directories.
fn create_directory_chain(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::UnsupportedRepository(
            format!("initialization path {} is a symbolic link", path.display()),
        )),
        Ok(_) => Err(Error::UnsupportedRepository(format!(
            "initialization path {} is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_directory_chain(parent)?;
            }
            match fs::create_dir(path) {
                Ok(()) => {
                    if let Some(parent) = path.parent()
                        && !parent.as_os_str().is_empty()
                    {
                        sync_directory(parent)?;
                    }
                    Ok(())
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    if fs::symlink_metadata(path)?.is_dir() {
                        Ok(())
                    } else {
                        Err(Error::UnsupportedRepository(format!(
                            "initialization path {} appeared concurrently and is not a directory",
                            path.display()
                        )))
                    }
                }
                Err(error) => Err(error.into()),
            }
        }
        Err(error) => Err(error.into()),
    }
}
