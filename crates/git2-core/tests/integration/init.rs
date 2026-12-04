use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::commit;
use git2_core::init::{self, InitOptions};
use git2_core::log::{self, LogOptions};
use git2_core::object::ObjectFormat;
use git2_core::repository::LocalRepository;
use git2_core::stage;

const CHILD_ROOT: &str = "GIT2_INIT_TEST_CHILD_ROOT";
const CHILD_BRANCH: &str = "GIT2_INIT_TEST_CHILD_BRANCH";

fn git_command(directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid");
    command
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_command(directory, arguments)
        .output()
        .expect("Git must be installed for init tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn options(branch: &str) -> InitOptions {
    InitOptions {
        initial_branch: Some(branch.to_owned()),
        adopt: true,
        ..InitOptions::default()
    }
}

fn contents(path: &Path) -> Vec<u8> {
    fs::read(path).unwrap()
}

/// Compare the durable metadata tree, ignoring the private sidecar and Git's sample hooks.
fn metadata_tree(git_dir: &Path) -> Vec<(String, bool, Vec<u8>)> {
    fn walk(root: &Path, relative: &str, output: &mut Vec<(String, bool, Vec<u8>)>) {
        let directory = if relative.is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        let mut entries: Vec<_> = fs::read_dir(&directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if path == "git2" || path.starts_with("git2/") {
                continue;
            }
            if path.starts_with("hooks/") && path.ends_with(".sample") {
                continue;
            }
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                output.push((path.clone(), true, Vec::new()));
                walk(root, &path, output);
            } else {
                output.push((path, false, fs::read(entry.path()).unwrap()));
            }
        }
    }

    let mut output = Vec::new();
    walk(git_dir, "", &mut output);
    output
}

fn set_identity(workdir: &Path) {
    let config = workdir.join(".git/config");
    let mut bytes = fs::read(&config).unwrap();
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    bytes.extend_from_slice(b"[user]\n\tname = git2 test\n\temail = git2@example.invalid\n");
    fs::write(config, bytes).unwrap();
}

