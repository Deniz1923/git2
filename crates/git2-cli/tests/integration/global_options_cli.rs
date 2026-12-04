//! End-to-end coverage for Git global options, discovery context, and `[alias]` expansion.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_env(directory, arguments, &[])
}

fn git2_env(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for &(key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    git(directory, &["config", "user.name", "Test User"]);
    git(directory, &["config", "user.email", "test@example.invalid"]);
}

fn init_adopted_with_commit(directory: &Path, file: &str, message: &str) -> String {
    init_repo(directory);
    fs::write(directory.join(file), b"committed\n").unwrap();
    assert_success(&git2(directory, &["adopt"]), "adopt");
    assert_success(&git2(directory, &["add", file]), "add committed file");
    assert_success(
        &git2(directory, &["commit", "-m", message]),
        "commit fixture",
    );
    rev_parse(directory)
}

fn rev_parse(directory: &Path) -> String {
    stdout(&git(directory, &["rev-parse", "HEAD"]))
        .trim()
        .to_owned()
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn change_directory_accepts_repetition_and_empty_values() {
    let outer = tempfile::tempdir().unwrap();
    let repo = outer.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    fs::create_dir(repo.join("a")).unwrap();
    fs::write(repo.join("a/file.txt"), b"nested\n").unwrap();

    let simple = git2(outer.path(), &["-C", "repo", "status"]);
    assert_success(&simple, "git2 -C repo status");
    assert!(stdout(&simple).contains("a/file.txt"));

    let stacked = git2(outer.path(), &["-C", "repo", "-C", "a", "status"]);
    assert_success(&stacked, "git2 -C repo -C a status");
    assert!(stdout(&stacked).contains("a/file.txt"));

    let empty = git2(outer.path(), &["-C", "", "-C", "repo", "status"]);
    assert_success(&empty, "empty -C is a no-op");

    let missing = git2(outer.path(), &["-C", "missing", "status"]);
    assert!(!missing.status.success());
    assert!(stderr(&missing).contains("cannot change to"));
}

#[test]
fn config_override_controls_reflog_policy() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("one.txt"), b"one\n").unwrap();

    assert_success(&git2(directory.path(), &["adopt"]), "adopt");
    assert_success(&git2(directory.path(), &["add", "one.txt"]), "add one.txt");
    assert_success(
        &git2(
            directory.path(),
            &[
                "-c",
                "core.logAllRefUpdates=false",
                "commit",
                "-m",
                "no reflog",
            ],
        ),
        "commit with reflog disabled",
    );
    let branch_log = directory.path().join(".git/logs/refs/heads/main");
    assert!(
        !branch_log.exists(),
        "core.logAllRefUpdates=false must suppress a new branch reflog"
    );

    fs::write(directory.path().join("two.txt"), b"two\n").unwrap();
    assert_success(&git2(directory.path(), &["add", "two.txt"]), "add two.txt");
    assert_success(
        &git2(directory.path(), &["commit", "-m", "with reflog"]),
        "commit with default reflog policy",
    );
    let log = String::from_utf8(fs::read(&branch_log).unwrap()).unwrap();
    assert_eq!(log.lines().count(), 1);
}

#[test]
fn config_override_without_value_means_true_and_empty_name_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("file.txt"), b"data\n").unwrap();

    assert_success(&git2(directory.path(), &["adopt"]), "adopt");
    assert_success(
        &git2(directory.path(), &["add", "file.txt"]),
        "add file.txt",
    );
    assert_success(
        &git2(
            directory.path(),
            &[
                "-c",
                "user.name",
                "-c",
                "user.email=implicit@example.invalid",
                "commit",
                "-m",
                "implicit true",
            ],
        ),
        "commit with -c name",
    );
    let author = stdout(&git(directory.path(), &["log", "-1", "--format=%an"]));
    assert_eq!(author.trim(), "true");

    let fresh = tempfile::tempdir().unwrap();
    init_repo(fresh.path());
    let refused = git2(fresh.path(), &["-c", "=bad", "adopt"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(stderr(&refused).contains("empty configuration name"));
    assert!(
        !fresh.path().join(".git/git2").exists(),
        "the refusal must happen before creating recovery state"
    );
}

#[test]
fn config_override_sets_commit_author() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("file.txt"), b"data\n").unwrap();

    assert_success(&git2(directory.path(), &["adopt"]), "adopt");
    assert_success(
        &git2(directory.path(), &["add", "file.txt"]),
        "add file.txt",
    );
    assert_success(
        &git2(
            directory.path(),
            &[
                "-c",
                "user.name=Override Author",
                "-c",
                "user.email=override@example.invalid",
                "commit",
                "-m",
                "override author",
            ],
        ),
        "commit with -c identity",
    );

    let author = stdout(&git(directory.path(), &["log", "-1", "--format=%an <%ae>"]));
    assert_eq!(author.trim(), "Override Author <override@example.invalid>");
}

