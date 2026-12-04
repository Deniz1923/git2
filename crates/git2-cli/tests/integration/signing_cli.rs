use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const NAME: &str = "CLI Signer";
const EMAIL: &str = "cli-signer@example.invalid";
const DATE: &str = "1700000000 +0000";

fn command_isolated(
    binary: &str,
    directory: &Path,
    arguments: &[&str],
    extra_env: &[(&str, &str)],
) -> Output {
    let mut command = Command::new(binary);
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", NAME)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_COMMITTER_NAME", NAME)
        .env("GIT_COMMITTER_EMAIL", EMAIL)
        .env("GIT_AUTHOR_DATE", DATE)
        .env("GIT_COMMITTER_DATE", DATE);
    for &(name, value) in extra_env {
        command.env(name, value);
    }
    command.output().expect("run test binary")
}

fn git2_isolated(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    command_isolated(env!("CARGO_BIN_EXE_git2"), directory, arguments, extra_env)
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_isolated(directory, arguments, &[])
}

fn git_maybe(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    command_isolated("git", directory, arguments, extra_env)
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_maybe(directory, arguments, &[]);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", NAME]);
    git(dir.path(), &["config", "user.email", EMAIL]);
    success(&git2(dir.path(), &["adopt"]), "adopt");
    dir
}

fn generate_ssh_key(keys: &Path) -> (String, String) {
    let key = keys.join("id_ed25519");
    let allowed = keys.join("allowed_signers");
    let output = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "signer", "-f"])
        .arg(&key)
        .output()
        .expect("ssh-keygen must be installed");
    assert!(
        output.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let public = fs::read_to_string(keys.join("id_ed25519.pub")).unwrap();
    let mut fields = public.split_whitespace();
    let algorithm = fields.next().unwrap();
    let blob = fields.next().unwrap();
    fs::write(&allowed, format!("signer {algorithm} {blob}\n")).unwrap();
    (
        key.to_string_lossy().into_owned(),
        allowed.to_string_lossy().into_owned(),
    )
}

