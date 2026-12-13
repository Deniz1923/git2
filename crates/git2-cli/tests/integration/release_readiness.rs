use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Release Check")
        .env("GIT_AUTHOR_EMAIL", "release@example.invalid")
        .env("GIT_COMMITTER_NAME", "Release Check")
        .env("GIT_COMMITTER_EMAIL", "release@example.invalid");
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Release Check")
        .env("GIT_AUTHOR_EMAIL", "release@example.invalid")
        .env("GIT_COMMITTER_NAME", "Release Check")
        .env("GIT_COMMITTER_EMAIL", "release@example.invalid")
        .output()
        .expect("Git must be installed for release readiness tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn mirror_push_never_leaks_sidecar_refs_or_staged_only_objects() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("work");
    let bare = root.path().join("remote.git");
    fs::create_dir_all(&work).unwrap();

    git(&work, &["init", "--quiet", "-b", "main"]);
    git(
        root.path(),
        &["init", "--quiet", "--bare", bare.to_str().unwrap()],
    );
    fs::write(work.join("public.txt"), b"public v1\n").unwrap();
    git(&work, &["add", "public.txt"]);
    git(&work, &["commit", "--quiet", "-m", "public v1"]);

    assert!(git2(&work, &["adopt"], &[]).status.success());

    fs::write(work.join("public.txt"), b"public v2\n").unwrap();
    assert!(git2(&work, &["add", "public.txt"], &[]).status.success());
    assert!(
        git2(&work, &["commit", "-m", "public v2"], &[])
            .status
            .success()
    );
    assert!(git2(&work, &["checkpoint"], &[]).status.success());

    // Stage an uncommitted secret blob that should remain private in local recovery history,
    // then discard it via reset --hard HEAD~1 and undo/redo around it.
    let secret_payload = b"LOCAL_RECOVERY_ONLY_SECRET_DO_NOT_PUSH\n";
    fs::write(work.join("secret.txt"), secret_payload).unwrap();
    let secret_oid = String::from_utf8(git(&work, &["hash-object", "secret.txt"]).stdout).unwrap();
    let secret_oid = secret_oid.trim();

    assert!(git2(&work, &["add", "secret.txt"], &[]).status.success());
    assert!(
        git2(&work, &["reset", "--hard", "HEAD~1"], &[])
            .status
            .success()
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert!(
        git2(&work, &["reset", "--hard", "HEAD"], &[])
            .status
            .success()
    );

    let remote_url = bare.to_str().unwrap();
    git(&work, &["push", "--quiet", "--mirror", remote_url]);

    assert!(
        !bare.join("git2").exists(),
        "mirror push must never copy .git/git2/ into remote"
    );
    let refs = String::from_utf8(git(&bare, &["for-each-ref"]).stdout).unwrap();
    assert!(
        !refs.contains("refs/git2"),
        "remote refs must not contain git2 namespace:\n{refs}"
    );
    let check_secret = Command::new("git")
        .args(["cat-file", "-e", secret_oid])
        .current_dir(&bare)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        !check_secret.status.success(),
        "staged-only/recovery-only secret blob {secret_oid} leaked to bare remote on push --mirror"
    );
    git(&bare, &["fsck", "--full", "--strict"]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn empty_path_smoke_test_proves_zero_runtime_dependency_on_git() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Offline User"]);
    git(
        dir.path(),
        &["config", "user.email", "offline@example.invalid"],
    );
    fs::write(dir.path().join("v1.txt"), b"v1\n").unwrap();
    git(dir.path(), &["add", "v1.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "v1"]);

    let no_path = [("PATH", "")];

    let adopt = git2(dir.path(), &["adopt"], &no_path);
    assert!(
        adopt.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    let adopt_stdout = String::from_utf8(adopt.stdout).unwrap();
    let (_, baseline_view) = adopt_stdout.trim_end().rsplit_once(" as view ").unwrap();

    fs::write(dir.path().join("v1.txt"), b"v1 edited\n").unwrap();
    fs::write(dir.path().join("v2.txt"), b"v2 new\n").unwrap();

    let status = git2(dir.path(), &["status", "-z"], &no_path);
    assert!(
        status.status.success(),
        "status: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert_eq!(status.stdout, b" M v1.txt\0?? v2.txt\0");

    verify_offline_pathspecs(dir.path(), &no_path);

    // Interactive patch mode must run without spawning Git; EOF quits without staging.
    assert!(
        git2(dir.path(), &["add", "-p"], &no_path).status.success(),
        "add -p must work with no installed Git"
    );
    assert!(
        git2(dir.path(), &["restore", "-p"], &no_path)
            .status
            .success(),
        "restore -p must work with no installed Git"
    );

    assert!(
        git2(dir.path(), &["add", "--all"], &no_path)
            .status
            .success()
    );
    assert!(
        git2(dir.path(), &["commit", "-m", "offline commit"], &no_path)
            .status
            .success()
    );

    let log = git2(dir.path(), &["log", "-n", "5"], &no_path);
    assert!(
        log.status.success(),
        "log: {}",
        String::from_utf8_lossy(&log.stderr)
    );
    let log_str = String::from_utf8(log.stdout).unwrap();
    assert!(log_str.contains("offline commit"));
    assert!(log_str.contains("v1"));

    verify_offline_rich_log(dir.path(), &no_path);

    verify_offline_diff_show(dir.path(), &no_path);

    assert!(git2(dir.path(), &["checkpoint"], &no_path).status.success());
    assert!(
        git2(dir.path(), &["reset", "--hard", "HEAD~1"], &no_path)
            .status
            .success()
    );
    assert_eq!(fs::read(dir.path().join("v1.txt")).unwrap(), b"v1\n");
    assert!(!dir.path().join("v2.txt").exists());

    assert!(git2(dir.path(), &["undo"], &no_path).status.success());
    assert_eq!(fs::read(dir.path().join("v1.txt")).unwrap(), b"v1 edited\n");
    assert_eq!(fs::read(dir.path().join("v2.txt")).unwrap(), b"v2 new\n");

    verify_offline_redo(dir.path(), &no_path);

    verify_offline_clean(dir.path(), &no_path);
    verify_offline_rm(dir.path(), &no_path);
    verify_offline_mv(dir.path(), &no_path);
    verify_offline_stash(dir.path(), &no_path);
    verify_offline_branch_switch_tag(dir.path(), &no_path);
    verify_offline_checkout(dir.path(), &no_path);

    let dry_restore = git2(
        dir.path(),
        &["restore", "--view", baseline_view, "--dry-run"],
        &no_path,
    );
    assert!(
        dry_restore.status.success(),
        "restore --dry-run: {}",
        String::from_utf8_lossy(&dry_restore.stderr)
    );
    assert!(!String::from_utf8(dry_restore.stdout).unwrap().is_empty());

    let oplog = git2(dir.path(), &["oplog"], &no_path);
    assert!(oplog.status.success());
    assert!(
        String::from_utf8(oplog.stdout)
            .unwrap()
            .contains("git2:commit")
    );

    verify_offline_oplog_flags(dir.path(), &no_path);

    let rec_status = git2(dir.path(), &["recover", "--status"], &no_path);
    assert!(rec_status.status.success());
    assert_eq!(
        String::from_utf8(rec_status.stdout).unwrap().trim(),
        "no pending transaction"
    );

    verify_offline_storage_and_gc(dir.path(), &no_path);
    verify_offline_milestone20(dir.path(), &no_path);
    verify_offline_milestone21(dir.path(), &no_path);
    verify_offline_m30_plumbing(dir.path(), &no_path);
    verify_offline_m31_mutating_plumbing(dir.path(), &no_path);
    verify_offline_m32_history_and_rerere(dir.path(), &no_path);
    verify_offline_init(dir.path(), &no_path);

    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[allow(clippy::too_many_lines)]
fn verify_offline_m32_history_and_rerere(repo_dir: &Path, no_path: &[(&str, &str)]) {
    // Exercise init -> merge -> undo -> cherry-pick -> revert -> rebase -> rebase -i -> rerere
    // completely offline in a clean repo with `PATH=""`.
    let m32_dir = repo_dir.join("../offline-m32");
    assert!(
        git2(
            repo_dir,
            &["init", "-q", "-b", "main", m32_dir.to_str().unwrap()],
            no_path
        )
        .status
        .success()
    );
    fs::write(m32_dir.join("base.txt"), b"base\n").unwrap();
    assert!(
        git2(&m32_dir, &["add", "base.txt"], no_path)
            .status
            .success()
    );
    assert!(
        git2(&m32_dir, &["commit", "-m", "base"], no_path)
            .status
            .success()
    );

    assert!(
        git2(&m32_dir, &["branch", "m32-side"], no_path)
            .status
            .success()
    );
    assert!(
        git2(&m32_dir, &["switch", "m32-side"], no_path)
            .status
            .success()
    );
    fs::write(m32_dir.join("m32-side.txt"), b"side\n").unwrap();
    assert!(
        git2(&m32_dir, &["add", "m32-side.txt"], no_path)
            .status
            .success()
    );
    assert!(
        git2(&m32_dir, &["commit", "-m", "m32 side"], no_path)
            .status
            .success()
    );

    assert!(
        git2(&m32_dir, &["switch", "main"], no_path)
            .status
            .success()
    );
    fs::write(m32_dir.join("m32-main.txt"), b"main\n").unwrap();
    assert!(
        git2(&m32_dir, &["add", "m32-main.txt"], no_path)
            .status
            .success()
    );
    assert!(
        git2(&m32_dir, &["commit", "-m", "m32 main"], no_path)
            .status
            .success()
    );

    // Native merge + undo.
    let m = git2(
        &m32_dir,
        &["merge", "--no-ff", "-m", "m32 merge", "m32-side"],
        no_path,
    );
    assert!(
        m.status.success(),
        "offline merge: {}",
        String::from_utf8_lossy(&m.stderr)
    );
    assert!(git2(&m32_dir, &["undo"], no_path).status.success());

    // Native cherry-pick + revert + undo.
    let cp = git2(&m32_dir, &["cherry-pick", "m32-side"], no_path);
    assert!(
        cp.status.success(),
        "offline cherry-pick: {}",
        String::from_utf8_lossy(&cp.stderr)
    );
    let rv = git2(&m32_dir, &["revert", "HEAD"], no_path);
    assert!(
        rv.status.success(),
        "offline revert: {}",
        String::from_utf8_lossy(&rv.stderr)
    );
    assert!(git2(&m32_dir, &["undo"], no_path).status.success());

    // Native rebase + interactive rebase (GIT_SEQUENCE_EDITOR=true) + rerere status/gc.
    let rb = git2(&m32_dir, &["rebase", "m32-side"], no_path);
    assert!(
        rb.status.success(),
        "offline rebase: {}",
        String::from_utf8_lossy(&rb.stderr)
    );
    let rbi_env = [
        ("PATH", ""),
        ("GIT_SEQUENCE_EDITOR", "true"),
        ("GIT_EDITOR", "true"),
    ];
    let rbi = git2(&m32_dir, &["rebase", "-i", "HEAD~1"], &rbi_env);
    assert!(
        rbi.status.success(),
        "offline rebase -i: {}",
        String::from_utf8_lossy(&rbi.stderr)
    );
    assert!(
        git2(&m32_dir, &["rerere", "status"], no_path)
            .status
            .success()
    );
    assert!(git2(&m32_dir, &["rerere", "gc"], no_path).status.success());
    // M33 Beyond-Git workflows offline under PATH="".
    assert!(
        git2(&m32_dir, &["restack", "--dry-run"], no_path)
            .status
            .success()
    );
    assert!(
        git2(
            &m32_dir,
            &["absorb", "--base", "HEAD~1", "--dry-run"],
            no_path
        )
        .status
        .success()
    );
    git(&m32_dir, &["fsck", "--full", "--strict"]);
    let _ = fs::remove_dir_all(&m32_dir);
}

fn verify_offline_m30_plumbing(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let archive_path = repo_dir.join("../offline-m30.tar");
    for args in [
        &["config", "--get", "user.name"][..],
        &["rev-parse", "--verify", "HEAD"],
        &["reflog", "exists", "HEAD"],
        &["grep", "-q", "v1", "HEAD"],
        &["blame", "--porcelain", "v1.txt"],
        &["describe", "--tags", "--always", "HEAD"],
        &["merge-base", "--is-ancestor", "HEAD~1", "HEAD"],
        &["ls-files", "-z"],
        &["shortlog", "-sn", "HEAD"],
        &["fsck", "--full", "--strict"],
        &["archive", "-o", archive_path.to_str().unwrap(), "HEAD"],
        &["range-diff", "HEAD~1..HEAD", "HEAD~1..HEAD"],
    ] {
        let out = git2(repo_dir, args, no_path);
        assert!(
            out.status.success(),
            "offline M30 {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let check_ignore = git2(repo_dir, &["check-ignore", "v1.txt"], no_path);
    assert_eq!(check_ignore.status.code(), Some(1));
    let _ = fs::remove_file(&archive_path);
}

// `init` must create and adopt a repository without any installed git on PATH.
fn verify_offline_init(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let initialized = git2(
        repo_dir,
        &["init", "-q", "-b", "offline", "offline-init"],
        no_path,
    );
    assert!(
        initialized.status.success(),
        "init: {}",
        String::from_utf8_lossy(&initialized.stderr)
    );
    let git_dir = repo_dir.join("offline-init/.git");
    assert_eq!(
        fs::read(git_dir.join("HEAD")).unwrap(),
        b"ref: refs/heads/offline\n"
    );
    assert!(git_dir.join("git2/HEAD").is_file());
    assert!(
        fs::read_dir(git_dir.join("hooks"))
            .unwrap()
            .next()
            .is_none(),
        "git2 init must not copy Git's sample hooks"
    );
}

fn verify_offline_rich_log(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let output = git2(
        repo_dir,
        &[
            "log",
            "--graph",
            "--oneline",
            "--all",
            "--decorate=short",
            "-2",
        ],
        no_path,
    );
    assert!(
        output.status.success(),
        "rich log: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("offline commit"));

    let reflog = git2(repo_dir, &["log", "-g", "-n", "2", "--oneline"], no_path);
    assert!(
        reflog.status.success(),
        "reflog log: {}",
        String::from_utf8_lossy(&reflog.stderr)
    );
    assert!(String::from_utf8_lossy(&reflog.stdout).contains("HEAD@{0}"));
}

fn verify_offline_pathspecs(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let filtered = git2(repo_dir, &["status", "-z", "--", "v1.txt"], no_path);
    assert!(
        filtered.status.success(),
        "status pathspec: {}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    assert_eq!(filtered.stdout, b" M v1.txt\0");
    let excluded = git2(
        repo_dir,
        &["status", "-z", "--", ":(exclude)v1.txt"],
        no_path,
    );
    assert!(excluded.status.success());
    assert_eq!(excluded.stdout, b"?? v2.txt\0");
    let diff_pathspec = git2(repo_dir, &["diff", "--stat", "--", "*.txt"], no_path);
    assert!(diff_pathspec.status.success());
    assert!(String::from_utf8_lossy(&diff_pathspec.stdout).contains("v1.txt"));
}

fn verify_offline_redo(repo_dir: &Path, no_path: &[(&str, &str)]) {
    assert!(git2(repo_dir, &["redo"], no_path).status.success());
    assert_eq!(fs::read(repo_dir.join("v1.txt")).unwrap(), b"v1\n");
    assert!(!repo_dir.join("v2.txt").exists());
    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    assert_eq!(fs::read(repo_dir.join("v1.txt")).unwrap(), b"v1 edited\n");
    assert_eq!(fs::read(repo_dir.join("v2.txt")).unwrap(), b"v2 new\n");
}

fn verify_offline_stash(repo_dir: &Path, no_path: &[(&str, &str)]) {
    fs::write(repo_dir.join("offline-stash.txt"), b"offline stash\n").unwrap();
    let push = git2(repo_dir, &["stash", "push", "-u", "-m", "offline"], no_path);
    assert!(
        push.status.success(),
        "stash push: {}",
        String::from_utf8_lossy(&push.stderr)
    );
    assert_eq!(
        String::from_utf8(push.stdout).unwrap(),
        "Saved working directory and index state On main: offline\n"
    );
    let list = git2(repo_dir, &["stash", "list"], no_path);
    assert!(list.status.success());
    assert_eq!(
        String::from_utf8(list.stdout).unwrap(),
        "stash@{0}: On main: offline\n"
    );
    let show = git2(repo_dir, &["stash", "show"], no_path);
    assert!(
        show.status.success(),
        "stash show: {}",
        String::from_utf8_lossy(&show.stderr)
    );

    let apply = git2(repo_dir, &["stash", "apply", "--index"], no_path);
    assert!(
        apply.status.success(),
        "stash apply: {}",
        String::from_utf8_lossy(&apply.stderr)
    );
    assert!(repo_dir.join("offline-stash.txt").exists());

    let drop = git2(repo_dir, &["stash", "drop"], no_path);
    assert!(
        drop.status.success(),
        "stash drop: {}",
        String::from_utf8_lossy(&drop.stderr)
    );
    let undo = git2(repo_dir, &["undo"], no_path);
    assert!(
        undo.status.success(),
        "undo: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    let restored = git2(repo_dir, &["stash", "list"], no_path);
    assert_eq!(
        String::from_utf8(restored.stdout).unwrap(),
        "stash@{0}: On main: offline\n"
    );
}

fn verify_offline_oplog_flags(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let oneline = git2(repo_dir, &["oplog", "-n", "2", "--oneline"], no_path);
    assert!(
        oneline.status.success(),
        "oplog --oneline: {}",
        String::from_utf8_lossy(&oneline.stderr)
    );
    let oneline_text = String::from_utf8(oneline.stdout).unwrap();
    assert!(oneline_text.lines().count() <= 2, "{oneline_text}");
    assert!(oneline_text.contains("git2:"), "{oneline_text}");

    let by_kind = git2(repo_dir, &["oplog", "--kind", "git2:undo"], no_path);
    assert!(by_kind.status.success());
    assert!(
        String::from_utf8(by_kind.stdout)
            .unwrap()
            .contains("git2:undo")
    );

    let since = git2(repo_dir, &["oplog", "--since", "1970-01-01"], no_path);
    assert!(
        since.status.success(),
        "oplog --since: {}",
        String::from_utf8_lossy(&since.stderr)
    );
}

// `clean` must also work with no installed git on PATH, in both preview and apply modes.
fn verify_offline_clean(repo_dir: &Path, no_path: &[(&str, &str)]) {
    fs::write(repo_dir.join("offline-clean.txt"), b"offline clean\n").unwrap();
    let clean_dry = git2(repo_dir, &["clean", "-n", "--", "offline-*.txt"], no_path);
    assert!(
        clean_dry.status.success(),
        "clean -n: {}",
        String::from_utf8_lossy(&clean_dry.stderr)
    );
    assert_eq!(
        String::from_utf8(clean_dry.stdout).unwrap(),
        "Would remove offline-clean.txt\n"
    );
    assert!(repo_dir.join("offline-clean.txt").exists());
    let clean = git2(repo_dir, &["clean", "-f"], no_path);
    assert!(
        clean.status.success(),
        "clean -f: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    assert_eq!(
        String::from_utf8(clean.stdout).unwrap(),
        "Removing offline-clean.txt\n"
    );
    assert!(!repo_dir.join("offline-clean.txt").exists());
    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    assert_eq!(
        fs::read(repo_dir.join("offline-clean.txt")).unwrap(),
        b"offline clean\n"
    );
}

// `rm` must remove tracked paths and restore them on undo with no installed git on PATH.
fn verify_offline_rm(repo_dir: &Path, no_path: &[(&str, &str)]) {
    fs::write(repo_dir.join("offline-rm.txt"), b"offline rm\n").unwrap();
    assert!(
        git2(repo_dir, &["add", "--", "offline-rm.txt"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["commit", "-m", "offline rm"], no_path)
            .status
            .success()
    );

    let dry = git2(repo_dir, &["rm", "-n", "--", "offline-rm.txt"], no_path);
    assert!(
        dry.status.success(),
        "rm -n: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        "rm 'offline-rm.txt'\n"
    );
    assert!(repo_dir.join("offline-rm.txt").exists());

    let removed = git2(repo_dir, &["rm", "--", "offline-rm.txt"], no_path);
    assert!(
        removed.status.success(),
        "rm: {}",
        String::from_utf8_lossy(&removed.stderr)
    );
    assert_eq!(
        String::from_utf8(removed.stdout).unwrap(),
        "rm 'offline-rm.txt'\n"
    );
    assert!(!repo_dir.join("offline-rm.txt").exists());

    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    assert_eq!(
        fs::read(repo_dir.join("offline-rm.txt")).unwrap(),
        b"offline rm\n"
    );
}

fn verify_offline_diff_show(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let diff = git2(repo_dir, &["diff"], no_path);
    assert!(
        diff.status.success(),
        "diff: {}",
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(diff.stdout.is_empty());
    let staged = git2(repo_dir, &["diff", "--cached", "--stat"], no_path);
    assert!(
        staged.status.success(),
        "diff --cached --stat: {}",
        String::from_utf8_lossy(&staged.stderr)
    );
    assert!(staged.stdout.is_empty());

    let name_status = git2(repo_dir, &["diff", "--cached", "--name-status"], no_path);
    assert!(
        name_status.status.success(),
        "diff --name-status: {}",
        String::from_utf8_lossy(&name_status.stderr)
    );
    let word_diff = git2(repo_dir, &["diff", "--word-diff=plain"], no_path);
    assert!(
        word_diff.status.success(),
        "diff --word-diff=plain: {}",
        String::from_utf8_lossy(&word_diff.stderr)
    );
    let show = git2(repo_dir, &["show", "HEAD"], no_path);
    assert!(
        show.status.success(),
        "show: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let show_stat = git2(repo_dir, &["show", "--stat", "HEAD"], no_path);
    assert!(
        show_stat.status.success(),
        "show --stat: {}",
        String::from_utf8_lossy(&show_stat.stderr)
    );
    let show_paths = git2(repo_dir, &["show", "--stat", "HEAD", "--", "."], no_path);
    assert!(
        show_paths.status.success(),
        "show --stat HEAD -- .: {}",
        String::from_utf8_lossy(&show_paths.stderr)
    );
    let submodule_short = git2(repo_dir, &["diff", "--submodule=short"], no_path);
    assert!(
        submodule_short.status.success(),
        "diff --submodule=short: {}",
        String::from_utf8_lossy(&submodule_short.stderr)
    );
    let submodule_log = git2(repo_dir, &["diff", "--submodule=log"], no_path);
    assert!(
        submodule_log.status.success(),
        "diff --submodule=log: {}",
        String::from_utf8_lossy(&submodule_log.stderr)
    );
    assert!(
        String::from_utf8(show.stdout)
            .unwrap()
            .contains("offline commit")
    );
}

#[test]
fn native_history_commands_run_offline_without_git_on_path() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path();
    git(work, &["init", "--quiet", "-b", "main"]);
    git(work, &["config", "user.name", "Offline User"]);
    git(work, &["config", "user.email", "offline@example.invalid"]);
    fs::write(work.join("a.txt"), b"base\n").unwrap();
    git(work, &["add", "a.txt"]);
    git(work, &["commit", "--quiet", "-m", "base"]);
    assert!(git2(work, &["adopt"], &[("PATH", "")]).status.success());

    // As of M32, merge, rebase, cherry-pick, and revert execute 100% natively without `git`.
    for arguments in [vec!["merge", "HEAD"], vec!["rebase", "HEAD"]] {
        let output = git2(work, &arguments, &[("PATH", "")]);
        assert!(
            output.status.success(),
            "{arguments:?} must run natively under PATH=\"\": {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!work.join(".git/git2/pending/delegated").exists());
    }

    // Conflict -> native `git2 add` + `git2 merge --continue` and `--abort` all work with `PATH=""`.
    git(work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("a.txt"), b"side\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "side"]);
    git(work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("a.txt"), b"local\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "local"]);
    let before = String::from_utf8(git(work, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    let conflicted = git2(work, &["merge", "side"], &[("PATH", "")]);
    assert_eq!(conflicted.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&conflicted.stderr);
    assert!(!stderr.starts_with("Error:"), "{stderr}");
    assert!(stderr.contains("stopped with conflicts"), "{stderr}");
    // Unresolved `--continue` fails cleanly without invoking `git`.
    let unresolved = git2(work, &["merge", "--continue"], &[("PATH", "")]);
    assert!(!unresolved.status.success());
    assert!(work.join(".git/git2/pending/delegated").exists());
    assert!(
        git2(work, &["merge", "--abort"], &[("PATH", "")])
            .status
            .success()
    );
    assert_eq!(
        String::from_utf8(git(work, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim(),
        before
    );
}

fn verify_offline_storage_and_gc(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let storage = git2(repo_dir, &["storage", "--porcelain"], no_path);
    assert!(
        storage.status.success(),
        "storage: {}",
        String::from_utf8_lossy(&storage.stderr)
    );
    assert!(
        String::from_utf8(storage.stdout)
            .unwrap()
            .contains("total_bytes ")
    );

    let gc_dry = git2(repo_dir, &["gc", "--dry-run", "--porcelain"], no_path);
    assert!(
        gc_dry.status.success(),
        "gc --dry-run: {}",
        String::from_utf8_lossy(&gc_dry.stderr)
    );
    let gc = git2(repo_dir, &["gc"], no_path);
    assert!(
        gc.status.success(),
        "gc: {}",
        String::from_utf8_lossy(&gc.stderr)
    );
}

fn verify_offline_branch_switch_tag(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let listed = git2(repo_dir, &["branch", "-a", "-vv", "--color=never"], no_path);
    assert!(
        listed.status.success(),
        "branch -a -vv --color=never: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert!(
        git2(repo_dir, &["branch", "topic"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["switch", "topic"], no_path)
            .status
            .success()
    );
    assert!(
        git2(
            repo_dir,
            &["tag", "-a", "v0.2-test", "-m", "offline tag"],
            no_path
        )
        .status
        .success()
    );
    assert!(
        git2(repo_dir, &["tag", "v0.2-light"], no_path)
            .status
            .success()
    );
    let tags = git2(repo_dir, &["tag"], no_path);
    assert!(tags.status.success());
    assert_eq!(
        String::from_utf8(tags.stdout).unwrap(),
        "v0.2-light\nv0.2-test\n"
    );
    assert!(
        git2(repo_dir, &["switch", "main"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["branch", "-d", "topic"], no_path)
            .status
            .success()
    );
    assert!(git2(repo_dir, &["undo"], no_path).status.success());
}

// The strict checkout shim must forward to switch/restore without any installed git.
fn verify_offline_checkout(repo_dir: &Path, no_path: &[(&str, &str)]) {
    let switched = git2(repo_dir, &["checkout", "topic"], no_path);
    assert!(
        switched.status.success(),
        "checkout topic: {}",
        String::from_utf8_lossy(&switched.stderr)
    );
    assert!(
        git2(repo_dir, &["checkout", "main"], no_path)
            .status
            .success()
    );

    fs::write(repo_dir.join("v1.txt"), b"checkout dirty\n").unwrap();
    let restored = git2(repo_dir, &["checkout", "--", "v1.txt"], no_path);
    assert!(
        restored.status.success(),
        "checkout -- v1.txt: {}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_ne!(
        fs::read(repo_dir.join("v1.txt")).unwrap(),
        b"checkout dirty\n"
    );
    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    assert_eq!(
        fs::read(repo_dir.join("v1.txt")).unwrap(),
        b"checkout dirty\n"
    );
}

fn verify_offline_milestone20(repo_dir: &Path, no_path: &[(&str, &str)]) {
    fs::write(repo_dir.join("offline-m20.txt"), b"m20 v1\n").unwrap();
    let cp = git2(repo_dir, &["checkpoint", "-m", "offline m20"], no_path);
    assert!(
        cp.status.success(),
        "checkpoint -m: {}",
        String::from_utf8_lossy(&cp.stderr)
    );
    let cp_stdout = String::from_utf8(cp.stdout).unwrap();
    let view_id = cp_stdout
        .split("as view ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();

    let oplog_path = git2(repo_dir, &["oplog", "--path", "offline-m20.txt"], no_path);
    assert!(oplog_path.status.success());
    assert!(
        String::from_utf8(oplog_path.stdout)
            .unwrap()
            .contains("offline m20")
    );

    let show_meta = git2(repo_dir, &["show", "--view", &view_id[..10]], no_path);
    assert!(show_meta.status.success());
    let show_file = git2(
        repo_dir,
        &["show", "--view", &view_id[..10], "offline-m20.txt"],
        no_path,
    );
    assert!(show_file.status.success());
    assert_eq!(show_file.stdout, b"m20 v1\n");

    fs::write(repo_dir.join("offline-m20.txt"), b"m20 dirty\n").unwrap();
    let diff_view = git2(
        repo_dir,
        &["diff", "--view", &view_id[..10], "--", "offline-m20.txt"],
        no_path,
    );
    assert!(diff_view.status.success());
    assert!(
        String::from_utf8(diff_view.stdout)
            .unwrap()
            .contains("-m20 v1")
    );

    let restore_view_path = git2(
        repo_dir,
        &["restore", "--view", &view_id[..10], "--", "offline-m20.txt"],
        no_path,
    );
    assert!(
        restore_view_path.status.success(),
        "restore --view -- path: {}",
        String::from_utf8_lossy(&restore_view_path.stderr)
    );
    assert_eq!(
        fs::read(repo_dir.join("offline-m20.txt")).unwrap(),
        b"m20 v1\n"
    );

    let verify = git2(repo_dir, &["verify"], no_path);
    assert!(
        verify.status.success(),
        "verify: {}",
        String::from_utf8_lossy(&verify.stderr)
    );

    let archive_dir = tempfile::tempdir().unwrap();
    let archive = archive_dir.path().join("offline-sidecar.g2s");
    let export = git2(
        repo_dir,
        &["sidecar", "export", archive.to_str().unwrap()],
        no_path,
    );
    assert!(
        export.status.success(),
        "sidecar export: {}",
        String::from_utf8_lossy(&export.stderr)
    );
    fs::remove_dir_all(repo_dir.join(".git/git2")).unwrap();
    let import = git2(
        repo_dir,
        &["sidecar", "import", archive.to_str().unwrap()],
        no_path,
    );
    assert!(
        import.status.success(),
        "sidecar import: {}",
        String::from_utf8_lossy(&import.stderr)
    );
    assert!(git2(repo_dir, &["verify"], no_path).status.success());
}

fn verify_offline_milestone21(repo_dir: &Path, no_path: &[(&str, &str)]) {
    fs::write(repo_dir.join("offline-m21.txt"), b"m21 json\n").unwrap();
    let cp = git2(
        repo_dir,
        &[
            "checkpoint",
            "-m",
            "m21 offline",
            "--tag",
            "offline-snap",
            "--json",
        ],
        no_path,
    );
    assert!(
        cp.status.success(),
        "checkpoint --tag --json: {}",
        String::from_utf8_lossy(&cp.stderr)
    );
    let cp_val = git2_core::json::parse(&cp.stdout[..cp.stdout.len().saturating_sub(1)]).unwrap();
    assert_eq!(
        cp_val
            .get("tag")
            .and_then(git2_core::json::JsonValue::as_str),
        Some("offline-snap")
    );

    for args in [
        vec!["status", "--json"],
        vec!["oplog", "--json"],
        vec!["storage", "--json"],
        vec!["verify", "--json"],
        vec!["recover", "--status", "--json"],
        vec!["show", "--view", "offline-snap", "--json"],
        vec!["diff", "--view", "offline-snap", "--stat", "--json"],
    ] {
        let out = git2(repo_dir, &args, no_path);
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed =
            git2_core::json::parse(&out.stdout[..out.stdout.len().saturating_sub(1)]).unwrap();
        assert_eq!(
            parsed
                .get("schema_version")
                .and_then(git2_core::json::JsonValue::as_u64),
            Some(1)
        );
    }

    fs::write(repo_dir.join("offline-m21.txt"), b"dirty\n").unwrap();
    let restore = git2(
        repo_dir,
        &[
            "restore",
            "--view",
            "offline-snap",
            "--json",
            "--",
            "offline-m21.txt",
        ],
        no_path,
    );
    assert!(restore.status.success());
    assert_eq!(
        fs::read(repo_dir.join("offline-m21.txt")).unwrap(),
        b"m21 json\n"
    );
    assert!(
        git2(
            repo_dir,
            &["checkpoint", "--delete-tag", "offline-snap", "--json"],
            no_path
        )
        .status
        .success()
    );
}

// `mv` must rename tracked files and undo them without any installed git on PATH.
fn verify_offline_mv(repo_dir: &Path, no_path: &[(&str, &str)]) {
    fs::write(repo_dir.join("offline-mv.txt"), b"offline move\n").unwrap();
    let added = git2(repo_dir, &["add", "offline-mv.txt"], no_path);
    assert!(
        added.status.success(),
        "add: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let committed = git2(repo_dir, &["commit", "-m", "offline mv"], no_path);
    assert!(
        committed.status.success(),
        "commit: {}",
        String::from_utf8_lossy(&committed.stderr)
    );

    let dry = git2(
        repo_dir,
        &["mv", "-n", "--", "offline-mv.txt", "offline-moved.txt"],
        no_path,
    );
    assert!(
        dry.status.success(),
        "mv -n: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(
        String::from_utf8(dry.stdout).unwrap(),
        "Checking rename of 'offline-mv.txt' to 'offline-moved.txt'\nRenaming offline-mv.txt to offline-moved.txt\n"
    );
    assert!(repo_dir.join("offline-mv.txt").exists());

    let moved = git2(
        repo_dir,
        &["mv", "-v", "--", "offline-mv.txt", "offline-moved.txt"],
        no_path,
    );
    assert!(
        moved.status.success(),
        "mv: {}",
        String::from_utf8_lossy(&moved.stderr)
    );
    assert_eq!(
        String::from_utf8(moved.stdout).unwrap(),
        "Renaming offline-mv.txt to offline-moved.txt\n"
    );
    assert!(!repo_dir.join("offline-mv.txt").exists());
    assert_eq!(
        fs::read(repo_dir.join("offline-moved.txt")).unwrap(),
        b"offline move\n"
    );

    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    assert_eq!(
        fs::read(repo_dir.join("offline-mv.txt")).unwrap(),
        b"offline move\n"
    );
    assert!(!repo_dir.join("offline-moved.txt").exists());
}

#[allow(clippy::too_many_lines)]
fn verify_offline_m31_mutating_plumbing(repo_dir: &Path, no_path: &[(&str, &str)]) {
    // 1. Native lockfile-safe `config` writes (`PATH=""`).
    assert!(
        git2(repo_dir, &["config", "set", "m31.smoke", "yes"], no_path)
            .status
            .success()
    );
    let get_cfg = git2(repo_dir, &["config", "--get", "m31.smoke"], no_path);
    assert!(get_cfg.status.success());
    assert_eq!(String::from_utf8_lossy(&get_cfg.stdout).trim(), "yes");
    assert!(
        git2(repo_dir, &["config", "--unset", "m31.smoke"], no_path)
            .status
            .success()
    );

    // 2. Native `format-patch`, `apply`, and `am` (`PATH=""`).
    let extra = tempfile::tempdir().unwrap();
    let patch_dir = extra.path().join("patches");
    fs::write(repo_dir.join("m31-patch.txt"), b"m31 patch\n").unwrap();
    assert!(
        git2(repo_dir, &["add", "m31-patch.txt"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["commit", "-m", "m31 patch source"], no_path)
            .status
            .success()
    );
    let fp = git2(
        repo_dir,
        &[
            "format-patch",
            "-1",
            "-o",
            patch_dir.to_str().unwrap(),
            "HEAD",
        ],
        no_path,
    );
    assert!(
        fp.status.success(),
        "format-patch: {}",
        String::from_utf8_lossy(&fp.stderr)
    );
    let patch_file = fs::read_dir(&patch_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    assert!(git2(repo_dir, &["undo"], no_path).status.success());
    fs::remove_file(repo_dir.join("m31-patch.txt")).unwrap();
    assert!(!repo_dir.join("m31-patch.txt").exists());
    let apply_chk = git2(
        repo_dir,
        &["apply", "--check", patch_file.to_str().unwrap()],
        no_path,
    );
    assert!(
        apply_chk.status.success(),
        "apply --check: {}",
        String::from_utf8_lossy(&apply_chk.stderr)
    );
    let am_out = git2(repo_dir, &["am", patch_file.to_str().unwrap()], no_path);
    assert!(
        am_out.status.success(),
        "am: {}",
        String::from_utf8_lossy(&am_out.stderr)
    );
    assert_eq!(
        fs::read(repo_dir.join("m31-patch.txt")).unwrap(),
        b"m31 patch\n"
    );

    // 3. Native `worktree` (`add`, `list`, `lock`, `unlock`, `move`, `remove`, `prune`, `PATH=""`).
    let wt1 = extra.path().join("wt1");
    let wt2 = extra.path().join("wt2");
    assert!(
        git2(
            repo_dir,
            &["worktree", "add", "-b", "m31-wt", wt1.to_str().unwrap()],
            no_path
        )
        .status
        .success()
    );
    let wt_list = git2(repo_dir, &["worktree", "list"], no_path);
    assert!(wt_list.status.success());
    assert!(
        String::from_utf8_lossy(&wt_list.stdout).contains("m31-wt"),
        "{}",
        String::from_utf8_lossy(&wt_list.stdout)
    );
    assert!(
        git2(
            repo_dir,
            &["worktree", "lock", wt1.to_str().unwrap()],
            no_path
        )
        .status
        .success()
    );
    assert!(
        git2(
            repo_dir,
            &["worktree", "unlock", wt1.to_str().unwrap()],
            no_path
        )
        .status
        .success()
    );
    assert!(
        git2(
            repo_dir,
            &[
                "worktree",
                "move",
                wt1.to_str().unwrap(),
                wt2.to_str().unwrap()
            ],
            no_path
        )
        .status
        .success()
    );
    assert!(
        git2(
            repo_dir,
            &["worktree", "remove", wt2.to_str().unwrap()],
            no_path
        )
        .status
        .success()
    );
    assert!(
        git2(repo_dir, &["worktree", "prune"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["branch", "-D", "m31-wt"], no_path)
            .status
            .success()
    );

    // 4. Native `bisect` (`start`, `terms`, `log`, `reset`, `PATH=""`).
    assert!(
        git2(repo_dir, &["bisect", "start", "HEAD", "HEAD~1"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["bisect", "terms"], no_path)
            .status
            .success()
    );
    assert!(git2(repo_dir, &["bisect", "log"], no_path).status.success());
    assert!(
        git2(repo_dir, &["bisect", "reset"], no_path)
            .status
            .success()
    );

    // 5. Native local `submodule` (`add`, `status`, `summary`, `init`, `sync`, `update`, `PATH=""`).
    let sub_src = extra.path().join("sub-src");
    fs::create_dir(&sub_src).unwrap();
    assert!(
        git2(&sub_src, &["init", "-b", "main"], no_path)
            .status
            .success()
    );
    fs::write(sub_src.join("inside.txt"), b"sub\n").unwrap();
    assert!(
        git2(&sub_src, &["add", "inside.txt"], no_path)
            .status
            .success()
    );
    assert!(
        git2(&sub_src, &["commit", "-m", "sub init"], no_path)
            .status
            .success()
    );
    assert!(
        git2(
            repo_dir,
            &["submodule", "add", sub_src.to_str().unwrap(), "m31-sub"],
            no_path
        )
        .status
        .success()
    );
    assert!(
        git2(repo_dir, &["submodule", "status"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["submodule", "summary"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["submodule", "init"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["submodule", "sync"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["commit", "-m", "m31 sub"], no_path)
            .status
            .success()
    );
    assert!(
        git2(repo_dir, &["submodule", "update", "--init"], no_path)
            .status
            .success()
    );
}