#[test]
fn explicit_git_dir_and_work_tree_support_separate_git_dir() {
    let outer = tempfile::tempdir().unwrap();
    let git_dir = outer.path().join("gitdir");
    let work_tree = outer.path().join("wt");
    git(
        outer.path(),
        &[
            "init",
            "--quiet",
            "--separate-git-dir",
            git_dir.to_str().unwrap(),
            "wt",
        ],
    );
    git(work_tree.as_path(), &["config", "user.name", "Test User"]);
    git(
        work_tree.as_path(),
        &["config", "user.email", "test@example.invalid"],
    );
    fs::write(work_tree.join("file.txt"), b"separate\n").unwrap();

    let split = git2(
        outer.path(),
        &[
            "--git-dir",
            git_dir.to_str().unwrap(),
            "--work-tree",
            work_tree.to_str().unwrap(),
            "status",
        ],
    );
    assert_success(&split, "explicit --git-dir/--work-tree");
    assert!(stdout(&split).contains("file.txt"));

    let equals = format!("--git-dir={}", git_dir.display());
    let work_tree_equals = format!("--work-tree={}", work_tree.display());
    let equals_output = git2(outer.path(), &[&equals, &work_tree_equals, "status"]);
    assert_success(&equals_output, "equals form of --git-dir/--work-tree");

    let unrelated = outer.path().join("unrelated");
    fs::create_dir(&unrelated).unwrap();
    let refused = git2(
        outer.path(),
        &[
            "--git-dir",
            git_dir.to_str().unwrap(),
            "--work-tree",
            unrelated.to_str().unwrap(),
            "status",
        ],
    );
    assert!(
        !refused.status.success(),
        "a mismatched --work-tree must be refused"
    );
    assert!(!git_dir.join("git2").exists());
}

#[test]
fn environment_git_dir_and_work_tree_are_honored() {
    let outer = tempfile::tempdir().unwrap();
    let repo = outer.path().join("repo");
    fs::create_dir(&repo).unwrap();
    init_repo(&repo);
    fs::write(repo.join("env-file.txt"), b"env\n").unwrap();

    let git_dir = repo.join(".git");
    let output = git2_env(
        outer.path(),
        &["status"],
        &[
            ("GIT_DIR", git_dir.to_str().unwrap()),
            ("GIT_WORK_TREE", repo.to_str().unwrap()),
        ],
    );
    assert_success(&output, "GIT_DIR/GIT_WORK_TREE discovery");
    assert!(stdout(&output).contains("env-file.txt"));
}

#[test]
fn explicit_git_dir_work_tree_routes_recovery_and_debug_commands() {
    let target_parent = tempfile::tempdir().unwrap();
    let target = target_parent.path().join("target");
    fs::create_dir(&target).unwrap();
    let target_head = init_adopted_with_commit(&target, "target.txt", "target commit");

    let cwd_parent = tempfile::tempdir().unwrap();
    let cwd_repo = cwd_parent.path().join("cwd-repo");
    fs::create_dir(&cwd_repo).unwrap();
    init_repo(&cwd_repo);
    fs::write(cwd_repo.join("cwd.txt"), b"cwd\n").unwrap();
    git(&cwd_repo, &["add", "cwd.txt"]);
    git(&cwd_repo, &["commit", "--quiet", "-m", "cwd commit"]);
    let cwd_head = rev_parse(&cwd_repo);

    let git_dir = target.join(".git");
    let git_dir = git_dir.to_str().unwrap();
    let work_tree = target.to_str().unwrap();

    let oplog = git2(
        &cwd_repo,
        &["--git-dir", git_dir, "--work-tree", work_tree, "oplog"],
    );
    assert_success(&oplog, "explicit-context oplog");
    assert!(stdout(&oplog).contains("commit"));

    let status = git2(
        &cwd_repo,
        &[
            "--git-dir",
            git_dir,
            "--work-tree",
            work_tree,
            "recover",
            "--status",
        ],
    );
    assert_success(&status, "explicit-context recover --status");
    assert!(stdout(&status).contains("no pending transaction"));

    let cat_object = git2(
        &cwd_repo,
        &[
            "--git-dir",
            git_dir,
            "--work-tree",
            work_tree,
            "debug",
            "cat-object",
            &target_head,
        ],
    );
    assert_success(&cat_object, "explicit-context debug cat-object");
    let expected = git(&target, &["cat-file", "-p", &target_head]);
    assert_eq!(cat_object.stdout, expected.stdout);

    let undone = git2(
        &cwd_repo,
        &["--git-dir", git_dir, "--work-tree", work_tree, "undo"],
    );
    assert_success(&undone, "explicit-context undo");
    assert!(
        !git2(&target, &["log"]).status.success(),
        "undo must affect the explicitly selected repository"
    );
    assert_eq!(
        rev_parse(&cwd_repo),
        cwd_head,
        "cwd repository must not move"
    );
}

