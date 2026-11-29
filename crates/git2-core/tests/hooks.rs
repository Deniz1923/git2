#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::amend::{self, AmendMessage};
use git2_core::commit;
use git2_core::commit::CommitOptions;
use git2_core::hooks::HookOptions;
use git2_core::oplog::{self, OplogOptions};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restore;
use git2_core::signing::SignRequest;
use git2_core::stage;
use git2_core::switch::{self, SwitchTarget};
use git2_core::transaction::{self, Failpoint, RecoveryOutcome, RecoveryRepository};
use git2_core::undo;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Hook Test")
        .env("GIT_AUTHOR_EMAIL", "hooks@example.invalid")
        .env("GIT_COMMITTER_NAME", "Hook Test")
        .env("GIT_COMMITTER_EMAIL", "hooks@example.invalid")
        .output()
        .expect("Git must be installed for differential tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_os(directory: &Path, arguments: &[OsString]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Hook Test")
        .env("GIT_AUTHOR_EMAIL", "hooks@example.invalid")
        .env("GIT_COMMITTER_NAME", "Hook Test")
        .env("GIT_COMMITTER_EMAIL", "hooks@example.invalid")
        .output()
        .expect("Git must be installed for differential tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_adopted_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Hook Test"]);
    git(
        dir.path(),
        &["config", "user.email", "hooks@example.invalid"],
    );
    LocalRepository::discover(dir.path())
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
    dir
}

fn init_plain_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Hook Test"]);
    git(
        dir.path(),
        &["config", "user.email", "hooks@example.invalid"],
    );
    dir
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn options() -> HookOptions {
    HookOptions {
        run_hooks: true,
        no_verify: false,
    }
}

fn commit_options() -> CommitOptions<'static> {
    CommitOptions {
        sign: SignRequest::Configured,
        hooks: options(),
    }
}

