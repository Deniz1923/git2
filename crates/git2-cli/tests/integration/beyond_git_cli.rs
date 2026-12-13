use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Beyond CLI")
        .env("GIT_AUTHOR_EMAIL", "beyond@example.invalid")
        .env("GIT_COMMITTER_NAME", "Beyond CLI")
        .env("GIT_COMMITTER_EMAIL", "beyond@example.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn git2(dir: &Path, args: &[&str], empty_path: bool) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Beyond CLI")
        .env("GIT_AUTHOR_EMAIL", "beyond@example.invalid")
        .env("GIT_COMMITTER_NAME", "Beyond CLI")
        .env("GIT_COMMITTER_EMAIL", "beyond@example.invalid");
    if empty_path {
        cmd.env("PATH", "");
    }
    cmd.output().expect("git2 must run")
}

fn stdout(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
#[allow(clippy::too_many_lines)]
fn absorb_restack_split_squash_cli_json_and_empty_path() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("m33-cli");

    // Initialize completely offline with PATH="".
    let init = git2(root.path(), &["init", "-q", "-b", "main", "m33-cli"], true);
    assert!(
        init.status.success(),
        "{}",
        String::from_utf8_lossy(&init.stderr)
    );

    fs::write(
        work.join("doc.txt"),
        b"top\n1a\n1b\n1c\n\nbot\n2a\n2b\n2c\n",
    )
    .unwrap();
    assert!(git2(&work, &["add", "doc.txt"], true).status.success());
    assert!(
        git2(&work, &["commit", "-m", "base"], true)
            .status
            .success()
    );
    let base_oid = stdout(&work, &["rev-parse", "HEAD"]);

    // 1. Absorb CLI with `--dry-run --json` and `--and-rebase --json` under PATH="".
    fs::write(
        work.join("doc.txt"),
        b"top-c1\n1a\n1b\n1c\n\nbot\n2a\n2b\n2c\n",
    )
    .unwrap();
    assert!(git2(&work, &["add", "doc.txt"], true).status.success());
    assert!(
        git2(&work, &["commit", "-m", "edit top"], true)
            .status
            .success()
    );

    fs::write(
        work.join("doc.txt"),
        b"top-c1\n1a\n1b\n1c\n\nbot-c2\n2a\n2b\n2c\n",
    )
    .unwrap();
    assert!(git2(&work, &["add", "doc.txt"], true).status.success());
    assert!(
        git2(&work, &["commit", "-m", "edit bot"], true)
            .status
            .success()
    );

    fs::write(
        work.join("doc.txt"),
        b"top-fix\n1a\n1b\n1c\n\nbot-c2\n2a\n2b\n2c\n",
    )
    .unwrap();
    assert!(git2(&work, &["add", "doc.txt"], true).status.success());

    let dry = git2(
        &work,
        &["absorb", "--base", &base_oid, "--dry-run", "--json"],
        true,
    );
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let dry_str = String::from_utf8(dry.stdout).unwrap();
    assert!(dry_str.contains("\"schema_version\":1"));
    assert!(dry_str.contains("\"command\":\"absorb\""));
    assert!(dry_str.contains("\"dry_run\":true"));

    let abs = git2(
        &work,
        &["absorb", "--base", &base_oid, "--and-rebase", "--json"],
        true,
    );
    assert!(
        abs.status.success(),
        "{}",
        String::from_utf8_lossy(&abs.stderr)
    );
    let abs_str = String::from_utf8(abs.stdout).unwrap();
    assert!(abs_str.contains("\"ok\":true"));
    assert_eq!(
        stdout(&work, &["show", "HEAD~1:doc.txt"]).lines().next(),
        Some("top-fix")
    );

    // 2. Split + Squash CLI with `--json` under PATH="".
    fs::write(work.join("x.txt"), b"x\n").unwrap();
    fs::write(work.join("y.txt"), b"y\n").unwrap();
    assert!(
        git2(&work, &["add", "x.txt", "y.txt"], true)
            .status
            .success()
    );
    assert!(
        git2(&work, &["commit", "-m", "add xy"], true)
            .status
            .success()
    );

    let sp = git2(
        &work,
        &[
            "split",
            "--first-message",
            "only x",
            "--second-message",
            "only y",
            "--json",
            "x.txt",
        ],
        true,
    );
    assert!(
        sp.status.success(),
        "{}",
        String::from_utf8_lossy(&sp.stderr)
    );
    let split_json = String::from_utf8(sp.stdout).unwrap();
    assert!(split_json.contains("\"command\":\"split\""));
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "only y");
    assert_eq!(
        stdout(&work, &["log", "-1", "--format=%s", "HEAD~1"]),
        "only x"
    );

    let sq = git2(&work, &["squash", "-m", "squashed xy", "--json"], true);
    assert!(
        sq.status.success(),
        "{}",
        String::from_utf8_lossy(&sq.stderr)
    );
    let squash_json = String::from_utf8(sq.stdout).unwrap();
    assert!(squash_json.contains("\"command\":\"squash\""));
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "squashed xy");

    // 3. Restack CLI with `--dry-run --json`, execution under PATH="", and `git push --mirror` privacy!
    assert!(git2(&work, &["branch", "child"], true).status.success());
    assert!(git2(&work, &["switch", "child"], true).status.success());
    fs::write(work.join("child.txt"), b"child\n").unwrap();
    assert!(git2(&work, &["add", "child.txt"], true).status.success());
    assert!(
        git2(&work, &["commit", "-m", "child commit"], true)
            .status
            .success()
    );

    assert!(git2(&work, &["switch", "main"], true).status.success());
    fs::write(work.join("x.txt"), b"x-amended\n").unwrap();
    assert!(git2(&work, &["add", "x.txt"], true).status.success());
    assert!(
        git2(&work, &["commit", "--amend", "--no-edit"], true)
            .status
            .success()
    );

    let r_dry = git2(&work, &["restack", "--dry-run", "--json"], true);
    assert!(
        r_dry.status.success(),
        "{}",
        String::from_utf8_lossy(&r_dry.stderr)
    );
    let r_dry_str = String::from_utf8(r_dry.stdout).unwrap();
    assert!(r_dry_str.contains("\"command\":\"restack\""));
    assert!(r_dry_str.contains("\"dry_run\":true"));

    let r_run = git2(&work, &["restack", "--json"], true);
    assert!(
        r_run.status.success(),
        "{}",
        String::from_utf8_lossy(&r_run.stderr)
    );
    assert_eq!(stdout(&work, &["show", "child:x.txt"]), "x-amended");
    assert_eq!(
        stdout(&work, &["rev-parse", "child~1"]),
        stdout(&work, &["rev-parse", "main"])
    );

    // Verify zero custom ref namespaces leak on `git push --mirror`.
    let bare = root.path().join("mirror.git");
    git(
        root.path(),
        &["init", "--quiet", "--bare", bare.to_str().unwrap()],
    );
    git(
        &work,
        &["push", "--quiet", "--mirror", bare.to_str().unwrap()],
    );
    let mirror_refs = stdout(&bare, &["for-each-ref", "--format=%(refname)"]);
    assert!(!mirror_refs.contains("refs/git2"));
    assert!(!mirror_refs.contains("refs/stack"));
    git(&work, &["fsck", "--full", "--strict"]);
    git(&bare, &["fsck", "--full", "--strict"]);
}
