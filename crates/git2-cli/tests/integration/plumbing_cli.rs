use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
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

    // Native plumbing commands emit their own exit-129 usage with zero `git` dependency.
    for help_args in [&["archive", "-h"][..], &["config", "-h"][..]] {
        let out = run(
            env!("CARGO_BIN_EXE_git2"),
            &work,
            &help_args.iter().map(OsString::from).collect::<Vec<_>>(),
            &[("PATH", "")],
        );
        assert_eq!(out.status.code(), Some(129), "{help_args:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("usage:"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn native_readonly_plumbing_runs_with_empty_path() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let tar_out = root.path().join("offline.tar");
    let no_path = [("PATH", "")];

    for arguments in [
        &["config", "--get", "user.name"][..],
        &["config", "--list"],
        &["rev-parse", "HEAD"],
        &["reflog", "show", "HEAD"],
        &["grep", "-n", "needle"],
        &["blame", "tracked.txt"],
        &["describe", "--tags", "HEAD"],
        &["check-ignore", "-v", "ignored.txt"],
        &["merge-base", "HEAD", "HEAD~1"],
        &["ls-files", "-z"],
        &["shortlog", "-s", "-n", "HEAD"],
        &["fsck", "--full", "--strict"],
        &["archive", "-o", tar_out.to_str().unwrap(), "HEAD"],
    ] {
        let out = run(
            env!("CARGO_BIN_EXE_git2"),
            &work,
            &arguments.iter().map(OsString::from).collect::<Vec<_>>(),
            &no_path,
        );
        assert!(
            out.status.success(),
            "native {arguments:?} failed under PATH=\"\": {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(!work.join(".git/git2").exists());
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

    // Native `config -h` returns exit 129 with usage without needing git on PATH.
    let help = [OsString::from("config"), OsString::from("-h")];
    let actual = run(
        env!("CARGO_BIN_EXE_git2"),
        dir.path(),
        &help,
        &[
            ("PATH", ""),
            ("GIT_CONFIG_GLOBAL", global.to_str().unwrap()),
        ],
    );
    assert_eq!(actual.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&actual.stderr).contains("usage:"));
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

    let write = run(
        env!("CARGO_BIN_EXE_git2"),
        &work,
        &[
            OsString::from("config"),
            OsString::from("--local"),
            OsString::from("plumbing.t16"),
            OsString::from("written"),
        ],
        &[("PATH", "")],
    );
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
        &[("PATH", ""), ("GIT_EDITOR", "true")],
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

fn review_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn abbreviated_upload_pack_is_refused_before_the_helper_runs() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let remote = root.path().join("remote.git");
    git(
        root.path(),
        &["init", "--quiet", "--bare", remote.to_str().unwrap()],
    );
    let marker = root.path().join("pwned.txt");
    let helper = root.path().join("helper.sh");
    review_script(
        &helper,
        &format!("#!/bin/sh\necho pwned > '{}'\nexit 0\n", marker.display()),
    );
    let url = format!("file://{}", remote.display());
    let helper_flag = format!("--upload-pack={}", helper.display());
    let exact = run(
        env!("CARGO_BIN_EXE_git2"),
        root.path(),
        &[
            OsString::from("ls-remote"),
            OsString::from(&helper_flag),
            OsString::from(&url),
        ],
        &[],
    );
    assert_eq!(exact.status.code(), Some(2));
    assert!(!marker.exists(), "exact --upload-pack ran the helper");

    let abbreviated_flag = format!("--upl={}", helper.display());
    let abbreviated = run(
        env!("CARGO_BIN_EXE_git2"),
        root.path(),
        &[
            OsString::from("ls-remote"),
            OsString::from(&abbreviated_flag),
            OsString::from(&url),
        ],
        &[],
    );
    assert_eq!(
        abbreviated.status.code(),
        Some(2),
        "abbreviated --upl was not refused before git ran"
    );
    assert!(!marker.exists(), "abbreviated --upl ran the helper");
    let _ = work;
}

#[test]
fn abbreviated_lost_found_and_remote_archive_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let blob = root.path().join("dangling.txt");
    fs::write(&blob, b"dangling blob\n").unwrap();
    git(&work, &["hash-object", "-w", blob.to_str().unwrap()]);

    let exact = git2(&work, &["fsck", "--lost-found"]);
    assert_eq!(exact.status.code(), Some(2));
    assert!(!work.join(".git/lost-found").exists());
    let abbreviated = git2(&work, &["fsck", "--lost"]);
    assert_eq!(
        abbreviated.status.code(),
        Some(2),
        "abbreviated --lost was not refused"
    );
    assert!(!work.join(".git/lost-found").exists());

    let exact = git2(&work, &["archive", "--remote=.", "HEAD"]);
    assert_eq!(exact.status.code(), Some(2));
    let abbreviated = git2(&work, &["archive", "--rem=.", "HEAD"]);
    assert_eq!(
        abbreviated.status.code(),
        Some(2),
        "abbreviated --rem was not refused"
    );
}

#[test]
fn reflog_write_is_refused_as_mutating() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path());
    let old = String::from_utf8(git(&work, &["rev-parse", "HEAD~1"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    let new = String::from_utf8(git(&work, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    let before = fs::read(work.join(".git/logs/HEAD")).unwrap();
    let output = git2(
        &work,
        &["reflog", "write", "HEAD", &old, &new, "forged entry"],
    );
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(
        fs::read(work.join(".git/logs/HEAD")).unwrap(),
        before,
        "reflog write mutated .git/logs/HEAD"
    );
}