#[test]
fn environment_git_dir_work_tree_routes_undo() {
    let target_parent = tempfile::tempdir().unwrap();
    let target = target_parent.path().join("target");
    fs::create_dir(&target).unwrap();
    init_adopted_with_commit(&target, "target.txt", "target commit");

    let cwd_parent = tempfile::tempdir().unwrap();
    let cwd_repo = cwd_parent.path().join("cwd-repo");
    fs::create_dir(&cwd_repo).unwrap();
    init_repo(&cwd_repo);
    fs::write(cwd_repo.join("cwd.txt"), b"cwd\n").unwrap();
    git(&cwd_repo, &["add", "cwd.txt"]);
    git(&cwd_repo, &["commit", "--quiet", "-m", "cwd commit"]);
    let cwd_head = rev_parse(&cwd_repo);

    let git_dir = target.join(".git");
    let output = git2_env(
        &cwd_repo,
        &["undo"],
        &[
            ("GIT_DIR", git_dir.to_str().unwrap()),
            ("GIT_WORK_TREE", target.to_str().unwrap()),
        ],
    );
    assert_success(&output, "environment-context undo");
    assert!(
        !git2(&target, &["log"]).status.success(),
        "undo must affect the environment-selected repository"
    );
    assert_eq!(
        rev_parse(&cwd_repo),
        cwd_head,
        "cwd repository must not move"
    );
}

