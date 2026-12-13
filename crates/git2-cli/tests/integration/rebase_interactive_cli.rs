use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DATE: &str = "1700000000 +0000";

fn apply_base_env(command: &mut Command) {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Interactive Rebase")
        .env("GIT_AUTHOR_EMAIL", "interactive@example.invalid")
        .env("GIT_COMMITTER_NAME", "Interactive Rebase")
        .env("GIT_COMMITTER_EMAIL", "interactive@example.invalid")
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_DATE", DATE);
}

fn run(program: &str, directory: &Path, arguments: &[OsString], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(program);
    command.args(arguments).current_dir(directory);
    apply_base_env(&mut command);
    for &(key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run command")
}

fn os_args(arguments: &[&str]) -> Vec<OsString> {
    arguments.iter().map(OsString::from).collect()
}

fn git2(directory: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Output {
    run(
        env!("CARGO_BIN_EXE_git2"),
        directory,
        &os_args(arguments),
        env,
    )
}

fn git_raw(directory: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Output {
    run("git", directory, &os_args(arguments), env)
}

fn git(directory: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Output {
    let output = git_raw(directory, arguments, env);
    assert!(
        output.status.success(),
        "git {arguments:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        directory.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_os(directory: &Path, arguments: &[OsString], env: &[(&str, &str)]) -> Output {
    let output = run("git", directory, arguments, env);
    assert!(
        output.status.success(),
        "git {arguments:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        directory.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git(directory, arguments, &[]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn write_script(path: &Path, body: &str) {
    crate::write_executable_script(path, body.as_bytes());
}

fn has_pending(work: &Path) -> bool {
    work.join(".git/git2/pending/delegated").exists()
}

fn init_repo(work: &Path) {
    fs::create_dir_all(work).unwrap();
    git(work, &["init", "--quiet", "-b", "main"], &[]);
    git(work, &["config", "user.name", "Interactive Rebase"], &[]);
    git(
        work,
        &["config", "user.email", "interactive@example.invalid"],
        &[],
    );
}

fn adopt(work: &Path) {
    let output = git2(work, &["adopt"], &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn setup_linear(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    init_repo(&work);
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "base"], &[]);
    fs::write(work.join("one.txt"), b"one\n").unwrap();
    git(&work, &["add", "one.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "one"], &[]);
    fs::write(work.join("two.txt"), b"two\n").unwrap();
    git(&work, &["add", "two.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "two"], &[]);
    adopt(&work);
    work
}

fn setup_diverged(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    init_repo(&work);
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "base"], &[]);
    git(&work, &["checkout", "--quiet", "-b", "side"], &[]);
    fs::write(work.join("side.txt"), b"side\n").unwrap();
    git(&work, &["add", "side.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "side"], &[]);
    git(&work, &["checkout", "--quiet", "main"], &[]);
    fs::write(work.join("main.txt"), b"main\n").unwrap();
    git(&work, &["add", "main.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "main"], &[]);
    adopt(&work);
    work
}

fn setup_conflict(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    init_repo(&work);
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "base"], &[]);
    git(&work, &["checkout", "--quiet", "-b", "side"], &[]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"], &[]);
    git(&work, &["checkout", "--quiet", "main"], &[]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"], &[]);
    adopt(&work);
    work
}

fn setup_differential_base(root: &Path) {
    let base = root.join("base");
    init_repo(&base);
    let odd = OsStr::from_bytes(b"odd -\xff name\n.txt");
    fs::write(base.join("a.txt"), b"base\n").unwrap();
    fs::write(base.join(odd), b"base odd\n").unwrap();
    git(&base, &["add", "a.txt"], &[]);
    git_os(
        &base,
        &[
            OsString::from("add"),
            OsString::from("--"),
            odd.to_os_string(),
        ],
        &[],
    );
    git(&base, &["commit", "--quiet", "-m", "base"], &[]);
    fs::write(base.join("a.txt"), b"one\n").unwrap();
    git(&base, &["commit", "--quiet", "-am", "one"], &[]);
    fs::write(base.join("b.txt"), b"two\n").unwrap();
    fs::write(base.join(odd), b"two odd\n").unwrap();
    git(&base, &["add", "b.txt"], &[]);
    git_os(
        &base,
        &[
            OsString::from("add"),
            OsString::from("--"),
            odd.to_os_string(),
        ],
        &[],
    );
    git(&base, &["commit", "--quiet", "-m", "two"], &[]);
    fs::write(base.join("c.txt"), b"three\n").unwrap();
    git(&base, &["add", "c.txt"], &[]);
    git(&base, &["commit", "--quiet", "-m", "three"], &[]);
}

fn clone_base(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    git(root, &["clone", "--quiet", "--no-local", "base", name], &[]);
    git(&work, &["config", "user.name", "Interactive Rebase"], &[]);
    git(
        &work,
        &["config", "user.email", "interactive@example.invalid"],
        &[],
    );
    work
}

fn scripts_dir(root: &Path) -> PathBuf {
    let scripts = root.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    scripts
}

fn env_path<'a>(name: &'a str, path: &'a Path) -> (&'a str, &'a str) {
    (name, path.to_str().unwrap())
}

#[derive(Debug, PartialEq, Eq)]
enum SnapshotEntry {
    File(u32, Vec<u8>),
    Symlink(Vec<u8>),
}

fn snapshot(root: &Path) -> BTreeMap<Vec<u8>, SnapshotEntry> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, SnapshotEntry>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if dir == base && entry.file_name().as_bytes() == b".git" {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(base).unwrap();
            let mut key = Vec::new();
            for component in relative.components() {
                if !key.is_empty() {
                    key.push(b'/');
                }
                key.extend_from_slice(component.as_os_str().as_bytes());
            }
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.file_type().is_symlink() {
                out.insert(
                    key,
                    SnapshotEntry::Symlink(
                        fs::read_link(&path)
                            .unwrap()
                            .as_os_str()
                            .as_bytes()
                            .to_vec(),
                    ),
                );
            } else if metadata.is_dir() {
                walk(base, &path, out);
            } else {
                out.insert(
                    key,
                    SnapshotEntry::File(
                        metadata.permissions().mode() & 0o777,
                        fs::read(&path).unwrap(),
                    ),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn interactive_reorder_squash_reword_matches_git_and_undo_restores_tip() {
    let root = tempfile::tempdir().unwrap();
    setup_differential_base(root.path());
    let work = clone_base(root.path(), "work");
    let twin = clone_base(root.path(), "twin");
    adopt(&work);

    let scripts = scripts_dir(root.path());
    let sequence = scripts.join("sequence.sh");
    write_script(
        &sequence,
        "#!/bin/sh\n\
         f=\"$1\"\n\
         three=$(grep ' three$' \"$f\")\n\
         two=$(grep ' two$' \"$f\")\n\
         one=$(grep ' one$' \"$f\")\n\
         { echo \"$three\"; echo \"$two\" | sed 's/^pick /squash /'; echo \"$one\" | sed 's/^pick /reword /'; } > \"$f\"\n",
    );
    let editor = scripts.join("editor.sh");
    write_script(&editor, "#!/bin/sh\nprintf 'edited\\n' > \"$1\"\n");
    let env = [
        env_path("GIT_SEQUENCE_EDITOR", &sequence),
        env_path("GIT_EDITOR", &editor),
    ];

    let before = stdout(&work, &["rev-parse", "HEAD"]);
    let rebased = git2(&work, &["rebase", "-i", "HEAD~3"], &env);
    assert!(
        rebased.status.success(),
        "git2 interactive rebase failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&rebased.stdout),
        String::from_utf8_lossy(&rebased.stderr)
    );
    git(&twin, &["rebase", "-i", "HEAD~3"], &env);

    let work_log = git(&work, &["log", "--format=%H %T %s"], &[]).stdout;
    let twin_log = git(&twin, &["log", "--format=%H %T %s"], &[]).stdout;
    assert_eq!(
        work_log, twin_log,
        "interactive rebase must match Git byte-for-byte"
    );
    let work_tree = git(&work, &["ls-tree", "-r", "-z", "HEAD"], &[]).stdout;
    let twin_tree = git(&twin, &["ls-tree", "-r", "-z", "HEAD"], &[]).stdout;
    assert_eq!(work_tree, twin_tree, "tree entries must match Git");
    assert!(
        git(&work, &["status", "--porcelain=v1", "-z"], &[])
            .stdout
            .is_empty()
    );
    git(&work, &["fsck", "--full", "--strict"], &[]);
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:rebase -i HEAD~3")
    );

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("a.txt")).unwrap(), b"one\n");
    assert_eq!(fs::read(work.join("c.txt")).unwrap(), b"three\n");
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
fn interactive_edit_stop_keeps_pending_and_continue_finishes() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_linear(root.path(), "edit");
    let scripts = scripts_dir(root.path());
    let sequence = scripts.join("edit-first.sh");
    write_script(
        &sequence,
        "#!/bin/sh\nawk 'NR == 1 { sub(/^pick /, \"edit \") } { print }' \"$1\" > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    );
    let env = [
        env_path("GIT_SEQUENCE_EDITOR", &sequence),
        ("GIT_EDITOR", "true"),
    ];
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let stopped = git2(&work, &["rebase", "-i", "HEAD~2"], &env);
    assert!(
        stopped.status.success(),
        "an edit stop must exit 0 like Git:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&stopped.stderr).contains("conflicts"),
        "an edit stop is not a conflict:\n{}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(has_pending(&work));
    assert!(work.join(".git/rebase-merge").exists());

    // `git2 commit --amend` runs inside the stopped record and keeps it active.
    let amended = git2(&work, &["commit", "--amend", "--no-edit"], &[]);
    assert!(
        amended.status.success(),
        "amending at an edit stop failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&amended.stdout),
        String::from_utf8_lossy(&amended.stderr)
    );
    assert!(has_pending(&work));

    let continued = git2(&work, &["rebase", "--continue"], &env);
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "two");
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:rebase -i HEAD~2")
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
fn interactive_conflict_stop_then_skip_finishes_and_is_undoable() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_conflict(root.path(), "skip");
    let env = [("GIT_SEQUENCE_EDITOR", "true"), ("GIT_EDITOR", "true")];
    let before = stdout(&work, &["rev-parse", "HEAD"]);
    let side = stdout(&work, &["rev-parse", "side"]);

    let stopped = git2(&work, &["rebase", "-i", "side"], &env);
    assert_eq!(
        stopped.status.code(),
        Some(1),
        "a conflict stop must exit with status 1:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(has_pending(&work));

    let skipped = git2(&work, &["rebase", "--skip"], &env);
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), side);
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"theirs\n");
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:rebase -i side")
    );

    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"ours\n");
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
fn interactive_abort_restores_pre_rebase_state_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_conflict(root.path(), "abort");
    fs::write(work.join("note.txt"), b"untracked note\n").unwrap();
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);
    let before = snapshot(&work);
    let env = [("GIT_SEQUENCE_EDITOR", "true"), ("GIT_EDITOR", "true")];

    let stopped = git2(&work, &["rebase", "-i", "side"], &env);
    assert_eq!(stopped.status.code(), Some(1));
    assert!(has_pending(&work));

    let aborted = git2(&work, &["rebase", "--abort"], &[]);
    assert!(
        aborted.status.success(),
        "{}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert!(!has_pending(&work));
    assert!(!work.join(".git/rebase-merge").exists());
    assert_eq!(snapshot(&work), before);
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
fn interactive_exec_failure_stops_and_edit_todo_then_continue_finishes() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_linear(root.path(), "exec");
    let scripts = scripts_dir(root.path());
    let no_exec = scripts.join("remove-exec.sh");
    write_script(&no_exec, "#!/bin/sh\nsed -i '/^exec /d' \"$1\"\n");
    let env = [("GIT_SEQUENCE_EDITOR", "true"), ("GIT_EDITOR", "true")];
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let stopped = git2(&work, &["rebase", "-i", "--exec", "false", "HEAD~2"], &env);
    assert_eq!(
        stopped.status.code(),
        Some(1),
        "a failed exec must stop with status 1:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&stopped.stdout),
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(has_pending(&work));
    assert!(work.join(".git/rebase-merge").exists());

    let edit_env = [
        env_path("GIT_SEQUENCE_EDITOR", &no_exec),
        ("GIT_EDITOR", "true"),
    ];
    let edited = git2(&work, &["rebase", "--edit-todo"], &edit_env);
    assert!(
        edited.status.success(),
        "{}",
        String::from_utf8_lossy(&edited.stderr)
    );
    assert!(
        has_pending(&work),
        "--edit-todo must keep the pending rebase"
    );

    let continued = git2(&work, &["rebase", "--continue"], &env);
    assert!(
        continued.status.success(),
        "{}",
        String::from_utf8_lossy(&continued.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "two");
    assert!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .contains("git2:rebase -i --exec false HEAD~2")
    );

    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
fn interactive_json_and_quit_are_refused_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_linear(root.path(), "refusals");
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let json = git2(&work, &["rebase", "-i", "--json", "HEAD~1"], &[]);
    assert_eq!(
        json.status.code(),
        Some(2),
        "`--json -i` must be a usage refusal:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&json.stdout),
        String::from_utf8_lossy(&json.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);

    let quit = git2(&work, &["rebase", "--quit"], &[]);
    assert!(!quit.status.success());
    assert!(
        String::from_utf8_lossy(&quit.stderr).contains("refused"),
        "{}",
        String::from_utf8_lossy(&quit.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[cfg(debug_assertions)]
#[test]
fn interactive_rebase_child_abort_recovers() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_diverged(root.path(), "crash");
    let before = stdout(&work, &["rev-parse", "HEAD"]);

    let env = [
        ("GIT_SEQUENCE_EDITOR", "true"),
        ("GIT2_TEST_FAILPOINT", "abort:after_prepare"),
    ];
    let crashed = git2(&work, &["rebase", "-i", "side"], &env);
    assert!(!crashed.status.success());
    assert!(has_pending(&work));
    let rolled = git2(&work, &["recover", "--rollback"], &[]);
    assert!(
        rolled.status.success(),
        "{}",
        String::from_utf8_lossy(&rolled.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);

    let env = [
        ("GIT_SEQUENCE_EDITOR", "true"),
        ("GIT2_TEST_FAILPOINT", "abort:after_head_selection"),
    ];
    let crashed = git2(&work, &["rebase", "-i", "side"], &env);
    assert!(!crashed.status.success());
    assert!(has_pending(&work));
    let recovered = git2(&work, &["recover"], &[]);
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(!has_pending(&work));
    assert_eq!(
        String::from_utf8(git2(&work, &["oplog"], &[]).stdout)
            .unwrap()
            .matches("git2:rebase -i side")
            .count(),
        1
    );
    assert!(git2(&work, &["undo"], &[]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before);
    git(&work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
fn native_merge_cherry_pick_revert_and_rebase_work_with_empty_path() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_diverged(root.path(), "no-git-path");
    let no_path = [("PATH", "")];

    // 1. Native merge under PATH="".
    let merged = git2(
        &work,
        &["merge", "--no-ff", "-m", "native merge", "side"],
        &no_path,
    );
    assert!(
        merged.status.success(),
        "merge with PATH='' failed: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
    assert!(work.join("side.txt").exists());
    assert!(git2(&work, &["undo"], &no_path).status.success());
    assert!(!work.join("side.txt").exists());

    // 2. Native cherry-pick + revert under PATH="".
    let picked = git2(&work, &["cherry-pick", "side"], &no_path);
    assert!(
        picked.status.success(),
        "cherry-pick with PATH='' failed: {}",
        String::from_utf8_lossy(&picked.stderr)
    );
    assert!(work.join("side.txt").exists());
    let reverted = git2(&work, &["revert", "HEAD"], &no_path);
    assert!(
        reverted.status.success(),
        "revert with PATH='' failed: {}",
        String::from_utf8_lossy(&reverted.stderr)
    );
    assert!(!work.join("side.txt").exists());
    assert!(git2(&work, &["undo"], &no_path).status.success());
    assert!(work.join("side.txt").exists());

    // 3. Native rebase under PATH="" on a fresh diverged repo.
    let rwork = setup_diverged(root.path(), "no-git-rebase");
    let rebased = git2(&rwork, &["rebase", "side"], &no_path);
    assert!(
        rebased.status.success(),
        "rebase with PATH='' failed: {}",
        String::from_utf8_lossy(&rebased.stderr)
    );
    assert!(rwork.join("side.txt").exists());
    assert!(rwork.join("main.txt").exists());
    assert!(git2(&rwork, &["undo"], &no_path).status.success());
    assert!(!rwork.join("side.txt").exists());

    // Conflict resolution with `git2 add` and `git2 commit` under PATH="".
    let conflict_work = setup_conflict(root.path(), "no-git-conflict");
    let stopped = git2(&conflict_work, &["merge", "side"], &no_path);
    assert_eq!(stopped.status.code(), Some(1));
    fs::write(conflict_work.join("base.txt"), b"resolved without git\n").unwrap();
    let added = git2(&conflict_work, &["add", "base.txt"], &no_path);
    assert!(
        added.status.success(),
        "conflict add with PATH='' failed: {}",
        String::from_utf8_lossy(&added.stderr)
    );
    let committed = git2(&conflict_work, &["commit", "-m", "resolved"], &no_path);
    assert!(
        committed.status.success(),
        "conflict commit with PATH='' failed: {}",
        String::from_utf8_lossy(&committed.stderr)
    );
    assert_eq!(
        fs::read_to_string(conflict_work.join("base.txt")).unwrap(),
        "resolved without git\n"
    );
    git(&conflict_work, &["fsck", "--full", "--strict"], &[]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_rebase_autosquash_update_refs_and_rebase_merges() {
    let root = tempfile::tempdir().unwrap();

    // 1. `--autosquash` + `--update-refs` under PATH="" with GIT_SEQUENCE_EDITOR=true.
    let work = root.path().join("stack-update-refs");
    init_repo(&work);
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "base"], &[]);
    git(&work, &["branch", "upstream-tip"], &[]);

    // Stacked branch `feat-1` then `feat-2` with a fixup! commit.
    git(&work, &["checkout", "--quiet", "-b", "feat-1"], &[]);
    fs::write(work.join("f1.txt"), b"f1\n").unwrap();
    git(&work, &["add", "f1.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "add f1"], &[]);

    git(&work, &["checkout", "--quiet", "-b", "feat-2"], &[]);
    fs::write(work.join("f2.txt"), b"f2\n").unwrap();
    git(&work, &["add", "f2.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "add f2"], &[]);
    fs::write(work.join("f1.txt"), b"f1 fixed\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "fixup! add f1"], &[]);

    // Advance `main` with a disjoint commit.
    git(&work, &["checkout", "--quiet", "main"], &[]);
    fs::write(work.join("main.txt"), b"main\n").unwrap();
    git(&work, &["add", "main.txt"], &[]);
    git(&work, &["commit", "--quiet", "-m", "advance main"], &[]);
    git(&work, &["checkout", "--quiet", "feat-2"], &[]);
    adopt(&work);

    let before_f1 = stdout(&work, &["rev-parse", "feat-1"]);
    let before_f2 = stdout(&work, &["rev-parse", "feat-2"]);
    let env = [
        ("PATH", ""),
        ("GIT_SEQUENCE_EDITOR", "true"),
        ("GIT_EDITOR", "true"),
    ];
    let out = git2(
        &work,
        &["rebase", "-i", "--autosquash", "--update-refs", "main"],
        &env,
    );
    assert!(
        out.status.success(),
        "autosquash+update-refs failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after_f1 = stdout(&work, &["rev-parse", "feat-1"]);
    let after_f2 = stdout(&work, &["rev-parse", "feat-2"]);
    assert_ne!(after_f1, before_f1, "feat-1 must advance via --update-refs");
    assert_ne!(after_f2, before_f2);
    assert_eq!(
        fs::read_to_string(work.join("f1.txt")).unwrap(),
        "f1 fixed\n"
    );
    assert!(work.join("main.txt").exists());
    // `fixup! add f1` must have been squashed into `add f1` (so only 2 commits above main).
    assert_eq!(stdout(&work, &["rev-list", "--count", "main..feat-2"]), "2");
    git(&work, &["fsck", "--full", "--strict"], &[]);

    // Undo restores BOTH feat-1 and feat-2 atomically!
    assert!(git2(&work, &["undo"], &[("PATH", "")]).status.success());
    assert_eq!(stdout(&work, &["rev-parse", "feat-1"]), before_f1);
    assert_eq!(stdout(&work, &["rev-parse", "feat-2"]), before_f2);

    // 2. `--rebase-merges` preserves merge topology under PATH="".
    let mwork = root.path().join("rebase-merges");
    init_repo(&mwork);
    fs::write(mwork.join("base.txt"), b"base\n").unwrap();
    git(&mwork, &["add", "base.txt"], &[]);
    git(&mwork, &["commit", "--quiet", "-m", "base"], &[]);

    git(&mwork, &["checkout", "--quiet", "-b", "topic"], &[]);
    fs::write(mwork.join("t1.txt"), b"t1\n").unwrap();
    git(&mwork, &["add", "t1.txt"], &[]);
    git(&mwork, &["commit", "--quiet", "-m", "t1"], &[]);

    git(&mwork, &["checkout", "--quiet", "-b", "sub"], &[]);
    fs::write(mwork.join("sub.txt"), b"sub\n").unwrap();
    git(&mwork, &["add", "sub.txt"], &[]);
    git(&mwork, &["commit", "--quiet", "-m", "sub"], &[]);

    git(&mwork, &["checkout", "--quiet", "topic"], &[]);
    fs::write(mwork.join("t2.txt"), b"t2\n").unwrap();
    git(&mwork, &["add", "t2.txt"], &[]);
    git(&mwork, &["commit", "--quiet", "-m", "t2"], &[]);
    git(
        &mwork,
        &["merge", "--quiet", "--no-ff", "-m", "merge sub", "sub"],
        &[],
    );

    git(&mwork, &["checkout", "--quiet", "main"], &[]);
    fs::write(mwork.join("m.txt"), b"m\n").unwrap();
    git(&mwork, &["add", "m.txt"], &[]);
    git(&mwork, &["commit", "--quiet", "-m", "main advance"], &[]);
    git(&mwork, &["checkout", "--quiet", "topic"], &[]);
    adopt(&mwork);

    let rm_out = git2(
        &mwork,
        &["rebase", "--rebase-merges", "main"],
        &[("PATH", "")],
    );
    assert!(
        rm_out.status.success(),
        "rebase --rebase-merges failed: {}",
        String::from_utf8_lossy(&rm_out.stderr)
    );
    let parents = stdout(&mwork, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "rebased merge commit must still have 2 parents: {parents}"
    );
    assert!(mwork.join("m.txt").exists());
    assert!(mwork.join("sub.txt").exists());
    git(&mwork, &["fsck", "--full", "--strict"], &[]);
}