fn configure_ssh(dir: &Path, key: &str, allowed: &str) {
    git(dir, &["config", "gpg.format", "ssh"]);
    git(dir, &["config", "user.signingKey", key]);
    git(dir, &["config", "gpg.ssh.allowedSignersFile", allowed]);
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

fn state_snapshot(dir: &Path) -> Vec<u8> {
    let mut out = fs::read(dir.join(".git/HEAD")).unwrap();
    out.extend_from_slice(&git(dir, &["ls-files", "--stage", "-z"]).stdout);
    out.extend_from_slice(&git(dir, &["show-ref", "--head"]).stdout);
    out
}

#[test]
fn cli_commit_sign_flags_config_and_byte_parity_with_git() {
    let subject = init_repo();
    let oracle = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh(subject.path(), &key, &allowed);
    configure_ssh(oracle.path(), &key, &allowed);

    fs::write(subject.path().join("file.txt"), b"one\n").unwrap();
    fs::write(oracle.path().join("file.txt"), b"one\n").unwrap();
    success(&git2(subject.path(), &["add", "--all"]), "stage subject");
    git(oracle.path(), &["add", "--all"]);

    // Bare -S signs; the output format stays the same and Git verifies the result.
    let signed = git2(subject.path(), &["commit", "-S", "-m", "cli signed"]);
    success(&signed, "commit -S");
    let text = String::from_utf8(signed.stdout).unwrap();
    assert!(text.starts_with("committed "), "{text}");
    assert!(
        text.contains(" at view ") && text.contains(" as operation "),
        "{text}"
    );
    assert!(
        git_maybe(subject.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    sign_oracle_commit(&oracle);
    let oracle_bytes = commit_bytes(oracle.path(), "HEAD");
    assert_eq!(
        commit_bytes(subject.path(), "HEAD"),
        oracle_bytes,
        "git2 -S commit bytes differ from git commit -S"
    );

    // commit.gpgSign=true signs without a flag; --no-gpg-sign overrides it.
    git(subject.path(), &["config", "commit.gpgSign", "true"]);
    fs::write(subject.path().join("file.txt"), b"two\n").unwrap();
    success(&git2(subject.path(), &["add", "--all"]), "stage two");
    success(
        &git2(subject.path(), &["commit", "-m", "signed by config"]),
        "config signed commit",
    );
    assert!(
        commit_bytes(subject.path(), "HEAD")
            .windows(6)
            .any(|w| w == b"gpgsig")
    );

    fs::write(subject.path().join("file.txt"), b"three\n").unwrap();
    success(&git2(subject.path(), &["add", "--all"]), "stage three");
    success(
        &git2(
            subject.path(),
            &["commit", "--no-gpg-sign", "-m", "unsigned override"],
        ),
        "--no-gpg-sign",
    );
    assert!(
        !commit_bytes(subject.path(), "HEAD")
            .windows(6)
            .any(|w| w == b"gpgsig")
    );

    // --gpg-sign=<key> and -S<key> both accept an explicit key.
    fs::write(subject.path().join("file.txt"), b"four\n").unwrap();
    success(&git2(subject.path(), &["add", "--all"]), "stage four");
    let long = git2(
        subject.path(),
        &["commit", &format!("--gpg-sign={key}"), "-m", "long key"],
    );
    success(&long, "--gpg-sign=<key>");
    assert!(
        git_maybe(subject.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    fs::write(subject.path().join("file.txt"), b"five\n").unwrap();
    success(&git2(subject.path(), &["add", "--all"]), "stage five");
    let short = git2(
        subject.path(),
        &["commit", &format!("-S{key}"), "-m", "short key"],
    );
    success(&short, "-S<key>");
    assert!(
        git_maybe(subject.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    git(subject.path(), &["fsck", "--full", "--strict"]);
}

fn sign_oracle_commit(oracle: &tempfile::TempDir) {
    let output = git_maybe(
        oracle.path(),
        &["commit", "-S", "--quiet", "-m", "cli signed"],
        &[],
    );
    success(&output, "oracle git commit -S");
    assert_eq!(rev_parse(oracle.path(), "HEAD").len(), 40);
}

#[test]
fn cli_tag_sign_flags_and_output_match_git() {
    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh(dir.path(), &key, &allowed);
    git(dir.path(), &["config", "user.name", NAME]);
    git(dir.path(), &["config", "user.email", EMAIL]);
    base_commit_via_git2(&dir);

    let signed = git2(dir.path(), &["tag", "-s", "-m", "signed tag", "v-s"]);
    success(&signed, "tag -s");
    let text = String::from_utf8(signed.stdout).unwrap();
    assert!(text.starts_with("created annotated tag v-s "), "{text}");
    assert!(
        text.contains(" at view ") && text.contains(" as operation "),
        "{text}"
    );
    assert!(
        git_maybe(dir.path(), &["verify-tag", "v-s"], &[])
            .status
            .success()
    );

    let by_key = git2(
        dir.path(),
        &["tag", "-u", &key, "-m", "signed by key", "v-u"],
    );
    success(&by_key, "tag -u");
    assert!(
        git_maybe(dir.path(), &["verify-tag", "v-u"], &[])
            .status
            .success()
    );

    git(dir.path(), &["config", "tag.gpgSign", "true"]);
    let configured = git2(
        dir.path(),
        &["tag", "-a", "-m", "signed by config", "v-config"],
    );
    success(&configured, "tag.gpgSign");
    assert!(
        tag_bytes(dir.path(), "v-config")
            .windows(29)
            .any(|w| w == b"-----BEGIN SSH SIGNATURE-----")
    );

    let missing_message = git2_isolated(
        dir.path(),
        &["tag", "-s", "v-no-message"],
        &[("GIT_EDITOR", ":")],
    );
    assert!(!missing_message.status.success());
    assert!(String::from_utf8_lossy(&missing_message.stderr).contains("no tag message?"));
    let conflict = git2(dir.path(), &["tag", "-s", "-d", "v-s"]);
    assert!(!conflict.status.success());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

fn base_commit_via_git2(dir: &tempfile::TempDir) {
    fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage base");
    success(&git2(dir.path(), &["commit", "-m", "base"]), "base commit");
}

#[test]
fn cli_amend_signing_flags_replace_or_drop_signature() {
    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh(dir.path(), &key, &allowed);
    base_commit_via_git2(&dir);
    fs::write(dir.path().join("base.txt"), b"signed\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage signed");
    success(
        &git2(dir.path(), &["commit", "-S", "-m", "signed"]),
        "signed base",
    );
    let signed_oid = rev_parse(dir.path(), "HEAD");

    fs::write(dir.path().join("base.txt"), b"amended\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage amend");
    let dropped = git2(
        dir.path(),
        &["commit", "--amend", "--no-gpg-sign", "-m", "dropped"],
    );
    success(&dropped, "amend --no-gpg-sign");
    assert!(String::from_utf8_lossy(&dropped.stdout).starts_with("amended "));
    assert!(
        !commit_bytes(dir.path(), "HEAD")
            .windows(6)
            .any(|w| w == b"gpgsig")
    );

    let resigned = git2(dir.path(), &["commit", "--amend", "-S", "-m", "resigned"]);
    success(&resigned, "amend -S");
    assert!(
        git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    assert_ne!(rev_parse(dir.path(), "HEAD"), signed_oid);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_signing_refusals_leave_repository_unchanged() {
    let dir = init_repo();
    base_commit_via_git2(&dir);
    fs::write(dir.path().join("base.txt"), b"staged\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage");
    let before = state_snapshot(dir.path());

    git(dir.path(), &["config", "gpg.program", "/bin/false"]);
    git(dir.path(), &["config", "commit.gpgSign", "true"]);
    let failing = git2(dir.path(), &["commit", "-m", "failing signer"]);
    assert!(!failing.status.success());
    let stderr = String::from_utf8_lossy(&failing.stderr);
    assert!(stderr.contains("gpgSign"), "{stderr}");
    assert!(stderr.contains("signer"), "{stderr}");
    assert_eq!(state_snapshot(dir.path()), before);
    assert!(git2(dir.path(), &["log"]).status.success());

    git(dir.path(), &["config", "gpg.format", "x509"]);
    let unsupported = git2(dir.path(), &["commit", "-S", "-m", "x509"]);
    assert!(!unsupported.status.success());
    assert!(String::from_utf8_lossy(&unsupported.stderr).contains("x509"));
    assert_eq!(state_snapshot(dir.path()), before);

    let tag_failure = git2(dir.path(), &["tag", "-s", "-m", "tag", "v-bad"]);
    assert!(!tag_failure.status.success());
    assert_eq!(state_snapshot(dir.path()), before);
    success(
        &git2(dir.path(), &["recover", "--status"]),
        "recover status",
    );
}

#[test]
fn cli_unsigned_commit_and_tag_still_work_without_git_on_path() {
    let dir = init_repo();
    fs::write(dir.path().join("offline.txt"), b"offline\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage offline");
    let committed = git2_isolated(
        dir.path(),
        &["commit", "-m", "offline commit"],
        &[("PATH", "")],
    );
    success(&committed, "offline commit");
    let annotated = git2_isolated(
        dir.path(),
        &["tag", "-a", "-m", "offline tag", "v-offline"],
        &[("PATH", "")],
    );
    success(&annotated, "offline annotated tag");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_commit_sign_and_run_hooks_together_signs_the_rewritten_message() {
    let help = git2(Path::new("."), &["commit", "--help"]);
    let help_text = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "-S",
        "--gpg-sign",
        "--no-gpg-sign",
        "--run-hooks",
        "--no-verify",
        "--amend",
        "--no-edit",
        "-m",
    ] {
        assert!(
            help_text.contains(flag),
            "missing {flag} in help: {help_text}"
        );
    }

    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh(dir.path(), &key, &allowed);
    fs::write(dir.path().join("file.txt"), b"one\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage");

    let hooks = dir.path().join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("commit-msg");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'signed by cli hook\\n' > \"$1\"\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let committed = git2(
        dir.path(),
        &["commit", "-S", "--run-hooks", "-m", "original subject"],
    );
    success(&committed, "commit -S --run-hooks");
    let message = String::from_utf8(git(dir.path(), &["log", "-1", "--format=%B"]).stdout).unwrap();
    assert!(message.contains("signed by cli hook"), "{message}");
    assert!(
        git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );

    // The same flags also work with --amend/--no-edit, and --no-verify wins over --run-hooks.
    fs::write(dir.path().join("file.txt"), b"two\n").unwrap();
    success(&git2(dir.path(), &["add", "--all"]), "stage two");
    let amended = git2(
        dir.path(),
        &[
            "commit",
            "--amend",
            "--no-edit",
            "--gpg-sign",
            "--run-hooks",
            "--no-verify",
        ],
    );
    success(&amended, "amend with all flags");
    assert!(
        git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
