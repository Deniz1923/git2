use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    command.output().expect("run git2")
}

fn git2_with_global(directory: &Path, arguments: &[&str], global: &Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", global);
    command.output().expect("run git2")
}

fn git2_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    command.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("Git must be installed for init CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("Git must be installed for init CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn init_prints_git_style_lines_and_adopts() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("repo");
    let output = git2(root.path(), &["init", "-b", "main", "repo"]);
    assert!(output.status.success(), "init failed: {}", stderr(&output));

    let git_dir = fs::canonicalize(destination.join(".git")).unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let mut lines = stdout.lines();
    assert_eq!(
        lines.next().unwrap(),
        format!("Initialized empty Git repository in {}/", git_dir.display())
    );
    let adopted = lines.next().unwrap();
    let (prefix, view) = adopted.rsplit_once(" as view ").unwrap();
    assert_eq!(prefix, "adopted 0 files (0 bytes)");
    assert_eq!(view.len(), 64);
    assert!(view.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(lines.next(), None);

    assert_eq!(
        fs::read(destination.join(".git/HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert!(destination.join(".git/git2/HEAD").is_file());
    git(&destination, &["fsck", "--full", "--strict"]);
}

#[test]
fn no_adopt_and_quiet_control_output_and_the_sidecar() {
    let root = tempfile::tempdir().unwrap();

    let no_adopt = git2(root.path(), &["init", "--no-adopt", "-q", "plain"]);
    assert!(no_adopt.status.success(), "{}", stderr(&no_adopt));
    assert!(no_adopt.stdout.is_empty());
    assert!(no_adopt.stderr.is_empty());
    assert!(!root.path().join("plain/.git/git2").exists());

    let quiet = git2(root.path(), &["init", "-q", "quiet"]);
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert!(quiet.stdout.is_empty());
    assert!(quiet.stderr.is_empty());
    assert!(root.path().join("quiet/.git/git2/HEAD").is_file());

    let current = tempfile::tempdir().unwrap();
    let output = git2(current.path(), &["init", "-q", "-b", "main"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(output.stdout.is_empty());
    assert_eq!(
        fs::read(current.path().join(".git/HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );
    assert!(current.path().join(".git/git2/HEAD").is_file());
}

#[test]
fn reinit_prints_reinitialized_and_warns_about_initial_branch() {
    let root = tempfile::tempdir().unwrap();
    let destination = root.path().join("repo");
    assert!(
        git2(root.path(), &["init", "-q", "-b", "main", "repo"])
            .status
            .success()
    );

    let output = git2(root.path(), &["init", "-b", "other", "repo"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let git_dir = fs::canonicalize(destination.join(".git")).unwrap();
    assert_eq!(
        stderr(&output),
        "warning: re-init: ignored --initial-branch=other\n"
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!(
            "Reinitialized existing Git repository in {}/\n",
            git_dir.display()
        )
    );
    assert_eq!(
        fs::read(destination.join(".git/HEAD")).unwrap(),
        b"ref: refs/heads/main\n"
    );

    let quiet = git2(root.path(), &["init", "-q", "-b", "other", "repo"]);
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert!(quiet.stdout.is_empty());
    assert_eq!(
        stderr(&quiet),
        "warning: re-init: ignored --initial-branch=other\n"
    );

    let plain = git2(root.path(), &["init", "repo"]);
    assert!(plain.status.success(), "{}", stderr(&plain));
    assert!(plain.stderr.is_empty());
    assert_eq!(
        String::from_utf8(plain.stdout).unwrap(),
        format!(
            "Reinitialized existing Git repository in {}/\n",
            git_dir.display()
        )
    );
}

#[test]
fn unsupported_features_and_unsafe_targets_are_refused_before_writes() {
    let root = tempfile::tempdir().unwrap();
    for arguments in [
        vec!["init", "--bare", "dest"],
        vec!["init", "--template", "template", "dest"],
        vec!["init", "--separate-git-dir", "gitdir", "dest"],
        vec!["init", "--shared", "dest"],
        vec!["init", "--shared=group", "dest"],
    ] {
        let output = git2(root.path(), &arguments);
        assert!(
            !output.status.success(),
            "{arguments:?} unexpectedly succeeded"
        );
        assert!(
            stderr(&output).contains("not supported"),
            "{arguments:?}: {}",
            stderr(&output)
        );
        assert!(
            !root.path().join("dest").exists(),
            "{arguments:?} wrote a destination"
        );
    }

    let file = root.path().join("regular");
    fs::write(&file, b"keep\n").unwrap();
    let output = git2(root.path(), &["init", "regular"]);
    assert!(!output.status.success());
    assert_eq!(fs::read(&file).unwrap(), b"keep\n");

    let git_file = root.path().join("git-file");
    fs::create_dir(&git_file).unwrap();
    fs::write(git_file.join(".git"), b"gitdir: elsewhere\n").unwrap();
    let output = git2(root.path(), &["init", "git-file"]);
    assert!(!output.status.success());
    assert_eq!(
        fs::read(git_file.join(".git")).unwrap(),
        b"gitdir: elsewhere\n"
    );
    assert_eq!(fs::read_dir(&git_file).unwrap().count(), 1);

    let git_link = root.path().join("git-link");
    let target = root.path().join("target");
    fs::create_dir(&git_link).unwrap();
    fs::create_dir(&target).unwrap();
    symlink(&target, git_link.join(".git")).unwrap();
    let output = git2(root.path(), &["init", "git-link"]);
    assert!(!output.status.success());
    assert_eq!(fs::read_dir(&target).unwrap().count(), 0);

    let invalid = root.path().join("invalid-branch");
    let output = git2(root.path(), &["init", "-b", "bad..name", "invalid-branch"]);
    assert!(!output.status.success());
    assert!(!invalid.exists());

    let sha256 = root.path().join("sha256");
    let output = git2(
        root.path(),
        &["init", "-q", "--object-format=sha256", "sha256"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let config = fs::read(sha256.join(".git/config")).unwrap();
    let output = git2(root.path(), &["init", "--object-format=sha1", "sha256"]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("different object format"));
    assert_eq!(fs::read(sha256.join(".git/config")).unwrap(), config);
}

#[test]
fn default_branch_uses_global_config_and_dash_b_wins() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("global-config");
    fs::write(&config, b"[init]\n\tdefaultBranch = trunk\n").unwrap();

    let output = git2_with_global(root.path(), &["init", "trunk-repo"], &config);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read(root.path().join("trunk-repo/.git/HEAD")).unwrap(),
        b"ref: refs/heads/trunk\n"
    );

    let output = git2_with_global(root.path(), &["init", "-b", "feat", "feat-repo"], &config);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        fs::read(root.path().join("feat-repo/.git/HEAD")).unwrap(),
        b"ref: refs/heads/feat\n"
    );

    fs::write(&config, b"[init]\n\tdefaultBranch = bad..name\n").unwrap();
    let output = git2_with_global(root.path(), &["init", "invalid-repo"], &config);
    assert!(!output.status.success());
    assert!(!root.path().join("invalid-repo").exists());
}

#[test]
fn init_accepts_byte_unsafe_directory_arguments() {
    let root = tempfile::tempdir().unwrap();
    let names: [&OsStr; 5] = [
        OsStr::new("with space"),
        OsStr::new("with\ttab"),
        OsStr::from_bytes(b"line\nbreak"),
        OsStr::new("-leading-dash"),
        OsStr::from_bytes(b"non-utf8-\xff"),
    ];
    for name in names {
        let arguments: [&OsStr; 5] = [
            OsStr::new("init"),
            OsStr::new("-b"),
            OsStr::new("main"),
            OsStr::new("--"),
            name,
        ];
        let output = git2_os(root.path(), &arguments);
        assert!(
            output.status.success(),
            "{name:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let name_bytes = name.as_bytes();
        assert!(
            output
                .stdout
                .windows(name_bytes.len())
                .any(|window| window == name_bytes),
            "init output must preserve raw path bytes for {name:?}"
        );
        let destination = root.path().join(name);
        assert_eq!(
            fs::read(destination.join(".git/HEAD")).unwrap(),
            b"ref: refs/heads/main\n"
        );
        let status = git_os(
            &destination,
            &[OsStr::new("status"), OsStr::new("--porcelain=v1")],
        );
        assert!(status.stdout.is_empty(), "{name:?}");
    }

    // A relative path that is just the OsString form of an existing nested path.
    let nested = root.path().join(OsString::from("nested/child"));
    let output = git2_os(
        root.path(),
        &[
            OsStr::new("init"),
            OsStr::new("-q"),
            OsStr::new("nested/child"),
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(nested.join(".git/HEAD").is_file());
    assert!(nested.join(".git/git2/HEAD").is_file());
}

#[test]
fn reinitializes_an_existing_git_directory_without_a_valid_head() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    fs::create_dir(ours.path().join(".git")).unwrap();
    fs::create_dir(theirs.path().join(".git")).unwrap();

    let output = git2(ours.path(), &["init", "--no-adopt", "-q"]);
    assert!(output.status.success(), "{}", stderr(&output));
    git(theirs.path(), &["init", "--quiet", "."]);
    assert!(ours.path().join(".git/HEAD").is_file());
    assert!(ours.path().join(".git/config").is_file());
    assert_eq!(
        fs::read(ours.path().join(".git/HEAD")).unwrap(),
        fs::read(theirs.path().join(".git/HEAD")).unwrap()
    );
    assert_eq!(
        fs::read(ours.path().join(".git/config")).unwrap(),
        fs::read(theirs.path().join(".git/config")).unwrap()
    );
    let status = git(ours.path(), &["status", "--porcelain=v1"]);
    assert!(status.stdout.is_empty());
}

#[test]
fn creates_a_new_destination_below_a_symlinked_parent() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("real")).unwrap();
    symlink("real", root.path().join("link")).unwrap();

    let output = git2(root.path(), &["init", "--no-adopt", "-q", "link/new"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(root.path().join("real/new/.git/HEAD").is_file());
    let status = git(
        root.path().join("real/new").as_path(),
        &["status", "--porcelain=v1"],
    );
    assert!(status.stdout.is_empty());
}
