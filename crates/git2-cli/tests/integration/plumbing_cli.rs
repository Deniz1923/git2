use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn pinned(command: &mut Command) -> &mut Command {
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Plumbing User")
        .env("GIT_AUTHOR_EMAIL", "plumbing@example.invalid")
        .env("GIT_COMMITTER_NAME", "Plumbing User")
        .env("GIT_COMMITTER_EMAIL", "plumbing@example.invalid")
}

fn run(
    program: &str,
    directory: &Path,
    arguments: &[OsString],
    extra_env: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(program);
    command.args(arguments).current_dir(directory);
    pinned(&mut command);
    for &(key, value) in extra_env {
        command.env(key, value);
    }
    command
        .output()
        .unwrap_or_else(|error| panic!("could not run {program}: {error}"))
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    run("git", directory, &arguments, &[])
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    run(env!("CARGO_BIN_EXE_git2"), directory, &arguments, &[])
}

fn git_os(directory: &Path, arguments: &[OsString]) -> Output {
    run("git", directory, arguments, &[])
}

fn git2_os(directory: &Path, arguments: &[OsString]) -> Output {
    run(env!("CARGO_BIN_EXE_git2"), directory, arguments, &[])
}

fn assert_same(expected: &Output, actual: &Output, arguments: &[OsString]) {
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "exit code differs for git {:?}\ngit2 stderr: {}\ngit stderr: {}",
        arguments,
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "stdout differs for git {:?}\ngit2: {:?}\ngit: {:?}",
        arguments,
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
    assert_eq!(
        actual.stderr,
        expected.stderr,
        "stderr differs for git {:?}\ngit2: {}\ngit: {}",
        arguments,
        String::from_utf8_lossy(&actual.stderr),
        String::from_utf8_lossy(&expected.stderr)
    );
}

fn assert_matches_git(directory: &Path, arguments: &[&str]) {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    let expected = git_os(directory, &arguments);
    let actual = git2_os(directory, &arguments);
    assert_same(&expected, &actual, &arguments);
}

fn assert_os_matches_git(directory: &Path, arguments: &[OsString]) {
    let expected = git_os(directory, arguments);
    let actual = git2_os(directory, arguments);
    assert_same(&expected, &actual, arguments);
}

/// Repository with commits, a tag, an ignored file, byte-unsafe tracked paths, and a local bare
/// remote for `ls-remote`.
fn setup(root: &Path) -> PathBuf {
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Plumbing User"]);
    git(&work, &["config", "user.email", "plumbing@example.invalid"]);

    fs::write(work.join(".gitignore"), b"ignored.txt\n").unwrap();
    fs::write(work.join("tracked.txt"), b"alpha\nneedle one\nbeta\n").unwrap();
    fs::write(work.join("second.txt"), b"needle two\n").unwrap();
    fs::write(work.join("-dash.txt"), b"needle dash\n").unwrap();
    fs::write(work.join("ignored.txt"), b"needle ignored\n").unwrap();
    let odd = OsStr::from_bytes(b"odd \xff\tname.txt");
    fs::write(work.join(odd), b"needle in odd path\n").unwrap();

    git_os(
        &work,
        &[
            OsString::from("add"),
            OsString::from("--"),
            OsString::from(".gitignore"),
            OsString::from("tracked.txt"),
            OsString::from("second.txt"),
            OsString::from("-dash.txt"),
            odd.to_os_string(),
        ],
    );
    git(&work, &["commit", "--quiet", "-m", "base subject"]);

    fs::write(
        work.join("tracked.txt"),
        b"alpha\nneedle one\nbeta\nsecond line\n",
    )
    .unwrap();
    git(&work, &["commit", "--quiet", "-am", "second subject"]);
    git(&work, &["tag", "v1.0"]);

    let bare = root.join("remote.git");
    git(
        root,
        &[
            "init",
            "--quiet",
            "--bare",
            "-b",
            "main",
            bare.to_str().unwrap(),
        ],
    );
    git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&work, &["push", "--quiet", "origin", "main", "v1.0"]);
    work
}

