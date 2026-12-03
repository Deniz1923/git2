use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use git2_core::amend::{self, AmendMessage};
use git2_core::commit::{self, CleanupMode, CommitOptions};
use git2_core::editor::{self, EditorEnv};
use git2_core::hooks::HookOptions;
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::signing::SignRequest;
use git2_core::stage;
use git2_core::tag;
use git2_core::transaction::{Failpoint, RecoveryOutcome, RecoveryRepository, recover};
use git2_core::undo;

const AUTHOR_DATE: &str = "1700000000 +0000";
const COMMITTER_DATE: &str = "1800000000 +0000";

fn run_git(
    directory: &Path,
    arguments: &[&str],
    extra_env: &[(&str, &str)],
    input: Option<&[u8]>,
) -> Output {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@e.invalid")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@e.invalid")
        .env("GIT_AUTHOR_DATE", AUTHOR_DATE)
        .env("GIT_COMMITTER_DATE", COMMITTER_DATE);
    for &(name, value) in extra_env {
        command.env(name, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().expect("git must be installed for tests");
    if let Some(bytes) = input {
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(bytes)
            .expect("write git stdin");
    }
    let output = child.wait_with_output().expect("wait for git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    run_git(directory, arguments, &[], None)
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Cfg"]);
    git(dir.path(), &["config", "user.email", "cfg@example.invalid"]);
    LocalRepository::discover(dir.path())
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
    dir
}

fn init_git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Cfg"]);
    git(dir.path(), &["config", "user.email", "cfg@example.invalid"]);
    dir
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn options() -> CommitOptions<'static> {
    CommitOptions {
        sign: SignRequest::Configured,
        hooks: HookOptions::default(),
    }
}

fn stage_all(dir: &Path) {
    stage::apply(&repo(dir), dir, true, &[]).unwrap();
}

fn commit_bytes(dir: &Path, revision: &str) -> Vec<u8> {
    git(dir, &["cat-file", "commit", revision]).stdout
}

fn tag_bytes(dir: &Path, name: &str) -> Vec<u8> {
    git(dir, &["cat-file", "tag", name]).stdout
}

fn rev_parse(dir: &Path, revision: &str) -> String {
    String::from_utf8(git(dir, &["rev-parse", revision]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn index_entries(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"]).stdout
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body.as_bytes()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn editor_env(editor: &OsStr) -> EditorEnv {
    EditorEnv {
        git_editor: Some(editor.to_os_string()),
        visual: None,
        editor: None,
        term: Some(OsString::from("xterm")),
    }
}

fn env_without_editor(term: Option<&str>) -> EditorEnv {
    EditorEnv {
        git_editor: None,
        visual: None,
        editor: None,
        term: term.map(OsString::from),
    }
}

#[test]
fn editor_resolution_follows_git_order_and_refuses_dumb_terminals() {
    let dir = init_repo();
    git(dir.path(), &["config", "core.editor", "config-editor"]);
    let repository = repo(dir.path());

    let env = EditorEnv {
        git_editor: Some(OsString::from("git-editor")),
        visual: Some(OsString::from("visual-editor")),
        editor: Some(OsString::from("editor-env")),
        term: Some(OsString::from("xterm")),
    };
    assert_eq!(
        editor::resolve_editor(&repository, &env).unwrap(),
        "git-editor"
    );

    let env = EditorEnv {
        git_editor: None,
        ..env
    };
    assert_eq!(
        editor::resolve_editor(&repository, &env).unwrap(),
        "config-editor"
    );

    // Fallback order is tested without repository config so a developer's global core.editor
    // cannot leak into the assertion.
    assert_eq!(
        editor::resolve_editor_with_config(None, &env).unwrap(),
        "visual-editor"
    );

    let dumb = EditorEnv {
        term: Some(OsString::from("dumb")),
        ..env
    };
    assert_eq!(
        editor::resolve_editor_with_config(None, &dumb).unwrap(),
        "editor-env"
    );

    let no_editor = env_without_editor(Some("dumb"));
    let error = editor::resolve_editor_with_config(None, &no_editor).unwrap_err();
    assert!(error.to_string().contains("Terminal is dumb"), "{error}");

    let unset_term = env_without_editor(None);
    let error = editor::resolve_editor_with_config(None, &unset_term).unwrap_err();
    assert!(error.to_string().contains("Terminal is dumb"), "{error}");

    let vi = env_without_editor(Some("xterm"));
    assert_eq!(editor::resolve_editor_with_config(None, &vi).unwrap(), "vi");
}

#[test]
fn editor_launch_handles_direct_shell_noop_and_failure_forms() {
    let dir = init_repo();
    let repository = repo(dir.path());
    let message = dir.path().join("MSG");
    fs::write(&message, b"template\n").unwrap();

    let direct = script(
        dir.path(),
        "direct.sh",
        "#!/bin/sh\nprintf 'direct\\n' > \"$1\"\n",
    );
    editor::edit_file_with_env(&repository, &message, &editor_env(direct.as_os_str())).unwrap();
    assert_eq!(fs::read(&message).unwrap(), b"direct\n");

    fs::write(&message, b"template\n").unwrap();
    let spaced_dir = dir.path().join("with space");
    fs::create_dir(&spaced_dir).unwrap();
    let shell = script(
        &spaced_dir,
        "shell.sh",
        "#!/bin/sh\nprintf 'shell:%s\\n' \"$1\" > \"$2\"\n",
    );
    let editor_value = format!("'{}' --marker", shell.display());
    editor::edit_file_with_env(
        &repository,
        &message,
        &editor_env(OsStr::new(&editor_value)),
    )
    .unwrap();
    assert_eq!(fs::read(&message).unwrap(), b"shell:--marker\n");

    fs::write(&message, b"template\n").unwrap();
    editor::edit_file_with_env(&repository, &message, &editor_env(OsStr::new(":"))).unwrap();
    assert_eq!(fs::read(&message).unwrap(), b"template\n");
    editor::edit_file_with_env(&repository, &message, &editor_env(OsStr::new("true"))).unwrap();
    assert_eq!(fs::read(&message).unwrap(), b"template\n");

    let failing = script(dir.path(), "fail.sh", "#!/bin/sh\nexit 3\n");
    let error = editor::edit_file_with_env(&repository, &message, &editor_env(failing.as_os_str()))
        .unwrap_err();
    assert!(
        error.to_string().contains("problem with the editor"),
        "{error}"
    );
    assert_eq!(fs::read(&message).unwrap(), b"template\n");

    let error = editor::edit_file_with_env(
        &repository,
        &message,
        &editor_env(OsStr::new("/nonexistent/editor")),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("unable to start editor"),
        "{error}"
    );
}

fn parse_signature_line<'a>(signature: &'a [u8], role: &'a [u8]) -> (&'a [u8], &'a [u8], &'a [u8]) {
    let line = signature
        .split(|byte| *byte == b'\n')
        .find(|line| line.starts_with(role))
        .expect("signature line exists");
    let value = &line[role.len() + 1..];
    let email_end = value.iter().rposition(|byte| *byte == b'>').unwrap();
    let email_start = value[..email_end]
        .iter()
        .rposition(|byte| *byte == b'<')
        .unwrap();
    let name = &value[..email_start];
    let email = &value[email_start + 1..email_end];
    let when = &value[email_end + 1..];
    (name, email, when)
}

fn pinned_env<'a>(
    signature: &'a [u8],
    role: &'a [u8],
    name_var: &'a str,
    email_var: &'a str,
    date_var: &'a str,
) -> Vec<(&'a str, &'a str)> {
    let (name, email, when) = parse_signature_line(signature, role);
    let name = std::str::from_utf8(name).unwrap().trim();
    let email = std::str::from_utf8(email).unwrap();
    let when = std::str::from_utf8(when).unwrap().trim();
    vec![(name_var, name), (email_var, email), (date_var, when)]
}

#[test]
#[allow(clippy::too_many_lines)]
fn editor_cleanup_modes_match_git_commit_bytes() {
    let cases: [(&str, Option<CleanupMode>, &[u8]); 6] = [
        (
            "default",
            None,
            b"  subject  \n\n\nbody   \n# comment\nsecond\n\n\n",
        ),
        (
            "strip",
            Some(CleanupMode::Strip),
            b"# only comment\n\n subject \t\n\n\nbody\n",
        ),
        (
            "whitespace",
            Some(CleanupMode::Whitespace),
            b"# keep me\ntrailing   \n\n\nbody\n",
        ),
        (
            "verbatim",
            Some(CleanupMode::Verbatim),
            b"raw  \n\n\n# keep\ntext",
        ),
        (
            "scissors",
            Some(CleanupMode::Scissors),
            b"subject\n\n# ------------------------ >8 ------------------------\nignored\n",
        ),
        (
            "verbatim-no-newline",
            Some(CleanupMode::Verbatim),
            b"no newline",
        ),
    ];
    for (label, mode, input) in cases {
        let oracle = init_git_repo();
        let subject = init_repo();
        for dir in [oracle.path(), subject.path()] {
            fs::write(dir.join("f.txt"), b"one\n").unwrap();
        }
        git(oracle.path(), &["add", "f.txt"]);
        stage_all(subject.path());

        let oracle_input = oracle.path().join("input");
        fs::write(&oracle_input, input).unwrap();
        let subject_input = subject.path().join("input");
        fs::write(&subject_input, input).unwrap();
        let oracle_editor = script(
            oracle.path(),
            "ed.sh",
            &format!(
                "#!/bin/sh\ncp '{}' \"$1\"\n",
                oracle_input.to_str().unwrap()
            ),
        );
        let subject_editor = script(
            subject.path(),
            "ed.sh",
            &format!(
                "#!/bin/sh\ncp '{}' \"$1\"\n",
                subject_input.to_str().unwrap()
            ),
        );

        let message = commit::prepare_commit_message_with_env(
            &repo(subject.path()),
            b"",
            false,
            true,
            mode,
            &editor_env(subject_editor.as_os_str()),
        )
        .unwrap();
        commit::apply_bytes_with_options(&repo(subject.path()), &message, options()).unwrap();

        let subject_commit = commit_bytes(subject.path(), "HEAD");
        let mut env = pinned_env(
            &subject_commit,
            b"author",
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_AUTHOR_DATE",
        );
        env.extend(pinned_env(
            &subject_commit,
            b"committer",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "GIT_COMMITTER_DATE",
        ));
        env.push(("GIT_EDITOR", oracle_editor.to_str().unwrap()));
        let mut args = vec!["commit", "--quiet"];
        let cleanup_arg;
        if let Some(mode) = mode {
            cleanup_arg = format!(
                "--cleanup={}",
                match mode {
                    CleanupMode::Strip => "strip",
                    CleanupMode::Whitespace => "whitespace",
                    CleanupMode::Verbatim => "verbatim",
                    CleanupMode::Scissors => "scissors",
                }
            );
            args.push(&cleanup_arg);
        }
        run_git(oracle.path(), &args, &env, None);
        assert_eq!(
            subject_commit,
            commit_bytes(oracle.path(), "HEAD"),
            "cleanup case {label} differs from git"
        );
        git(subject.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn commit_and_tag_templates_match_git() {
    let oracle = init_git_repo();
    let subject = init_repo();
    let tools = tempfile::tempdir().unwrap();
    for dir in [oracle.path(), subject.path()] {
        fs::write(dir.join("f.txt"), b"one\n").unwrap();
    }
    git(oracle.path(), &["add", "f.txt"]);
    stage_all(subject.path());

    let oracle_capture = tools.path().join("capture");
    let subject_capture = tools.path().join("capture");
    let oracle_editor = script(
        tools.path(),
        "oracle-commit.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'message\\n' > \"$1\"\n",
            oracle_capture.to_str().unwrap()
        ),
    );
    let subject_editor = script(
        tools.path(),
        "subject-commit.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'message\\n' > \"$1\"\n",
            subject_capture.to_str().unwrap()
        ),
    );
    let message = commit::prepare_commit_message_with_env(
        &repo(subject.path()),
        b"",
        false,
        true,
        None,
        &editor_env(subject_editor.as_os_str()),
    )
    .unwrap();
    commit::apply_bytes_with_options(&repo(subject.path()), &message, options()).unwrap();
    let subject_commit = commit_bytes(subject.path(), "HEAD");
    let mut env = pinned_env(
        &subject_commit,
        b"author",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_AUTHOR_DATE",
    );
    env.extend(pinned_env(
        &subject_commit,
        b"committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    ));
    env.push(("GIT_EDITOR", oracle_editor.to_str().unwrap()));
    run_git(oracle.path(), &["commit", "--quiet"], &env, None);
    assert_eq!(
        fs::read(&subject_capture).unwrap(),
        fs::read(&oracle_capture).unwrap(),
        "initial commit template differs"
    );

    // Amend template: our status block is computed against the first parent like Git.
    for dir in [oracle.path(), subject.path()] {
        fs::write(dir.join("g.txt"), b"two\n").unwrap();
    }
    git(oracle.path(), &["add", "g.txt"]);
    stage_all(subject.path());
    let amend_capture = tools.path().join("amend-capture");
    let oracle_amend_capture = tools.path().join("amend-capture");
    let subject_amend_editor = script(
        tools.path(),
        "subject-amend.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'amended\\n' > \"$1\"\n",
            amend_capture.to_str().unwrap()
        ),
    );
    let oracle_amend_editor = script(
        tools.path(),
        "oracle-amend.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'amended\\n' > \"$1\"\n",
            oracle_amend_capture.to_str().unwrap()
        ),
    );
    let initial = amend::head_message(&repo(subject.path())).unwrap();
    let amended = commit::prepare_commit_message_with_env(
        &repo(subject.path()),
        initial.as_slice(),
        true,
        true,
        None,
        &editor_env(subject_amend_editor.as_os_str()),
    )
    .unwrap();
    amend::apply_with_options(
        &repo(subject.path()),
        AmendMessage::Bytes(amended.as_slice()),
        options(),
    )
    .unwrap();
    let amended_commit = commit_bytes(subject.path(), "HEAD");
    let mut env = pinned_env(
        &amended_commit,
        b"committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    );
    env.push(("GIT_EDITOR", oracle_amend_editor.to_str().unwrap()));
    run_git(oracle.path(), &["commit", "--quiet", "--amend"], &env, None);
    assert_eq!(
        fs::read(&amend_capture).unwrap(),
        fs::read(&oracle_amend_capture).unwrap(),
        "amend template differs"
    );

    // Tag templates use TAG_EDITMSG.
    let tag_capture = tools.path().join("tag-capture");
    let oracle_tag_capture = tools.path().join("tag-capture");
    let subject_tag_editor = script(
        tools.path(),
        "subject-tag.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'release\\n' > \"$1\"\n",
            tag_capture.to_str().unwrap()
        ),
    );
    let oracle_tag_editor = script(
        tools.path(),
        "oracle-tag.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'release\\n' > \"$1\"\n",
            oracle_tag_capture.to_str().unwrap()
        ),
    );
    let tag_message = tag::prepare_annotated_message_with_env(
        &repo(subject.path()),
        "v1",
        None,
        true,
        None,
        &editor_env(subject_tag_editor.as_os_str()),
    )
    .unwrap();
    tag::create_annotated_bytes_with_sign(
        &repo(subject.path()),
        "v1",
        tag_message.as_slice(),
        None,
        SignRequest::NoSign,
    )
    .unwrap();
    let subject_tag = tag_bytes(subject.path(), "v1");
    let env = pinned_env(
        &subject_tag,
        b"tagger",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    );
    let mut env = env;
    env.push(("GIT_EDITOR", oracle_tag_editor.to_str().unwrap()));
    run_git(oracle.path(), &["tag", "-a", "v1"], &env, None);
    assert_eq!(
        fs::read(&tag_capture).unwrap(),
        fs::read(&oracle_tag_capture).unwrap(),
        "tag template differs"
    );
    assert_eq!(subject_tag, tag_bytes(oracle.path(), "v1"));
}

#[test]
fn amend_with_true_editor_keeps_old_message_and_matches_git() {
    let oracle = init_git_repo();
    let subject = init_repo();
    for dir in [oracle.path(), subject.path()] {
        fs::write(dir.join("f.txt"), b"one\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "--quiet", "-m", "base"]);
        fs::write(dir.join("g.txt"), b"two\n").unwrap();
        git(dir, &["add", "g.txt"]);
        git(dir, &["commit", "--quiet", "-m", "second"]);
        fs::write(dir.join("h.txt"), b"three\n").unwrap();
    }
    git(oracle.path(), &["add", "h.txt"]);
    stage_all(subject.path());

    let initial = amend::head_message(&repo(subject.path())).unwrap();
    let message = commit::prepare_commit_message_with_env(
        &repo(subject.path()),
        initial.as_slice(),
        true,
        true,
        None,
        &editor_env(OsStr::new("true")),
    )
    .unwrap();
    assert_eq!(message.as_slice(), b"second\n");
    amend::apply_with_options(
        &repo(subject.path()),
        AmendMessage::Bytes(message.as_slice()),
        options(),
    )
    .unwrap();
    let amended = commit_bytes(subject.path(), "HEAD");
    assert!(amended.ends_with(b"\n\nsecond\n"));
    let mut env = pinned_env(
        &amended,
        b"committer",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "GIT_COMMITTER_DATE",
    );
    env.push(("GIT_EDITOR", "true"));
    run_git(oracle.path(), &["commit", "--quiet", "--amend"], &env, None);
    assert_eq!(amended, commit_bytes(oracle.path(), "HEAD"));
}

#[test]
fn editor_aborts_before_mutation_and_keeps_byte_paths_in_the_template() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    stage_all(dir.path());
    let before_index = index_entries(dir.path());
    let before_store = RecoveryStore::open(repo(dir.path()).git_dir()).unwrap();
    let before_head = before_store.head().unwrap().to_hex();

    let empty = script(dir.path(), "empty.sh", "#!/bin/sh\n: > \"$1\"\n");
    let error = commit::prepare_commit_message_with_env(
        &repo(dir.path()),
        b"",
        false,
        true,
        None,
        &editor_env(empty.as_os_str()),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Aborting commit due to empty commit message."),
        "{error}"
    );

    let failing = script(dir.path(), "fail.sh", "#!/bin/sh\nexit 1\n");
    let error = commit::prepare_commit_message_with_env(
        &repo(dir.path()),
        b"",
        false,
        true,
        None,
        &editor_env(failing.as_os_str()),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("problem with the editor"),
        "{error}"
    );

    assert_eq!(index_entries(dir.path()), before_index);
    let after_store = RecoveryStore::open(repo(dir.path()).git_dir()).unwrap();
    assert_eq!(after_store.head().unwrap().to_hex(), before_head);
    assert!(!dir.path().join(".git/refs/heads/main").exists());

    // Status templates keep raw path bytes for byte-unsafe names.
    let odd = OsString::from_vec(vec![b'w', b'e', b'i', b'r', b'd', 0xff]);
    fs::write(dir.path().join(&odd), b"bytes\n").unwrap();
    fs::write(dir.path().join("space tab\nnewline"), b"odd\n").unwrap();
    stage_all(dir.path());
    let error = commit::prepare_commit_message_with_env(
        &repo(dir.path()),
        b"",
        false,
        true,
        None,
        &editor_env(OsStr::new("true")),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("empty commit message"),
        "{error}"
    );
    let template = fs::read(dir.path().join(".git/COMMIT_EDITMSG")).unwrap();
    let quoted_odd = b"\"weird\\377\"";
    assert!(
        template
            .windows(quoted_odd.len())
            .any(|window| window == quoted_odd.as_slice()),
        "{:?}",
        String::from_utf8_lossy(&template)
    );
    let quoted_newline = b"\"space tab\\nnewline\"";
    assert!(
        template
            .windows(quoted_newline.len())
            .any(|window| window == quoted_newline.as_slice())
    );
}

#[test]
fn editor_commit_undoes_and_recovers_from_a_failpoint() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    stage_all(dir.path());
    let script_path = script(
        dir.path(),
        "ed.sh",
        "#!/bin/sh\nprintf 'from editor\\n' > \"$1\"\n",
    );
    let message = commit::prepare_commit_message_with_env(
        &repo(dir.path()),
        b"",
        false,
        true,
        None,
        &editor_env(script_path.as_os_str()),
    )
    .unwrap();
    let outcome =
        commit::apply_bytes_with_options(&repo(dir.path()), message.as_slice(), options()).unwrap();
    assert!(commit_bytes(dir.path(), "HEAD").ends_with(b"\n\nfrom editor\n"));
    undo::apply(&repo(dir.path())).unwrap();
    assert!(!dir.path().join(".git/refs/heads/main").exists());
    assert_eq!(fs::read(dir.path().join("f.txt")).unwrap(), b"one\n");

    // The same editor path participates in failpoint recovery: finalize a BeforeFinalize crash.
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    stage_all(dir.path());
    let message = commit::prepare_commit_message_with_env(
        &repo(dir.path()),
        b"",
        false,
        true,
        None,
        &editor_env(script_path.as_os_str()),
    )
    .unwrap();
    let error = commit::apply_bytes_with_options_with_hook(
        &repo(dir.path()),
        message.as_slice(),
        options(),
        |point| {
            if point == Failpoint::BeforeFinalize {
                Err(git2_core::Error::Io(std::io::Error::other(
                    "injected editor commit failure",
                )))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("injected editor commit failure"));
    let recovery = RecoveryRepository::open(dir.path()).unwrap();
    assert!(matches!(
        recover(&recovery).unwrap(),
        RecoveryOutcome::Finalized { .. }
    ));
    assert!(commit_bytes(dir.path(), "HEAD").ends_with(b"\n\nfrom editor\n"));
    assert_ne!(outcome.commit_oid.to_hex(), rev_parse(dir.path(), "HEAD"));
}
