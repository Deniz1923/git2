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
        .env("GIT_AUTHOR_NAME", "Rerere CLI")
        .env("GIT_AUTHOR_EMAIL", "rerere@example.invalid")
        .env("GIT_COMMITTER_NAME", "Rerere CLI")
        .env("GIT_COMMITTER_EMAIL", "rerere@example.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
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
        .env("GIT_AUTHOR_NAME", "Rerere CLI")
        .env("GIT_AUTHOR_EMAIL", "rerere@example.invalid")
        .env("GIT_COMMITTER_NAME", "Rerere CLI")
        .env("GIT_COMMITTER_EMAIL", "rerere@example.invalid");
    if empty_path {
        cmd.env("PATH", "");
    }
    cmd.output().expect("git2 must run")
}

#[test]
fn rerere_cli_subcommands_work_with_empty_path() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("rr-cli");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Rerere CLI"]);
    git(&work, &["config", "user.email", "rerere@example.invalid"]);
    git(&work, &["config", "rerere.enabled", "true"]);

    fs::write(work.join("a.txt"), b"top\nbase\nbottom\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("a.txt"), b"top\nside\nbottom\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "side"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("a.txt"), b"top\nmain\nbottom\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main"]);

    assert!(git2(&work, &["adopt"], true).status.success());

    let stop = git2(&work, &["merge", "side"], true);
    assert_eq!(stop.status.code(), Some(1));

    let status = git2(&work, &["rerere", "status"], true);
    assert!(status.status.success());
    assert_eq!(String::from_utf8_lossy(&status.stdout).trim(), "a.txt");

    let rem = git2(&work, &["rerere", "remaining"], true);
    assert!(rem.status.success());
    assert_eq!(String::from_utf8_lossy(&rem.stdout).trim(), "a.txt");

    // Edit to resolve, check `rerere diff` and `rerere remaining` (empty).
    fs::write(work.join("a.txt"), b"top\nresolved\nbottom\n").unwrap();
    let diff = git2(&work, &["rerere", "diff"], true);
    assert!(diff.status.success());
    assert!(String::from_utf8_lossy(&diff.stdout).contains("+resolved"));

    let rem2 = git2(&work, &["rerere", "remaining"], true);
    assert!(rem2.status.success());
    assert!(String::from_utf8_lossy(&rem2.stdout).trim().is_empty());

    assert!(git2(&work, &["add", "a.txt"], true).status.success());
    assert!(git2(&work, &["merge", "--continue"], true).status.success());

    // Undo and re-merge -> automatically resolved under PATH="".
    assert!(git2(&work, &["undo"], true).status.success());
    let stop2 = git2(&work, &["merge", "side"], true);
    assert_eq!(stop2.status.code(), Some(1));
    assert_eq!(
        fs::read_to_string(work.join("a.txt")).unwrap(),
        "top\nresolved\nbottom\n"
    );

    // `rerere forget` + `rerere clear` + `rerere gc` all succeed under PATH="".
    assert!(
        git2(&work, &["rerere", "forget", "a.txt"], true)
            .status
            .success()
    );
    assert!(git2(&work, &["rerere", "clear"], true).status.success());
    assert!(git2(&work, &["merge", "--abort"], true).status.success());
    assert!(git2(&work, &["rerere", "gc"], true).status.success());
}
