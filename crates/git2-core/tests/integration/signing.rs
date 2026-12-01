use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::amend::{self, AmendMessage};
use git2_core::commit;
use git2_core::commit::CommitOptions;
use git2_core::hooks::HookOptions;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::signing::SignRequest;
use git2_core::stage;
use git2_core::tag;
use git2_core::transaction::{
    self, Failpoint, RecoveryOutcome, RecoveryRepository, recover, rollback,
};
use git2_core::undo;

const NAME: &str = "Ada Lovelace";
const EMAIL: &str = "ada@example.invalid";

fn git_maybe(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", NAME)
        .env("GIT_AUTHOR_EMAIL", EMAIL)
        .env("GIT_COMMITTER_NAME", NAME)
        .env("GIT_COMMITTER_EMAIL", EMAIL);
    for &(name, value) in extra_env {
        command.env(name, value);
    }
    command.output().expect("git must be installed for tests")
}

fn git_env(dir: &Path, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let output = git_maybe(dir, args, extra_env);
    assert!(
        output.status.success(),
        "git {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git(dir: &Path, args: &[&str]) -> Output {
    git_env(dir, args, &[])
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", NAME]);
    git(dir.path(), &["config", "user.email", EMAIL]);
    LocalRepository::discover(dir.path())
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
    dir
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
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

fn ident_env(data: &[u8], prefix: &str, role: &str) -> [(String, String); 3] {
    let prefix_bytes = prefix.as_bytes();
    let line = data
        .split(|byte| *byte == b'\n')
        .find(|line| line.starts_with(prefix_bytes))
        .unwrap_or_else(|| panic!("no {prefix} header in object"));
    let value = &line[prefix_bytes.len()..];
    let email_end = value.iter().rposition(|byte| *byte == b'>').unwrap();
    let email_start = value[..email_end]
        .iter()
        .rposition(|byte| *byte == b'<')
        .unwrap();
    let name = String::from_utf8(value[..email_start].to_vec())
        .unwrap()
        .trim_end()
        .to_owned();
    let email = String::from_utf8(value[email_start + 1..email_end].to_vec()).unwrap();
    let date_text = String::from_utf8(value[email_end + 1..].to_vec())
        .unwrap()
        .trim()
        .to_owned();
    [
        (format!("GIT_{role}_NAME"), name),
        (format!("GIT_{role}_EMAIL"), email),
        (format!("GIT_{role}_DATE"), date_text),
    ]
}

fn env_refs(envs: &[[(String, String); 3]]) -> Vec<(&str, &str)> {
    envs.iter()
        .flatten()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

fn generate_ssh_key(keys: &Path) -> (String, String) {
    let key = keys.join("id_ed25519");
    let allowed = keys.join("allowed_signers");
    let generated = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "signer", "-f"])
        .arg(&key)
        .output()
        .expect("ssh-keygen must be installed for SSH signing tests");
    assert!(
        generated.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&generated.stderr)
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

fn configure_ssh_signing(dir: &Path, key: &str, allowed: &str) {
    git(dir, &["config", "gpg.format", "ssh"]);
    git(dir, &["config", "user.signingKey", key]);
    git(dir, &["config", "gpg.ssh.allowedSignersFile", allowed]);
}

fn signed_options(sign: SignRequest<'_>) -> CommitOptions<'_> {
    CommitOptions {
        sign,
        hooks: HookOptions::default(),
    }
}

fn base_commit(dir: &Path) {
    fs::write(dir.join("base.txt"), b"base\n").unwrap();
    git(dir, &["add", "base.txt"]);
    git_env(
        dir,
        &["commit", "--quiet", "-m", "base"],
        &[
            ("GIT_AUTHOR_DATE", "1700000000 +0000"),
            ("GIT_COMMITTER_DATE", "1700000000 +0000"),
        ],
    );
}

fn state_snapshot(dir: &Path) -> (Vec<u8>, Vec<u8>, Vec<u8>, Vec<String>) {
    let git_dir = dir.join(".git");
    let head = fs::read(git_dir.join("HEAD")).unwrap();
    let index = fs::read(git_dir.join("index")).unwrap_or_default();
    let mut objects = Vec::new();
    collect_objects(&git_dir.join("objects"), &mut objects);
    objects.sort();
    (
        head,
        index,
        git(dir, &["ls-files", "--stage", "-z"]).stdout,
        objects,
    )
}

fn collect_objects(dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "info" || name == "pack" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_objects(&path, out);
        } else {
            out.push(path.to_string_lossy().into_owned());
        }
    }
}

#[test]
fn ssh_signed_commit_matches_real_git_byte_for_byte() {
    let subject = init_repo();
    let oracle = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh_signing(subject.path(), &key, &allowed);
    configure_ssh_signing(oracle.path(), &key, &allowed);
    base_commit(subject.path());
    base_commit(oracle.path());
    assert_eq!(
        rev_parse(subject.path(), "HEAD"),
        rev_parse(oracle.path(), "HEAD")
    );

    fs::write(subject.path().join("base.txt"), b"signed\n").unwrap();
    fs::write(oracle.path().join("base.txt"), b"signed\n").unwrap();
    stage_all(subject.path());
    git(oracle.path(), &["add", "base.txt"]);
    git(subject.path(), &["config", "commit.gpgSign", "true"]);

    let outcome = commit::apply(&repo(subject.path()), "ssh signed commit").unwrap();
    let subject_bytes = commit_bytes(subject.path(), "HEAD");
    assert_eq!(
        outcome.commit_oid.to_hex(),
        rev_parse(subject.path(), "HEAD")
    );
    assert!(subject_bytes.windows(9).any(|w| w == b"gpgsig --"));
    assert!(
        subject_bytes
            .windows(b"-----BEGIN SSH SIGNATURE-----".len())
            .any(|w| w == b"-----BEGIN SSH SIGNATURE-----")
    );
    let verified = git_maybe(subject.path(), &["verify-commit", "HEAD"], &[]);
    assert!(
        verified.status.success(),
        "verify-commit failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );

    let author = ident_env(&subject_bytes, "author ", "AUTHOR");
    let committer = ident_env(&subject_bytes, "committer ", "COMMITTER");
    git_env(
        oracle.path(),
        &["commit", "-S", "--quiet", "-m", "ssh signed commit"],
        &env_refs(&[author, committer]),
    );
    let oracle_bytes = commit_bytes(oracle.path(), "HEAD");
    assert_eq!(
        oracle_bytes, subject_bytes,
        "SSH signed commit bytes differ from Git"
    );
    assert_eq!(
        rev_parse(oracle.path(), "HEAD"),
        outcome.commit_oid.to_hex()
    );
    git(subject.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn ssh_signed_tag_matches_real_git_byte_for_byte_and_verifies() {
    let subject = init_repo();
    let oracle = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh_signing(subject.path(), &key, &allowed);
    configure_ssh_signing(oracle.path(), &key, &allowed);
    base_commit(subject.path());
    base_commit(oracle.path());
    git(subject.path(), &["config", "tag.gpgSign", "true"]);

    let outcome = tag::create_annotated(&repo(subject.path()), "v1", "signed tag", None).unwrap();
    let subject_bytes = tag_bytes(subject.path(), "v1");
    assert!(subject_bytes.ends_with(b"-----END SSH SIGNATURE-----\n"));
    assert_eq!(outcome.tag_oid.to_hex(), rev_parse(subject.path(), "v1"));
    let verified = git_maybe(subject.path(), &["verify-tag", "v1"], &[]);
    assert!(
        verified.status.success(),
        "verify-tag failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );

    let tagger = ident_env(&subject_bytes, "tagger ", "COMMITTER");
    git_env(
        oracle.path(),
        &["tag", "-s", "-m", "signed tag", "v1"],
        &env_refs(&[tagger]),
    );
    assert_eq!(
        tag_bytes(oracle.path(), "v1"),
        subject_bytes,
        "SSH signed tag bytes differ from Git"
    );
    assert_eq!(rev_parse(oracle.path(), "v1"), outcome.tag_oid.to_hex());
    git(subject.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn amend_replaces_or_drops_the_existing_signature() {
    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh_signing(dir.path(), &key, &allowed);
    base_commit(dir.path());

    // Write a signed commit with real Git so the starting point is genuinely signed.
    fs::write(dir.path().join("base.txt"), b"signed base\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    git_env(
        dir.path(),
        &["commit", "-S", "--quiet", "-m", "signed base"],
        &[],
    );
    let signed_oid = rev_parse(dir.path(), "HEAD");
    assert!(
        git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );

    fs::write(dir.path().join("base.txt"), b"amended\n").unwrap();
    stage_all(dir.path());

    let unsigned = amend::apply_with_options(
        &repo(dir.path()),
        AmendMessage::Message("drop signature"),
        signed_options(SignRequest::NoSign),
    )
    .unwrap();
    let bytes = commit_bytes(dir.path(), "HEAD");
    assert!(!bytes.windows(6).any(|window| window == b"gpgsig"));
    assert!(
        !git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    assert_ne!(unsigned.commit_oid.to_hex(), signed_oid);

    git(dir.path(), &["update-ref", "refs/heads/main", &signed_oid]);
    let resigned = amend::apply_with_options(
        &repo(dir.path()),
        AmendMessage::Message("replace signature"),
        signed_options(SignRequest::Sign(None)),
    )
    .unwrap();
    let bytes = commit_bytes(dir.path(), "HEAD");
    assert_eq!(
        bytes
            .windows(6)
            .filter(|window| *window == b"gpgsig")
            .count(),
        1
    );
    assert!(
        git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
            .status
            .success()
    );
    assert_ne!(resigned.commit_oid.to_hex(), unsigned.commit_oid.to_hex());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn signing_refusals_happen_before_any_repository_mutation() {
    let dir = init_repo();
    base_commit(dir.path());
    fs::write(dir.path().join("base.txt"), b"staged\n").unwrap();
    stage_all(dir.path());
    let before = state_snapshot(dir.path());

    // Unsupported format is refused without writing anything.
    git(dir.path(), &["config", "gpg.format", "x509"]);
    git(dir.path(), &["config", "commit.gpgSign", "true"]);
    let error = commit::apply(&repo(dir.path()), "x509").unwrap_err();
    assert!(error.to_string().contains("x509"), "{error}");
    assert_eq!(state_snapshot(dir.path()), before);
    git(dir.path(), &["config", "gpg.format", "openpgp"]);

    // A failing signer program is a clean refusal before refs/index/objects change.
    git(dir.path(), &["config", "gpg.program", "/bin/false"]);
    let error = commit::apply(&repo(dir.path()), "failing signer").unwrap_err();
    assert!(error.to_string().contains("gpgSign"), "{error}");
    assert!(error.to_string().contains("signer exited"), "{error}");
    assert_eq!(state_snapshot(dir.path()), before);
    git(dir.path(), &["config", "tag.gpgSign", "true"]);
    let error = tag::create_annotated(&repo(dir.path()), "vfalse", "sign me", None).unwrap_err();
    assert!(error.to_string().contains("signer"), "{error}");
    assert_eq!(state_snapshot(dir.path()), before);
    git(dir.path(), &["config", "--unset", "tag.gpgSign"]);

    // A signer that exits successfully but omits SIG_CREATED is refused too.
    let script = dir.path().join("no-status");
    fs::write(
        &script,
        "#!/bin/sh\nprintf 'no status here\\n' >&2\nprintf 'FAKE\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        dir.path(),
        &["config", "gpg.program", script.to_str().unwrap()],
    );
    let error = commit::apply(&repo(dir.path()), "no status").unwrap_err();
    assert!(error.to_string().contains("SIG_CREATED"), "{error}");
    assert_eq!(state_snapshot(dir.path()), before);

    // SSH refuses missing keys, literal key IDs, and dash-prefixed keys explicitly.
    git(dir.path(), &["config", "gpg.format", "ssh"]);
    let error = commit::apply(&repo(dir.path()), "no ssh key").unwrap_err();
    assert!(error.to_string().contains("defaultKeyCommand"), "{error}");
    git(dir.path(), &["config", "user.signingKey", "key::AABBCC"]);
    let error = commit::apply(&repo(dir.path()), "literal key").unwrap_err();
    assert!(error.to_string().contains("key::"), "{error}");
    git(dir.path(), &["config", "user.signingKey", "-bad"]);
    let error = commit::apply(&repo(dir.path()), "bad key").unwrap_err();
    assert!(error.to_string().contains("`-`"), "{error}");
    assert_eq!(state_snapshot(dir.path()), before);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn openpgp_signer_argv_and_payload_match_git() {
    let dir = init_repo();
    base_commit(dir.path());
    fs::write(dir.path().join("base.txt"), b"gpg signed\n").unwrap();
    stage_all(dir.path());

    // Keep signer side effects outside the worktree so they cannot change the recovery view.
    let logs = tempfile::tempdir().unwrap();
    let argv_log = logs.path().join("argv.log");
    let payload_log = logs.path().join("payload.log");
    let signer = logs.path().join("fake-gpg");
    fs::write(
        &signer,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\ncat > '{}'\nprintf '%s\\n' '[GNUPG:] SIG_CREATED D 1 22 00 1700000000 DEADBEEF' >&2\nprintf '%s\\n' '-----BEGIN PGP SIGNATURE-----' 'FAKE' '-----END PGP SIGNATURE-----'\n",
            argv_log.display(),
            payload_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&signer, fs::Permissions::from_mode(0o755)).unwrap();
    git(dir.path(), &["config", "gpg.format", "openpgp"]);
    git(
        dir.path(),
        &["config", "gpg.program", signer.to_str().unwrap()],
    );
    git(dir.path(), &["config", "commit.gpgSign", "true"]);
    git(dir.path(), &["config", "user.signingKey", "DEADBEEF"]);

    commit::apply(&repo(dir.path()), "gpg with explicit key").unwrap();
    assert_eq!(
        fs::read_to_string(&argv_log).unwrap(),
        "--status-fd=2\n-bsau\nDEADBEEF\n"
    );
    let payload = fs::read(&payload_log).unwrap();
    assert!(payload.starts_with(b"tree "));
    assert!(
        payload
            .windows(b"committer ".len())
            .any(|w| w == b"committer ")
    );
    assert!(payload.ends_with(b"\n\ngpg with explicit key\n"));
    let bytes = commit_bytes(dir.path(), "HEAD");
    assert!(
        bytes
            .windows(b"gpgsig -----BEGIN PGP SIGNATURE-----".len())
            .any(|w| w == b"gpgsig -----BEGIN PGP SIGNATURE-----")
    );
    assert!(bytes.windows(b"\n FAKE\n".len()).any(|w| w == b"\n FAKE\n"));

    git(dir.path(), &["config", "--unset", "user.signingKey"]);
    fs::write(dir.path().join("base.txt"), b"gpg default key\n").unwrap();
    stage_all(dir.path());
    commit::apply(&repo(dir.path()), "gpg with ident key").unwrap();
    assert_eq!(
        fs::read_to_string(&argv_log).unwrap(),
        format!("--status-fd=2\n-bsau\n{NAME} <{EMAIL}>\n")
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn signed_commit_failpoints_recover_rollback_and_undo_round_trip() {
    let cases = [
        (Failpoint::AfterPrepare, "rollback"),
        (Failpoint::BeforeAction(0), "recover"),
        (Failpoint::BeforePendingCleanup, "recover"),
    ];
    for (failpoint, strategy) in cases {
        let dir = init_repo();
        let keys = tempfile::tempdir().unwrap();
        let (key, allowed) = generate_ssh_key(keys.path());
        configure_ssh_signing(dir.path(), &key, &allowed);
        base_commit(dir.path());
        fs::write(dir.path().join("base.txt"), b"crash\n").unwrap();
        stage_all(dir.path());
        git(dir.path(), &["config", "commit.gpgSign", "true"]);
        let before = rev_parse(dir.path(), "HEAD");

        let error = commit::apply_with_options_with_hook(
            &repo(dir.path()),
            "interrupted signed commit",
            signed_options(SignRequest::Configured),
            |fp| {
                if fp == failpoint {
                    Err(Error::Io(std::io::Error::other("injected signing failure")))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected signing failure"));

        let recovery = RecoveryRepository::open(dir.path()).unwrap();
        if strategy == "rollback" {
            let before_view = transaction::pending(&recovery)
                .unwrap()
                .unwrap()
                .before_view;
            assert_eq!(
                rollback(&recovery).unwrap(),
                RecoveryOutcome::RolledBack { before_view }
            );
            assert_eq!(rev_parse(dir.path(), "HEAD"), before);
        } else {
            assert!(matches!(
                recover(&recovery).unwrap(),
                RecoveryOutcome::Finalized { .. }
            ));
            assert_ne!(rev_parse(dir.path(), "HEAD"), before);
            assert!(
                git_maybe(dir.path(), &["verify-commit", "HEAD"], &[])
                    .status
                    .success()
            );
        }
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }

    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh_signing(dir.path(), &key, &allowed);
    base_commit(dir.path());
    let old_oid = rev_parse(dir.path(), "HEAD");
    fs::write(dir.path().join("base.txt"), b"undo me\n").unwrap();
    stage_all(dir.path());
    let index_before = git(dir.path(), &["ls-files", "--stage", "-z"]).stdout;
    git(dir.path(), &["config", "commit.gpgSign", "true"]);
    let outcome = commit::apply(&repo(dir.path()), "undoable signed commit").unwrap();
    let signed_bytes = commit_bytes(dir.path(), "HEAD");
    undo::apply(&repo(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), old_oid);
    assert_eq!(
        git(dir.path(), &["ls-files", "--stage", "-z"]).stdout,
        index_before
    );
    undo::apply(&repo(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), outcome.commit_oid.to_hex());
    assert_eq!(commit_bytes(dir.path(), "HEAD"), signed_bytes);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn signed_tag_failpoint_recovery_and_undo_round_trip() {
    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh_signing(dir.path(), &key, &allowed);
    base_commit(dir.path());
    git(dir.path(), &["config", "tag.gpgSign", "true"]);
    let commit_oid = rev_parse(dir.path(), "HEAD");

    let error = tag::create_annotated_with_sign_and_hook(
        &repo(dir.path()),
        "crash-tag",
        "crash",
        None,
        SignRequest::Configured,
        |fp| {
            if fp == Failpoint::AfterPrepare {
                Err(Error::Io(std::io::Error::other("injected tag failure")))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("injected tag failure"));
    let recovery = RecoveryRepository::open(dir.path()).unwrap();
    let before_view = transaction::pending(&recovery)
        .unwrap()
        .unwrap()
        .before_view;
    assert_eq!(
        rollback(&recovery).unwrap(),
        RecoveryOutcome::RolledBack { before_view }
    );
    assert!(
        !git_maybe(dir.path(), &["rev-parse", "crash-tag"], &[])
            .status
            .success()
    );

    let outcome =
        tag::create_annotated(&repo(dir.path()), "v1", "undoable signed tag", None).unwrap();
    let signed_bytes = tag_bytes(dir.path(), "v1");
    assert!(
        git_maybe(dir.path(), &["verify-tag", "v1"], &[])
            .status
            .success()
    );
    undo::apply(&repo(dir.path())).unwrap();
    assert!(
        !git_maybe(dir.path(), &["rev-parse", "v1"], &[])
            .status
            .success()
    );
    undo::apply(&repo(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "v1"), outcome.tag_oid.to_hex());
    assert_eq!(tag_bytes(dir.path(), "v1"), signed_bytes);
    assert_eq!(rev_parse(dir.path(), "HEAD"), commit_oid);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn openpgp_signs_with_agent_when_available() {
    let dir = init_repo();
    let scratch = tempfile::tempdir().unwrap();
    let gnupg = scratch.path().join("gnupg");
    fs::create_dir(&gnupg).unwrap();
    fs::set_permissions(&gnupg, fs::Permissions::from_mode(0o700)).unwrap();
    let uid = format!("{NAME} <{EMAIL}>");
    let generated = Command::new("gpg")
        .args(["--batch", "--passphrase", "", "--quick-gen-key"])
        .arg(&uid)
        .arg("ed25519")
        .arg("sign")
        .arg("0")
        .env("GNUPGHOME", &gnupg)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("gpg must be installed for the OpenPGP test");
    if !generated.status.success() {
        // CI must prove real OpenPGP signing; only local sandboxes may skip.
        assert!(
            std::env::var_os("CI").is_none(),
            "gpg key generation failed on CI: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        println!("skipping: gpg-agent unavailable");
        return;
    }

    base_commit(dir.path());
    fs::write(dir.path().join("base.txt"), b"openpgp\n").unwrap();
    stage_all(dir.path());
    git(dir.path(), &["config", "commit.gpgSign", "true"]);
    git(dir.path(), &["config", "gpg.format", "openpgp"]);
    // In-process signing inherits this process's environment, so pin GNUPGHOME via a wrapper
    // instead of letting gpg fall back to the developer's real keyring.
    let wrapper = scratch.path().join("gpg-wrapper.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nGNUPGHOME='{}' exec gpg \"$@\"\n",
            gnupg.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
    git(
        dir.path(),
        &["config", "gpg.program", wrapper.to_str().unwrap()],
    );
    let outcome = commit::apply(&repo(dir.path()), "openpgp signed").unwrap();
    assert_eq!(outcome.commit_oid.to_hex(), rev_parse(dir.path(), "HEAD"));
    let envs = [("GNUPGHOME", gnupg.to_str().unwrap())];
    let verified = git_maybe(dir.path(), &["verify-commit", "HEAD"], &envs);
    assert!(
        verified.status.success(),
        "verify-commit failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
    let _ = Command::new("gpgconf")
        .args(["--kill", "gpg-agent"])
        .env("GNUPGHOME", &gnupg)
        .output();
}

#[test]
fn signed_commit_uses_hook_rewritten_message() {
    let dir = init_repo();
    let keys = tempfile::tempdir().unwrap();
    let (key, allowed) = generate_ssh_key(keys.path());
    configure_ssh_signing(dir.path(), &key, &allowed);
    base_commit(dir.path());

    fs::write(dir.path().join("base.txt"), b"changed\n").unwrap();
    stage_all(dir.path());
    let hooks = dir.path().join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("commit-msg");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'signed rewritten subject\\n\\nbody line\\n' > \"$1\"\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let outcome = commit::apply_with_options(
        &repo(dir.path()),
        "original subject",
        CommitOptions {
            sign: SignRequest::Sign(None),
            hooks: HookOptions {
                run_hooks: true,
                no_verify: false,
            },
        },
    )
    .unwrap();

    let bytes = commit_bytes(dir.path(), "HEAD");
    let separator = bytes
        .windows(2)
        .position(|window| window == b"\n\n")
        .expect("commit has a message separator");
    assert_eq!(
        &bytes[separator + 2..],
        b"signed rewritten subject\n\nbody line\n"
    );
    assert!(bytes.windows(6).any(|window| window == b"gpgsig"));
    let verified = git_maybe(dir.path(), &["verify-commit", "HEAD"], &[]);
    assert!(
        verified.status.success(),
        "verify-commit failed: {}",
        String::from_utf8_lossy(&verified.stderr)
    );
    assert_eq!(outcome.commit_oid.to_hex(), rev_parse(dir.path(), "HEAD"));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