#[test]
fn aliases_that_expand_to_global_options_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    git(
        directory.path(),
        &["config", "alias.global", "-c user.name=Alias log"],
    );

    let output = git2(directory.path(), &["global"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = stderr(&output);
    assert!(error.contains("alias 'global'"), "{error}");
    assert!(error.contains("starts with a global option"), "{error}");
}

#[test]
fn delegated_merge_sees_config_overrides() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("base.txt"), b"base\n").unwrap();
    git(directory.path(), &["add", "base.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    git(directory.path(), &["branch", "feature"]);
    fs::write(directory.path().join("main.txt"), b"main\n").unwrap();
    git(directory.path(), &["add", "main.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "main"]);
    git(directory.path(), &["checkout", "--quiet", "feature"]);
    fs::write(directory.path().join("feature.txt"), b"feature\n").unwrap();
    git(directory.path(), &["add", "feature.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "feature"]);
    git(directory.path(), &["checkout", "--quiet", "main"]);
    assert_success(&git2(directory.path(), &["adopt"]), "adopt");

    let merged = git2(
        directory.path(),
        &[
            "-c",
            "user.name=Delegated User",
            "-c",
            "user.email=delegated@example.invalid",
            "merge",
            "--no-ff",
            "-m",
            "merged feature",
            "feature",
        ],
    );
    assert_success(&merged, "delegated merge");
    let author = stdout(&git(directory.path(), &["log", "-1", "--format=%an <%ae>"]));
    assert_eq!(author.trim(), "Delegated User <delegated@example.invalid>");
}

#[test]
fn hooks_see_config_overrides() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("file.txt"), b"hook\n").unwrap();
    assert_success(&git2(directory.path(), &["adopt"]), "adopt");
    assert_success(
        &git2(directory.path(), &["add", "file.txt"]),
        "add file.txt",
    );

    let observed = directory.path().join("hook-name.txt");
    let hook = directory.path().join(".git/hooks/pre-commit");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\ngit config user.name > '{}'\n",
            observed.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let output = git2(
        directory.path(),
        &[
            "-c",
            "user.name=Hook Override",
            "-c",
            "user.email=hook@example.invalid",
            "commit",
            "--run-hooks",
            "-m",
            "hook config",
        ],
    );
    assert_success(&output, "commit with a hook and -c overrides");
    assert_eq!(fs::read_to_string(observed).unwrap(), "Hook Override\n");
}

#[test]
fn aliases_expand_with_arguments_recursion_and_quotes() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("file.txt"), b"alias\n").unwrap();
    assert_success(&git2(directory.path(), &["adopt"]), "adopt");
    assert_success(
        &git2(directory.path(), &["add", "file.txt"]),
        "add file.txt",
    );

    git(directory.path(), &["config", "alias.s", "status"]);
    git(directory.path(), &["config", "alias.a", "b"]);
    git(directory.path(), &["config", "alias.b", "s"]);
    git(
        directory.path(),
        &["config", "alias.ci", "commit -m \"quoted message\""],
    );

    let simple = git2(directory.path(), &["s", "-z"]);
    assert_success(&simple, "alias with forwarded arguments");
    assert!(simple.stdout.contains(&0));

    let recursive = git2(directory.path(), &["a"]);
    assert_success(&recursive, "recursive alias expansion");

    let committed = git2(directory.path(), &["ci"]);
    assert_success(&committed, "quoted alias value");
    let subject = stdout(&git(directory.path(), &["log", "-1", "--format=%s"]));
    assert_eq!(subject.trim(), "quoted message");
}

#[test]
fn builtin_commands_shadow_same_named_aliases() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("tracked.txt"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "tracked.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    git(directory.path(), &["config", "alias.status", "log"]);
    fs::write(directory.path().join("untracked.txt"), b"new\n").unwrap();

    let output = git2(directory.path(), &["status"]);
    assert_success(&output, "builtin status");
    let text = stdout(&output);
    assert!(text.contains("untracked.txt"));
    assert!(
        !text.contains("base"),
        "status must not run the alias: {text}"
    );
}

#[test]
fn alias_loops_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    git(directory.path(), &["config", "alias.loop", "loop"]);

    let output = git2(directory.path(), &["loop"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("alias loop detected"));
}

#[test]
fn shell_aliases_are_refused_without_running_them() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    git(
        directory.path(),
        &["config", "alias.shell", "!echo should-not-run"],
    );

    let output = git2(directory.path(), &["shell"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "shell alias must not execute");
    let error = stderr(&output);
    assert!(error.contains("shell alias"));
    assert!(error.contains("git shell"));
}

#[test]
fn unknown_commands_exit_one_with_git_style_message() {
    let directory = tempfile::tempdir().unwrap();
    let output = git2(directory.path(), &["definitely-not-a-command"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        stderr(&output),
        "git2: 'definitely-not-a-command' is not a git2 command. See 'git2 --help'.\n"
    );
}

#[test]
fn global_aliases_work_outside_a_repository() {
    let directory = tempfile::tempdir().unwrap();
    let global = directory.path().join("global.cfg");
    fs::write(&global, b"[alias]\nh = debug hash-object --stdin\n").unwrap();

    let output = git2_env(
        directory.path(),
        &["h"],
        &[("GIT_CONFIG_GLOBAL", global.to_str().unwrap())],
    );
    assert_success(&output, "global alias outside a repository");
    assert_eq!(
        stdout(&output).trim(),
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
    );
}

#[test]
fn alias_expanded_checkout_separator_is_honored() {
    let directory = tempfile::tempdir().unwrap();
    init_repo(directory.path());
    fs::write(directory.path().join("tracked.txt"), b"base\n").unwrap();
    git(directory.path(), &["add", "tracked.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    assert_success(&git2(directory.path(), &["adopt"]), "adopt");
    git(directory.path(), &["config", "alias.co", "checkout --"]);
    fs::write(directory.path().join("tracked.txt"), b"changed\n").unwrap();

    let output = git2(directory.path(), &["co", "tracked.txt"]);
    assert_success(&output, "alias expanding to `checkout --`");
    assert_eq!(
        fs::read(directory.path().join("tracked.txt")).unwrap(),
        b"base\n"
    );
}

#[test]
fn work_tree_pathspec_works_from_outside_the_cwd() {
    let root = tempfile::tempdir().unwrap();
    let repository = root.path().join("repo");
    fs::create_dir(&repository).unwrap();
    init_repo(&repository);
    fs::write(repository.join("a.txt"), b"base\n").unwrap();
    git(&repository, &["add", "a.txt"]);
    git(&repository, &["commit", "--quiet", "-m", "base"]);
    fs::write(repository.join("a.txt"), b"changed\n").unwrap();
    assert_success(&git2(&repository, &["adopt"]), "adopt");

    let elsewhere = root.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    let git_dir = format!("--git-dir={}", repository.join(".git").display());
    let work_tree = format!("--work-tree={}", repository.display());
    let arguments = [
        git_dir.as_str(),
        work_tree.as_str(),
        "status",
        "-z",
        "--",
        ".",
    ];

    let expected = git(&elsewhere, &arguments);
    let actual = git2(&elsewhere, &arguments);
    assert_success(&actual, "git2 status --work-tree from outside");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn version_and_help_still_work() {
    let directory = tempfile::tempdir().unwrap();

    let version = git2(directory.path(), &["--version"]);
    assert_success(&version, "git2 --version");
    assert!(stdout(&version).starts_with("git2 "));

    let help = git2(directory.path(), &["--help"]);
    assert_success(&help, "git2 --help");
    let text = stdout(&help);
    assert!(text.contains("--no-pager"));
    assert!(text.contains("--git-dir"));
}