fn snapshot(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, directory: &Path, output: &mut Vec<(PathBuf, Vec<u8>)>) {
        let mut entries: Vec<_> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let metadata = entry.metadata().unwrap();
            if metadata.is_dir() {
                walk(root, &path, output);
            } else {
                output.push((
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut output = Vec::new();
    if root.exists() {
        walk(root, root, &mut output);
    }
    output
}

#[test]
fn init_matches_git_metadata_and_yields_a_working_repository() {
    let oracle = tempfile::tempdir().unwrap();
    let ours = tempfile::tempdir().unwrap();
    git(oracle.path(), &["init", "--quiet", "-b", "main"]);

    let outcome = init::init(ours.path(), &options("main")).unwrap();
    assert!(!outcome.reinitialized);
    assert!(outcome.adoption.is_some());
    assert!(ours.path().join(".git/git2/HEAD").is_file());

    let oracle_git = oracle.path().join(".git");
    let our_git = ours.path().join(".git");
    assert_eq!(metadata_tree(&oracle_git), metadata_tree(&our_git));
    assert_eq!(
        contents(&oracle_git.join("HEAD")),
        contents(&our_git.join("HEAD"))
    );
    assert_eq!(
        contents(&oracle_git.join("config")),
        contents(&our_git.join("config"))
    );
    assert_eq!(
        contents(&oracle_git.join("description")),
        contents(&our_git.join("description"))
    );
    assert_eq!(
        contents(&oracle_git.join("info/exclude")),
        contents(&our_git.join("info/exclude"))
    );

    git(ours.path(), &["fsck", "--full", "--strict"]);
    assert!(
        git(ours.path(), &["status", "--porcelain=v1"])
            .stdout
            .is_empty()
    );

    set_identity(ours.path());
    fs::write(ours.path().join("hello.txt"), b"hello from git2 init\n").unwrap();
    let repository = LocalRepository::discover(ours.path()).unwrap();
    stage::apply(&repository, ours.path(), true, &[]).unwrap();
    commit::apply(&repository, "initial commit").unwrap();

    let entries = log::walk(&repository, LogOptions::default()).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        git(ours.path(), &["log", "-1", "--format=%s"]).stdout,
        b"initial commit\n"
    );
    assert_eq!(
        git(ours.path(), &["status", "--porcelain=v1", "-z"]).stdout,
        Vec::<u8>::new()
    );
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn init_sha256_matches_git_and_is_usable() {
    let oracle = tempfile::tempdir().unwrap();
    let ours = tempfile::tempdir().unwrap();
    git(
        oracle.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha256"],
    );

    let init_options = InitOptions {
        object_format: Some(ObjectFormat::Sha256),
        ..options("main")
    };
    let outcome = init::init(ours.path(), &init_options).unwrap();
    assert!(outcome.adoption.is_some());

    let oracle_git = oracle.path().join(".git");
    let our_git = ours.path().join(".git");
    assert_eq!(metadata_tree(&oracle_git), metadata_tree(&our_git));
    assert_eq!(
        contents(&oracle_git.join("config")),
        contents(&our_git.join("config"))
    );
    let config = contents(&our_git.join("config"));
    assert!(config.starts_with(b"[extensions]\n\tobjectformat = sha256\n"));
    let version_line = b"\trepositoryformatversion = 1";
    assert!(
        config
            .windows(version_line.len())
            .any(|window| window == version_line)
    );

    assert_eq!(
        git(ours.path(), &["rev-parse", "--show-object-format"]).stdout,
        b"sha256\n"
    );
    git(ours.path(), &["fsck", "--full", "--strict"]);
    let repository = LocalRepository::discover(ours.path()).unwrap();
    assert_eq!(repository.object_format(), ObjectFormat::Sha256);
}

#[test]
fn init_default_branch_reads_global_config_and_dash_b_wins() {
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        let init_options = InitOptions {
            initial_branch: std::env::var(CHILD_BRANCH).ok(),
            ..InitOptions::default()
        };
        init::init(Path::new(&root), &init_options).unwrap();
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let config = directory.path().join("global-config");
    fs::write(&config, b"[init]\n\tdefaultBranch = trunk\n").unwrap();

    let from_global = directory.path().join("from-global");
    let child = run_child(&from_global, &config, None);
    assert!(
        child.status.success(),
        "child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(
        from_global.join(".git/HEAD").is_file(),
        "child did not create {}:\nstdout:\n{}\nstderr:\n{}",
        from_global.display(),
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(
        contents(&from_global.join(".git/HEAD")),
        b"ref: refs/heads/trunk\n"
    );

    let explicit = directory.path().join("explicit");
    assert!(run_child(&explicit, &config, Some("feat")).status.success());
    assert_eq!(
        contents(&explicit.join(".git/HEAD")),
        b"ref: refs/heads/feat\n"
    );

    let master = directory.path().join("master");
    assert!(
        run_child(&master, Path::new("/dev/null"), None)
            .status
            .success()
    );
    assert_eq!(
        contents(&master.join(".git/HEAD")),
        b"ref: refs/heads/master\n"
    );

    let invalid_config = directory.path().join("invalid-config");
    fs::write(&invalid_config, b"[init]\n\tdefaultBranch = bad..name\n").unwrap();
    let invalid = directory.path().join("invalid");
    let output = run_child(&invalid, &invalid_config, None);
    assert!(!output.status.success());
    assert!(!invalid.exists(), "refusal must not create the destination");
}

fn run_child(root: &Path, config: &Path, branch: Option<&str>) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "init::init_default_branch_reads_global_config_and_dash_b_wins",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("GIT_CONFIG_GLOBAL", config)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(CHILD_ROOT, root);
    if let Some(branch) = branch {
        command.env(CHILD_BRANCH, branch);
    }
    command.output().unwrap()
}

#[test]
fn reinit_adopts_an_existing_unadopted_repository_unless_no_adopt() {
    let adopted = tempfile::tempdir().unwrap();
    git(adopted.path(), &["init", "--quiet", "-b", "main"]);
    let outcome = init::init(adopted.path(), &options("main")).unwrap();
    assert!(outcome.reinitialized);
    assert!(outcome.adoption.is_some());
    assert!(adopted.path().join(".git/git2/HEAD").is_file());

    let plain = tempfile::tempdir().unwrap();
    git(plain.path(), &["init", "--quiet", "-b", "main"]);
    let outcome = init::init(
        plain.path(),
        &InitOptions {
            adopt: false,
            ..options("main")
        },
    )
    .unwrap();
    assert!(outcome.reinitialized);
    assert!(outcome.adoption.is_none());
    assert!(!plain.path().join(".git/git2").exists());
}

#[test]
fn reinit_preserves_existing_metadata_and_keeps_the_sidecar() {
    let directory = tempfile::tempdir().unwrap();
    let first = init::init(directory.path(), &options("main")).unwrap();
    assert!(!first.reinitialized);
    let operation = first
        .adoption
        .as_ref()
        .expect("first init adopts")
        .operation_id;

    let head_path = directory.path().join(".git/HEAD");
    let config_path = directory.path().join(".git/config");
    let head_before = contents(&head_path);
    let config_before = contents(&config_path);
    let head_meta = fs::metadata(&head_path).unwrap();
    let config_meta = fs::metadata(&config_path).unwrap();

    let second = init::init(directory.path(), &options("other")).unwrap();
    assert!(second.reinitialized);
    assert!(second.adoption.is_none(), "existing sidecar must be kept");
    assert_eq!(contents(&head_path), head_before);
    assert_eq!(contents(&config_path), config_before);
    assert_eq!(fs::metadata(&head_path).unwrap().ino(), head_meta.ino());
    assert_eq!(fs::metadata(&config_path).unwrap().ino(), config_meta.ino());

    let repository = LocalRepository::discover(directory.path()).unwrap();
    let recovery = git2_core::transaction::RecoveryRepository::open(directory.path()).unwrap();
    assert_eq!(recovery.store().head().unwrap(), operation);
    assert_eq!(repository.object_format(), ObjectFormat::Sha1);
}

#[test]
fn refusals_write_nothing() {
    // A destination that is an existing regular file.
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("regular");
    fs::write(&file, b"keep me\n").unwrap();
    let error = init::init(&file, &options("main")).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "{error:?}"
    );
    assert_eq!(fs::read(&file).unwrap(), b"keep me\n");

    // A `.git` entry that is a file.
    let dot_git_file = directory.path().join("git-file");
    fs::create_dir(&dot_git_file).unwrap();
    fs::write(dot_git_file.join(".git"), b"gitdir: elsewhere\n").unwrap();
    let error = init::init(&dot_git_file, &options("main")).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "{error:?}"
    );
    assert_eq!(
        fs::read(dot_git_file.join(".git")).unwrap(),
        b"gitdir: elsewhere\n"
    );
    assert_eq!(fs::read_dir(&dot_git_file).unwrap().count(), 1);

    // A `.git` entry that is a symlink.
    let dot_git_symlink = directory.path().join("git-symlink");
    let target = directory.path().join("target");
    fs::create_dir(&dot_git_symlink).unwrap();
    fs::create_dir(&target).unwrap();
    symlink(&target, dot_git_symlink.join(".git")).unwrap();
    let error = init::init(&dot_git_symlink, &options("main")).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);

    // An invalid branch name must not create the destination.
    let invalid = directory.path().join("invalid-branch");
    let error = init::init(&invalid, &options("bad..name")).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "{error:?}"
    );
    assert!(!invalid.exists());

    // A different object format must leave the existing repository untouched.
    let sha256 = directory.path().join("sha256");
    let sha256_options = InitOptions {
        object_format: Some(ObjectFormat::Sha256),
        ..options("main")
    };
    init::init(&sha256, &sha256_options).unwrap();
    let before = snapshot(&sha256.join(".git"));
    let error = init::init(
        &sha256,
        &InitOptions {
            object_format: Some(ObjectFormat::Sha1),
            ..options("main")
        },
    )
    .unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "unexpected error: {error:?}"
    );
    assert!(
        error.to_string().contains("different object format"),
        "unexpected error: {error}"
    );
    assert_eq!(snapshot(&sha256.join(".git")), before);
}