fn write_hook(path: &Path, script: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn default_hook(dir: &Path, name: &str, script: &str) {
    write_hook(&dir.join(".git/hooks").join(name), script);
}

fn operation_kinds(dir: &Path) -> Vec<String> {
    let store = RecoveryStore::open(dir.join(".git")).unwrap();
    oplog::read(&store, &OplogOptions::default())
        .unwrap()
        .into_iter()
        .map(|entry| String::from_utf8_lossy(entry.kind.as_ref()).into_owned())
        .collect()
}

fn head_oid(dir: &Path) -> String {
    String::from_utf8(git(dir, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn tree_oid(dir: &Path) -> String {
    String::from_utf8(git(dir, &["rev-parse", "HEAD^{tree}"]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn commit_message(dir: &Path) -> Vec<u8> {
    let raw = git(dir, &["cat-file", "commit", "HEAD"]).stdout;
    let separator = raw
        .windows(2)
        .position(|window| window == b"\n\n")
        .expect("commit has a message separator");
    raw[separator + 2..].to_vec()
}

#[test]
fn hooks_are_refused_without_opt_in_and_no_verify_skips_them() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    let root = commit::apply(&repository, "root").unwrap();

    fs::write(dir.path().join("f.txt"), b"v2\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 1\n");

    let error = commit::apply(&repository, "blocked").unwrap_err();
    assert!(error.to_string().contains("pre-commit"), "{error}");
    assert!(error.to_string().contains("run-hooks"), "{error}");
    assert_eq!(head_oid(dir.path()), root.commit_oid.to_hex());

    // `--no-verify` skips the hook without any opt-in.
    let skipped = commit::apply_with_options(
        &repository,
        "no verify",
        CommitOptions {
            sign: SignRequest::Configured,
            hooks: HookOptions {
                run_hooks: false,
                no_verify: true,
            },
        },
    )
    .unwrap();
    assert_eq!(head_oid(dir.path()), skipped.commit_oid.to_hex());

    // A config opt-in runs the hook, so it now fails on its own exit status.
    fs::write(dir.path().join("f.txt"), b"v3\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    git(dir.path(), &["config", "git2.runHooks", "true"]);
    let configured_repo = repo(dir.path());
    let error = commit::apply(&configured_repo, "configured hook").unwrap_err();
    assert!(error.to_string().contains("pre-commit"), "{error}");
    assert!(error.to_string().contains("hook failed"), "{error}");
    git(dir.path(), &["config", "--unset", "git2.runHooks"]);

    // Explicit opt-in with a passing hook commits normally.
    fs::write(dir.path().join("f.txt"), b"v4\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 0\n");
    let outcome = commit::apply_with_options(&repository, "opted in", commit_options()).unwrap();
    assert_eq!(head_oid(dir.path()), outcome.commit_oid.to_hex());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn failing_pre_commit_snapshots_hook_mutations_and_undo_restores_them() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    let root = commit::apply(&repository, "root").unwrap();

    fs::write(dir.path().join("f.txt"), b"v2\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(
        dir.path(),
        "pre-commit",
        "#!/bin/sh\nprintf 'created by hook\\n' > hook-created.txt\nexit 1\n",
    );

    let error =
        commit::apply_with_options(&repository, "must not land", commit_options()).unwrap_err();
    assert!(error.to_string().contains("pre-commit"), "{error}");
    assert!(error.to_string().contains("hook failed"), "{error}");
    assert_eq!(head_oid(dir.path()), root.commit_oid.to_hex());
    assert_eq!(
        fs::read(dir.path().join("hook-created.txt")).unwrap(),
        b"created by hook\n"
    );

    let kinds = operation_kinds(dir.path());
    assert!(
        kinds.iter().any(|kind| kind == "git2:pre-hook"),
        "missing pre-hook snapshot: {kinds:?}"
    );
    assert!(
        kinds.iter().any(|kind| kind == "git2:hooks"),
        "missing post-hook snapshot: {kinds:?}"
    );

    undo::apply(&repository).unwrap();
    assert!(!dir.path().join("hook-created.txt").exists());
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"v2\n");
    assert_eq!(head_oid(dir.path()), root.commit_oid.to_hex());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn formatter_pre_commit_staged_content_matches_real_git() {
    let plain_dir = init_plain_repo();
    let adopted_dir = init_adopted_repo();
    let script = "#!/bin/sh\nprintf 'formatted\\n' > f.txt\ngit add f.txt\nexit 0\n";
    for dir in [plain_dir.path(), adopted_dir.path()] {
        fs::write(dir.join("f.txt"), b"original\n").unwrap();
        default_hook(dir, "pre-commit", script);
    }

    git(plain_dir.path(), &["add", "f.txt"]);
    git(plain_dir.path(), &["commit", "-m", "formatted commit"]);

    let repository = repo(adopted_dir.path());
    stage::apply(&repository, adopted_dir.path(), true, &[]).unwrap();
    let outcome =
        commit::apply_with_options(&repository, "formatted commit", commit_options()).unwrap();

    assert_eq!(tree_oid(plain_dir.path()), outcome.tree_oid.to_hex());
    assert_eq!(tree_oid(adopted_dir.path()), tree_oid(plain_dir.path()));
    assert_eq!(
        fs::read(adopted_dir.path().join("f.txt")).unwrap(),
        b"formatted\n"
    );
    assert_eq!(
        commit_message(adopted_dir.path()),
        commit_message(plain_dir.path())
    );
    git(adopted_dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn commit_msg_rewrite_matches_real_git() {
    let plain_dir = init_plain_repo();
    let adopted_dir = init_adopted_repo();
    let script = "#!/bin/sh\nprintf 'rewritten subject\\n\\nbody line\\n' > \"$1\"\nexit 0\n";
    for dir in [plain_dir.path(), adopted_dir.path()] {
        fs::write(dir.join("f.txt"), b"content\n").unwrap();
        default_hook(dir, "commit-msg", script);
    }

    git(plain_dir.path(), &["add", "f.txt"]);
    git(plain_dir.path(), &["commit", "-m", "original subject"]);

    let repository = repo(adopted_dir.path());
    stage::apply(&repository, adopted_dir.path(), true, &[]).unwrap();
    let outcome =
        commit::apply_with_options(&repository, "original subject", commit_options()).unwrap();

    assert_eq!(tree_oid(adopted_dir.path()), tree_oid(plain_dir.path()));
    assert_eq!(outcome.tree_oid.to_hex(), tree_oid(plain_dir.path()));
    assert_eq!(
        commit_message(adopted_dir.path()),
        b"rewritten subject\n\nbody line\n"
    );
    assert_eq!(
        commit_message(adopted_dir.path()),
        commit_message(plain_dir.path())
    );
    git(adopted_dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn post_commit_failure_only_warns() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(dir.path(), "post-commit", "#!/bin/sh\nexit 7\n");

    let outcome =
        commit::apply_with_options(&repository, "with failing post", commit_options()).unwrap();
    assert_eq!(head_oid(dir.path()), outcome.commit_oid.to_hex());
    assert!(
        outcome.warnings.iter().any(|w| w.contains("post-commit")),
        "{:?}",
        outcome.warnings
    );
    assert!(
        outcome.warnings.iter().any(|w| w.contains('7')),
        "{:?}",
        outcome.warnings
    );
    assert!(
        transaction::pending(&transaction::RecoveryRepository::open(dir.path()).unwrap())
            .unwrap()
            .is_none()
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn core_hooks_path_supports_byte_unsafe_relative_directories() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();

    let mut hook_dir_name = OsString::from_vec(b"-hooks \xff dir".to_vec());
    hook_dir_name.push(" more");
    let hook_dir = dir.path().join(hook_dir_name);
    write_hook(
        &hook_dir.join("pre-commit"),
        "#!/bin/sh\nprintf 'from custom path\\n' > marker.txt\nexit 0\n",
    );
    git_os(
        dir.path(),
        &[
            OsString::from("config"),
            OsString::from("core.hooksPath"),
            hook_dir.file_name().unwrap().to_os_string(),
        ],
    );

    let configured_repo = repo(dir.path());
    let outcome =
        commit::apply_with_options(&configured_repo, "custom hooks path", commit_options())
            .unwrap();
    assert_eq!(outcome.commit_oid.to_hex(), head_oid(dir.path()));
    assert_eq!(
        fs::read(dir.path().join("marker.txt")).unwrap(),
        b"from custom path\n"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn post_checkout_arguments_match_git_for_a_branch_switch() {
    let plain_dir = init_plain_repo();
    let adopted_dir = init_adopted_repo();
    for dir in [plain_dir.path(), adopted_dir.path()] {
        fs::write(dir.join("f.txt"), b"first\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-m", "first commit"]);
        git(dir, &["branch", "base"]);
        fs::write(dir.join("f.txt"), b"second\n").unwrap();
        git(dir, &["commit", "-am", "second commit"]);
        default_hook(
            dir,
            "post-checkout",
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> hookargs\nexit 0\n",
        );
    }

    let old_git = head_oid(plain_dir.path());
    let new_git = String::from_utf8(git(plain_dir.path(), &["rev-parse", "base"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    git(plain_dir.path(), &["checkout", "--quiet", "base"]);
    let git_args = fs::read_to_string(plain_dir.path().join("hookargs")).unwrap();
    assert_eq!(git_args, format!("{old_git} {new_git} 1\n"));

    let repository = repo(adopted_dir.path());
    let old_git2 = head_oid(adopted_dir.path());
    let new_git2 = String::from_utf8(git(adopted_dir.path(), &["rev-parse", "base"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    switch::apply_with_options(
        &repository,
        &SwitchTarget::Branch("base".to_owned()),
        options(),
    )
    .unwrap();
    let git2_args = fs::read_to_string(adopted_dir.path().join("hookargs")).unwrap();
    assert_eq!(git2_args, format!("{old_git2} {new_git2} 1\n"));

    // Both twins report the same transition by subject even though commit IDs differ.
    for (dir, args) in [
        (plain_dir.path(), &git_args),
        (adopted_dir.path(), &git2_args),
    ] {
        let mut parts = args.trim().split(' ');
        let old_subject = String::from_utf8(
            git(dir, &["log", "-1", "--format=%s", parts.next().unwrap()]).stdout,
        )
        .unwrap();
        let new_subject = String::from_utf8(
            git(dir, &["log", "-1", "--format=%s", parts.next().unwrap()]).stdout,
        )
        .unwrap();
        assert_eq!(old_subject.trim(), "second commit");
        assert_eq!(new_subject.trim(), "first commit");
        assert_eq!(parts.next(), Some("1"));
    }
    git(adopted_dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn prepare_commit_msg_receives_git_style_arguments() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(
        dir.path(),
        "prepare-commit-msg",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" > prepare-args\nexit 0\n",
    );

    commit::apply_with_options(&repository, "with prepare hook", commit_options()).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("prepare-args")).unwrap(),
        ".git/COMMIT_EDITMSG message\n"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn post_checkout_failure_warns_but_switch_succeeds() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"first\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    commit::apply(&repository, "first commit").unwrap();
    git(dir.path(), &["branch", "base"]);
    fs::write(dir.path().join("f.txt"), b"second\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    commit::apply(&repository, "second commit").unwrap();
    default_hook(dir.path(), "post-checkout", "#!/bin/sh\nexit 4\n");

    let outcome = switch::apply_with_options(
        &repository,
        &SwitchTarget::Branch("base".to_owned()),
        options(),
    )
    .unwrap();
    assert!(outcome.changed);
    assert!(
        outcome.warnings.iter().any(|w| w.contains("post-checkout")),
        "{:?}",
        outcome.warnings
    );
    assert!(
        outcome.warnings.iter().any(|w| w.contains('4')),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"first\n");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn amend_runs_hooks_and_a_failing_pre_commit_keeps_the_snapshot() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    commit::apply(&repository, "root").unwrap();

    fs::write(dir.path().join("f.txt"), b"v2\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(
        dir.path(),
        "commit-msg",
        "#!/bin/sh\nprintf 'amended by hook\\n' > \"$1\"\nexit 0\n",
    );
    let amended =
        amend::apply_with_options(&repository, AmendMessage::NoEdit, commit_options()).unwrap();
    assert_eq!(commit_message(dir.path()), b"amended by hook\n");
    assert_eq!(head_oid(dir.path()), amended.commit_oid.to_hex());

    fs::write(dir.path().join("f.txt"), b"v3\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 1\n");
    let error = amend::apply_with_options(
        &repository,
        AmendMessage::Message("blocked"),
        commit_options(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("pre-commit"), "{error}");
    assert!(error.to_string().contains("hook failed"), "{error}");
    assert_eq!(head_oid(dir.path()), amended.commit_oid.to_hex());
    let kinds = operation_kinds(dir.path());
    assert!(kinds.iter().any(|kind| kind == "git2:pre-hook"));
    assert!(kinds.iter().any(|kind| kind == "git2:hooks"));

    // One undo restores the pre-hook view (the state after the successful amend); the failed
    // amend never moved HEAD and its hook changes remain reachable in the snapshot chain.
    undo::apply(&repository).unwrap();
    assert_eq!(head_oid(dir.path()), amended.commit_oid.to_hex());
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"v3\n");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn post_commit_hook_mutations_are_journaled_and_undo_restores_them() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("a.txt"), b"v0\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "seed"]);
    let seed = head_oid(dir.path());
    let repository = repo(dir.path());

    default_hook(
        dir.path(),
        "post-commit",
        "#!/bin/sh\nprintf 'hook-touched\\n' > a.txt\nprintf 'hook-created\\n' > 'hook-created.txt'\nprintf 'odd\\n' > '-spaced name.txt'\n",
    );
    fs::write(dir.path().join("a.txt"), b"v1\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    let staged_index = git(dir.path(), &["ls-files", "--stage", "-z"]).stdout;
    let outcome =
        commit::apply_with_options(&repository, "hooked commit", commit_options()).unwrap();
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(
        fs::read(dir.path().join("a.txt")).unwrap(),
        b"hook-touched\n"
    );
    assert_eq!(
        fs::read(dir.path().join("hook-created.txt")).unwrap(),
        b"hook-created\n"
    );
    assert_eq!(
        fs::read(dir.path().join("-spaced name.txt")).unwrap(),
        b"odd\n"
    );

    // The post-hook mutations are a durable git2:hooks operation rather than an unjournaled
    // outside change, so undo no longer refuses and removes them first.
    let kinds = operation_kinds(dir.path());
    assert_eq!(
        kinds
            .iter()
            .filter(|kind| kind.as_str() == "git2:hooks")
            .count(),
        1,
        "{kinds:?}"
    );
    undo::apply(&repository).unwrap();
    assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"v1\n");
    assert!(!dir.path().join("hook-created.txt").exists());
    assert!(!dir.path().join("-spaced name.txt").exists());
    assert_eq!(head_oid(dir.path()), outcome.commit_oid.to_hex());
    assert_eq!(
        git(dir.path(), &["ls-files", "--stage", "-z"]).stdout,
        staged_index
    );

    // Undo of the undo re-applies the hook snapshot, the documented undo/redo semantics.
    undo::apply(&repository).unwrap();
    assert_eq!(
        fs::read(dir.path().join("a.txt")).unwrap(),
        b"hook-touched\n"
    );
    assert_eq!(
        fs::read(dir.path().join("hook-created.txt")).unwrap(),
        b"hook-created\n"
    );

    // The whole hooked commit can also be rolled back to its byte-exact pre-commit view.
    let store = RecoveryStore::open(dir.path().join(".git")).unwrap();
    let entries = oplog::read(&store, &OplogOptions::default()).unwrap();
    let commit_before = entries
        .iter()
        .find(|entry| entry.kind == "git2:commit")
        .expect("commit operation is recorded")
        .operation
        .before;
    restore::apply(&repository, commit_before).unwrap();
    assert_eq!(head_oid(dir.path()), seed);
    assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"v1\n");
    assert!(!dir.path().join("hook-created.txt").exists());
    assert!(!dir.path().join("-spaced name.txt").exists());
    assert_eq!(
        git(dir.path(), &["ls-files", "--stage", "-z"]).stdout,
        staged_index
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn silent_post_commit_hook_appends_no_hook_operation() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(dir.path(), "post-commit", "#!/bin/sh\nexit 0\n");

    commit::apply_with_options(&repository, "silent hook", commit_options()).unwrap();
    let kinds = operation_kinds(dir.path());
    assert!(
        !kinds.iter().any(|kind| kind == "git2:hooks"),
        "a hook that changed nothing must not add undo noise: {kinds:?}"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn failing_post_commit_hook_still_snapshots_its_mutations() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(
        dir.path(),
        "post-commit",
        "#!/bin/sh\nprintf 'changed by failing hook\\n' > f.txt\nexit 3\n",
    );

    let outcome =
        commit::apply_with_options(&repository, "failing post", commit_options()).unwrap();
    assert!(outcome.warnings.iter().any(|w| w.contains("post-commit")));
    assert_eq!(
        fs::read(dir.path().join("f.txt")).unwrap(),
        b"changed by failing hook\n"
    );
    let kinds = operation_kinds(dir.path());
    assert!(kinds.iter().any(|kind| kind == "git2:hooks"), "{kinds:?}");

    undo::apply(&repository).unwrap();
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"v1\n");
    assert_eq!(head_oid(dir.path()), outcome.commit_oid.to_hex());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn amend_post_commit_hook_mutations_are_journaled_and_undoable() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    let repository = repo(dir.path());
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    commit::apply(&repository, "root").unwrap();

    fs::write(dir.path().join("f.txt"), b"v2\n").unwrap();
    stage::apply(&repository, dir.path(), true, &[]).unwrap();
    default_hook(
        dir.path(),
        "post-commit",
        "#!/bin/sh\nprintf 'amend-hook\\n' > f.txt\nprintf 'amend-created\\n' > amend-created.txt\n",
    );
    let root = head_oid(dir.path());
    let amended =
        amend::apply_with_options(&repository, AmendMessage::NoEdit, commit_options()).unwrap();
    assert_ne!(amended.commit_oid.to_hex(), root);
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"amend-hook\n");
    let kinds = operation_kinds(dir.path());
    assert!(kinds.iter().any(|kind| kind == "git2:hooks"), "{kinds:?}");

    undo::apply(&repository).unwrap();
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"v2\n");
    assert!(!dir.path().join("amend-created.txt").exists());
    assert_eq!(head_oid(dir.path()), amended.commit_oid.to_hex());

    undo::apply(&repository).unwrap();
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"amend-hook\n");
    assert_eq!(
        fs::read(dir.path().join("amend-created.txt")).unwrap(),
        b"amend-created\n"
    );
    assert_eq!(head_oid(dir.path()), amended.commit_oid.to_hex());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn post_checkout_hook_mutations_are_journaled_and_undoable() {
    let dir = init_adopted_repo();
    fs::write(dir.path().join("f.txt"), b"first\n").unwrap();
    git(dir.path(), &["add", "f.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "first commit"]);
    git(dir.path(), &["branch", "base"]);
    fs::write(dir.path().join("f.txt"), b"second\n").unwrap();
    git(dir.path(), &["add", "f.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "second commit"]);
    default_hook(
        dir.path(),
        "post-checkout",
        "#!/bin/sh\nprintf 'checkout-hook\\n' > f.txt\nprintf 'checkout-created\\n' > checkout-created.txt\n",
    );
    let repository = repo(dir.path());

    let outcome = switch::apply_with_options(
        &repository,
        &SwitchTarget::Branch("base".to_owned()),
        options(),
    )
    .unwrap();
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
    assert_eq!(
        fs::read(dir.path().join("f.txt")).unwrap(),
        b"checkout-hook\n"
    );
    assert_eq!(
        fs::read(dir.path().join("checkout-created.txt")).unwrap(),
        b"checkout-created\n"
    );
    let kinds = operation_kinds(dir.path());
    assert!(kinds.iter().any(|kind| kind == "git2:hooks"), "{kinds:?}");

    undo::apply(&repository).unwrap();
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"first\n");
    assert!(!dir.path().join("checkout-created.txt").exists());
    assert_eq!(
        head_oid(dir.path()),
        String::from_utf8(git(dir.path(), &["rev-parse", "base"]).stdout)
            .unwrap()
            .trim()
    );

    undo::apply(&repository).unwrap();
    assert_eq!(
        fs::read(dir.path().join("f.txt")).unwrap(),
        b"checkout-hook\n"
    );
    assert_eq!(
        fs::read(dir.path().join("checkout-created.txt")).unwrap(),
        b"checkout-created\n"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn hook_enabled_commit_failpoints_recover_and_rollback() {
    for (failpoint, expect_commit) in [
        (Failpoint::AfterPrepare, false),
        (Failpoint::BeforeAction(0), true),
    ] {
        let dir = init_adopted_repo();
        fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
        let repository = repo(dir.path());
        stage::apply(&repository, dir.path(), true, &[]).unwrap();
        default_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 0\n");

        let error = commit::apply_with_options_with_hook(
            &repository,
            "crash with hooks",
            commit_options(),
            |fp| {
                if fp == failpoint {
                    Err(git2_core::Error::Io(io::Error::other("injected failure")))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected failure"));

        let recovery_repo = RecoveryRepository::open(dir.path()).unwrap();
        let outcome = transaction::recover(&recovery_repo).unwrap();
        if expect_commit {
            assert!(
                matches!(outcome, RecoveryOutcome::Finalized { .. }),
                "unexpected recovery outcome: {outcome:?}"
            );
            assert!(dir.path().join(".git/refs/heads/main").exists());
        } else {
            assert!(
                matches!(outcome, RecoveryOutcome::Aborted { .. }),
                "unexpected recovery outcome: {outcome:?}"
            );
            assert!(!dir.path().join(".git/refs/heads/main").exists());
        }
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}
