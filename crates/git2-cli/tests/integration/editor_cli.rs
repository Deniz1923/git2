use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

fn git2_isolated(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1800000000 +0000");
    for &(name, value) in envs {
        command.env(name, value);
    }
    command.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_isolated(directory, arguments, &[])
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Author")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "Committer")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1800000000 +0000")
        .output()
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Cfg"]);
    git(dir.path(), &["config", "user.email", "cfg@example.invalid"]);
    assert!(git2(dir.path(), &["adopt"]).status.success());
    dir
}

fn script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).unwrap()
}

fn head(dir: &Path) -> String {
    stdout(&git(dir, &["rev-parse", "HEAD"])).trim().to_owned()
}

fn index(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"]).stdout
}

#[test]
fn cli_editor_commit_amend_and_tag_end_to_end() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    assert!(git2(dir.path(), &["commit", "-m", "base"]).status.success());
    let base = head(dir.path());

    fs::write(dir.path().join("f.txt"), b"two\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let editor = script(
        dir.path(),
        "commit-editor.sh",
        "#!/bin/sh\nprintf 'editor commit\\n\\nbody   \\n# ignored\\n' > \"$1\"\n",
    );
    let committed = git2_isolated(
        dir.path(),
        &["commit"],
        &[("GIT_EDITOR", editor.to_str().unwrap())],
    );
    assert!(committed.status.success(), "{}", stderr(&committed));
    assert!(stdout(&committed).starts_with("committed "));
    let commit =
        String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(commit.ends_with("\n\neditor commit\n\nbody\n"), "{commit}");
    git(dir.path(), &["fsck", "--full", "--strict"]);

    // Undo restores the pre-editor commit and its staged bytes.
    let undone = git2(dir.path(), &["undo"]);
    assert!(undone.status.success(), "{}", stderr(&undone));
    assert_eq!(head(dir.path()), base);
    let status = git(dir.path(), &["status", "--porcelain=v1"]).stdout;
    assert!(status.starts_with(b"M  f.txt\n"), "{status:?}");

    // Amend with a true editor keeps the old message.
    let amend_editor = script(dir.path(), "true-editor.sh", "#!/bin/sh\nexit 0\n");
    let amended = git2_isolated(
        dir.path(),
        &["commit", "--amend"],
        &[("GIT_EDITOR", amend_editor.to_str().unwrap())],
    );
    assert!(amended.status.success(), "{}", stderr(&amended));
    let commit =
        String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(commit.ends_with("\n\nbase\n"), "{commit}");

    // Annotated tag with an editor message.
    let tag_editor = script(
        dir.path(),
        "tag-editor.sh",
        "#!/bin/sh\nprintf 'release notes\\n' > \"$1\"\n",
    );
    let tagged = git2_isolated(
        dir.path(),
        &["tag", "-a", "v1"],
        &[("GIT_EDITOR", tag_editor.to_str().unwrap())],
    );
    assert!(tagged.status.success(), "{}", stderr(&tagged));
    let tag = String::from_utf8(git(dir.path(), &["cat-file", "tag", "v1"]).stdout).unwrap();
    assert!(tag.ends_with("\n\nrelease notes\n"), "{tag}");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_editor_aborts_without_mutating_repository_state() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    assert!(git2(dir.path(), &["commit", "-m", "base"]).status.success());
    fs::write(dir.path().join("f.txt"), b"two\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let before_head = head(dir.path());
    let before_index = index(dir.path());

    let empty = script(dir.path(), "empty.sh", "#!/bin/sh\n: > \"$1\"\n");
    let aborted = git2_isolated(
        dir.path(),
        &["commit"],
        &[("GIT_EDITOR", empty.to_str().unwrap())],
    );
    assert_eq!(aborted.status.code(), Some(1), "{}", stderr(&aborted));
    assert!(
        stderr(&aborted).contains("Aborting commit due to empty commit message."),
        "{}",
        stderr(&aborted)
    );
    assert_eq!(head(dir.path()), before_head);
    assert_eq!(index(dir.path()), before_index);
    assert!(!dir.path().join(".git/git2/pending/active").exists());

    let failing = script(dir.path(), "fail.sh", "#!/bin/sh\nexit 4\n");
    let aborted = git2_isolated(
        dir.path(),
        &["commit"],
        &[("GIT_EDITOR", failing.to_str().unwrap())],
    );
    assert_eq!(aborted.status.code(), Some(1), "{}", stderr(&aborted));
    assert!(
        stderr(&aborted).contains("problem with the editor"),
        "{}",
        stderr(&aborted)
    );
    assert_eq!(head(dir.path()), before_head);
    assert_eq!(index(dir.path()), before_index);
    assert!(!dir.path().join(".git/git2/pending/active").exists());

    // Tag abort leaves no ref and no operation.
    let aborted = git2_isolated(
        dir.path(),
        &["tag", "-a", "v-empty"],
        &[("GIT_EDITOR", empty.to_str().unwrap())],
    );
    assert_eq!(aborted.status.code(), Some(1), "{}", stderr(&aborted));
    assert!(
        stderr(&aborted).contains("no tag message?"),
        "{}",
        stderr(&aborted)
    );
    assert!(
        !git(dir.path(), &["tag", "--list"])
            .stdout
            .windows(b"v-empty".len())
            .any(|window| window == b"v-empty")
    );
    assert!(!dir.path().join(".git/git2/pending/active").exists());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_message_flags_and_template_copying() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());

    let capture = dir.path().join("capture");
    let editor = script(
        dir.path(),
        "capture.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'copied\\n' > \"$1\"\n",
            capture.to_str().unwrap()
        ),
    );
    let committed = git2_isolated(
        dir.path(),
        &["commit", "-m", "preset", "-e"],
        &[("GIT_EDITOR", editor.to_str().unwrap())],
    );
    assert!(committed.status.success(), "{}", stderr(&committed));
    let template = fs::read(&capture).unwrap();
    assert!(template.starts_with(b"preset\n\n# Please enter the commit message"));
    let commit =
        String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(commit.ends_with("\n\ncopied\n"), "{commit}");

    // Repeated -m is joined by a blank line; -F reads stdin.
    fs::write(dir.path().join("f.txt"), b"two\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let repeated = git2(dir.path(), &["commit", "-m", "first", "-m", "second"]);
    assert!(repeated.status.success(), "{}", stderr(&repeated));
    let commit =
        String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(commit.ends_with("\n\nfirst\n\nsecond\n"), "{commit}");

    fs::write(dir.path().join("f.txt"), b"three\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(["commit", "-F", "-"])
        .current_dir(dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin message\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let commit =
        String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(commit.ends_with("\n\nstdin message\n"), "{commit}");

    // Tag -m prints no editor, while -m -e edits the raw message without comments.
    let tag_capture = dir.path().join("tag-capture");
    let tag_editor = script(
        dir.path(),
        "tag-capture.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'edited tag\\n' > \"$1\"\n",
            tag_capture.to_str().unwrap()
        ),
    );
    let tagged = git2_isolated(
        dir.path(),
        &["tag", "-a", "v1", "-m", "preset tag", "-e"],
        &[("GIT_EDITOR", tag_editor.to_str().unwrap())],
    );
    assert!(tagged.status.success(), "{}", stderr(&tagged));
    assert_eq!(fs::read(&tag_capture).unwrap(), b"preset tag\n");
    let tag = String::from_utf8(git(dir.path(), &["cat-file", "tag", "v1"]).stdout).unwrap();
    assert!(tag.ends_with("\n\nedited tag\n"), "{tag}");
    assert!(
        git2(dir.path(), &["tag", "-a", "v2", "-m", "no editor"])
            .status
            .success()
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[cfg(debug_assertions)]
#[test]
fn cli_editor_commit_recovers_from_failpoint() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    assert!(git2(dir.path(), &["add", "--all"]).status.success());
    let editor = script(
        dir.path(),
        "ed.sh",
        "#!/bin/sh\nprintf 'crash editor\\n' > \"$1\"\n",
    );
    let crashed = git2_isolated(
        dir.path(),
        &["commit"],
        &[
            ("GIT_EDITOR", editor.to_str().unwrap()),
            ("GIT2_TEST_FAILPOINT", "io:before_finalize"),
        ],
    );
    assert!(!crashed.status.success(), "{}", stderr(&crashed));
    assert!(dir.path().join(".git/git2/pending/active").is_file());
    let recovered = git2(dir.path(), &["recover"]);
    assert!(recovered.status.success(), "{}", stderr(&recovered));
    assert!(!dir.path().join(".git/git2/pending/active").exists());
    let commit =
        String::from_utf8(git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout).unwrap();
    assert!(commit.ends_with("\n\ncrash editor\n"), "{commit}");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