#[test]
fn init_refuses_a_directory_that_is_a_symlink() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("target");
    fs::create_dir(&target).unwrap();
    let link = directory.path().join("link");
    symlink(&target, &link).unwrap();

    let error = init::init(&link, &options("main")).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "{error:?}"
    );
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);
}

#[test]
fn failed_adoption_removes_the_repository_it_created() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("too-big"), b"0123456789").unwrap();
    let options = InitOptions {
        adopt: true,
        max_file_bytes: 4,
        ..options("main")
    };
    let error = init::init(directory.path(), &options).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "{error:?}"
    );
    assert!(!directory.path().join(".git").exists());
    assert_eq!(
        fs::read(directory.path().join("too-big")).unwrap(),
        b"0123456789"
    );
}

#[test]
fn init_accepts_byte_unsafe_directory_names() {
    use std::os::unix::ffi::OsStrExt as _;

    let root = tempfile::tempdir().unwrap();
    for name in [
        OsStr::new("with space"),
        OsStr::new("-leading-dash"),
        OsStr::from_bytes(b"line\nbreak"),
        OsStr::from_bytes(b"non-utf8-\xff"),
    ] {
        let destination = root.path().join(name);
        let outcome = init::init(&destination, &options("main")).unwrap();
        assert!(outcome.git_dir.join("HEAD").is_file());
        let status = Command::new("git")
            .args(["status", "--porcelain=v1"])
            .current_dir(&destination)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "git status failed for {name:?}: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }
}