#[test]
fn read_only_plumbing_matches_git_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());

    for arguments in [
        &["config", "--get", "user.name"][..],
        &["config", "--list"],
        &["rev-parse", "HEAD"],
        &["reflog", "show", "HEAD"],
        &["grep", "-n", "needle"],
        &["blame", "tracked.txt"],
        &["describe", "--tags", "HEAD"],
        &["check-ignore", "-v", "ignored.txt"],
        &["check-ignore", "tracked.txt"],
        &["merge-base", "HEAD", "HEAD~1"],
        &["ls-files", "-z"],
        &["ls-remote", "origin"],
        &["shortlog", "-s", "-n", "HEAD"],
        &["fsck", "--full", "--strict"],
    ] {
        assert_matches_git(&work, arguments);
    }

    // Help flags belong to the delegated command, not to git2's subcommand parser.
    assert_matches_git(&work, &["archive", "-h"]);
    assert_matches_git(&work, &["config", "-h"]);
}

#[test]
fn byte_unsafe_paths_round_trip_through_ls_files_and_grep() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let odd = OsString::from_vec(b"odd \xff\tname.txt".to_vec());

    assert_os_matches_git(
        &work,
        &[
            OsString::from("ls-files"),
            OsString::from("-z"),
            OsString::from("--"),
            odd.clone(),
        ],
    );
    assert_os_matches_git(
        &work,
        &[
            OsString::from("grep"),
            OsString::from("-n"),
            OsString::from("needle"),
            OsString::from("--"),
            odd,
        ],
    );
    assert_os_matches_git(
        &work,
        &[
            OsString::from("grep"),
            OsString::from("needle"),
            OsString::from("--"),
            OsString::from("-dash.txt"),
        ],
    );
}

#[test]
fn archive_output_file_matches_git() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let oracle = root.path().join("oracle.tar");
    let actual = root.path().join("actual.tar");

    let expected = git(&work, &["archive", "-o", oracle.to_str().unwrap(), "HEAD"]);
    let received = git2(&work, &["archive", "-o", actual.to_str().unwrap(), "HEAD"]);
    assert_eq!(received.status.code(), expected.status.code());
    assert_eq!(received.stdout, expected.stdout);
    assert_eq!(received.stderr, expected.stderr);
    assert_eq!(
        fs::read(&actual).unwrap(),
        fs::read(&oracle).unwrap(),
        "git2 archive bytes must match git"
    );
}

#[test]
fn global_chdir_and_config_overrides_are_forwarded() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let root_str = root.path().to_str().unwrap();
    let work_str = work.to_str().unwrap();

    assert_matches_git(root.path(), &["-C", work_str, "rev-parse", "HEAD"]);
    assert_matches_git(
        root.path(),
        &["-C", root_str, "-C", "work", "rev-parse", "HEAD"],
    );
    assert_matches_git(
        &work,
        &["-c", "core.abbrev=12", "rev-parse", "--short", "HEAD"],
    );
    assert_matches_git(
        &work,
        &[
            "-c",
            "plumbing.forwarded=yes",
            "config",
            "--get",
            "plumbing.forwarded",
        ],
    );

    let git_dir = work.join(".git");
    assert_matches_git(
        root.path(),
        &[
            "--git-dir",
            git_dir.to_str().unwrap(),
            "--work-tree",
            work_str,
            "rev-parse",
            "--show-toplevel",
        ],
    );

    // `ls-remote` needs no repository of its own.
    let bare = root.path().join("remote.git");
    assert_matches_git(root.path(), &["ls-remote", bare.to_str().unwrap()]);
}

#[test]
fn global_config_works_outside_a_repository() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.gitconfig");
    fs::write(&global, b"[user]\n\tname = Outside User\n").unwrap();
    let env = [("GIT_CONFIG_GLOBAL", global.to_str().unwrap())];

    for key in ["user.name", "user.email"] {
        let arguments = [
            OsString::from("config"),
            OsString::from("--global"),
            OsString::from("--get"),
            OsString::from(key),
        ];
        let expected = run("git", dir.path(), &arguments, &env);
        let actual = run(env!("CARGO_BIN_EXE_git2"), dir.path(), &arguments, &env);
        assert_same(&expected, &actual, &arguments);
    }

    let name = run(
        env!("CARGO_BIN_EXE_git2"),
        dir.path(),
        &[
            OsString::from("config"),
            OsString::from("--global"),
            OsString::from("--get"),
            OsString::from("user.name"),
        ],
        &env,
    );
    assert_eq!(name.stdout, b"Outside User\n");

    // Outside a repository the delegated command still owns its help flag.
    let help = [OsString::from("config"), OsString::from("-h")];
    let expected = run("git", dir.path(), &help, &env);
    let actual = run(env!("CARGO_BIN_EXE_git2"), dir.path(), &help, &env);
    assert_same(&expected, &actual, &help);
}

#[test]
fn destructive_forms_are_refused_with_exit_two_before_git_runs() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let reflog = fs::read(work.join(".git/logs/HEAD")).unwrap();

    // An empty PATH proves the guard fired before any `git` child could be spawned: if a child
    // were attempted, the command would fail with the spawn error and exit 1 instead of 2.
    let cases: &[(&[&str], bool)] = &[
        (&["reflog", "expire", "--all"], true),
        (&["reflog", "delete", "HEAD"], true),
        (&["reflog", "drop"], true),
        (&["ls-remote", "--upload-pack", "evil", "origin"], true),
        (&["ls-remote", "-u", "evil", "origin"], true),
        (&["ls-remote", "--upload-pack=evil", "origin"], true),
        (&["ls-remote", "ext::sh -c whoami"], false),
        (&["archive", "--remote=evil", "HEAD"], true),
        (&["archive", "--exec", "evil", "HEAD"], true),
        (&["fsck", "--lost-found"], true),
    ];

    for (arguments, mentions_git_directly) in cases {
        let output = run(
            env!("CARGO_BIN_EXE_git2"),
            &work,
            &arguments
                .iter()
                .map(|arg| OsString::from(*arg))
                .collect::<Vec<_>>(),
            &[("PATH", "")],
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "git {:?} must be refused with exit 2: {}",
            arguments,
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.is_empty(),
            "refusal for {arguments:?} needs a message"
        );
        if *mentions_git_directly {
            assert!(
                stderr.contains("use git directly"),
                "refusal for {arguments:?} must say `use git directly`: {stderr}"
            );
        }
    }

    assert_eq!(
        fs::read(work.join(".git/logs/HEAD")).unwrap(),
        reflog,
        "refused reflog mutations must not touch the reflog"
    );
    assert!(
        !work.join(".git/lost-found").exists(),
        "refused fsck --lost-found must not create .git/lost-found"
    );
}

#[test]
fn config_writes_and_editor_plus_grep_pager_are_allowed() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());

    let write = git2(&work, &["config", "--local", "plumbing.t16", "written"]);
    assert!(
        write.status.success(),
        "config write: {}",
        String::from_utf8_lossy(&write.stderr)
    );
    assert_eq!(
        git(&work, &["config", "--get", "plumbing.t16"]).stdout,
        b"written\n"
    );
    assert!(!work.join(".git/git2").exists());

    let editor = run(
        env!("CARGO_BIN_EXE_git2"),
        &work,
        &[OsString::from("config"), OsString::from("-e")],
        &[("GIT_EDITOR", "true")],
    );
    assert!(
        editor.status.success(),
        "config -e must be allowed: {}",
        String::from_utf8_lossy(&editor.stderr)
    );

    let pager = run(
        env!("CARGO_BIN_EXE_git2"),
        &work,
        &[
            OsString::from("grep"),
            OsString::from("--open-files-in-pager=cat"),
            OsString::from("needle"),
            OsString::from("--"),
            OsString::from("tracked.txt"),
        ],
        &[],
    );
    assert!(
        pager.status.success(),
        "grep --open-files-in-pager must be allowed: {}",
        String::from_utf8_lossy(&pager.stderr)
    );
}
