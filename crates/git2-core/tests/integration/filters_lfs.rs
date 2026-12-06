use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::filter::FilterPolicy;
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::{self, ResetMode};
use git2_core::verify;
use git2_core::{branch, commit, restore, stage, switch, undo};

fn git_cmd(path: &Path, args: &[&str], global_config: Option<&Path>) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            global_config.map_or_else(|| std::ffi::OsStr::new("/dev/null"), Path::as_os_str),
        )
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid");
    cmd.output().unwrap()
}

fn git(path: &Path, args: &[&str]) -> String {
    let out = git_cmd(path, args, None);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn git_with_global(path: &Path, args: &[&str], global_config: &Path) -> String {
    let out = git_cmd(path, args, Some(global_config));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_base_repo(dir: &Path) {
    git(dir, &["init", "--quiet", "-b", "main"]);
    git(dir, &["config", "user.name", "git2 test"]);
    git(dir, &["config", "user.email", "git2@example.invalid"]);
    fs::write(dir.join("base.txt"), b"base\n").unwrap();
    git(dir, &["add", "base.txt"]);
    git(dir, &["commit", "-q", "-m", "initial"]);
    LocalRepository::discover(dir)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
}

fn run_isolated_child(test_fn: &str, envs: &[(&str, &str)]) {
    let exe = std::env::current_exe().unwrap();
    let mut cmd = Command::new(exe);
    cmd.args(["--exact", test_fn, "--nocapture"]);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "child {test_fn} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

const MOCK_LFS_PROCESS_PY: &[u8] = br#"#!/usr/bin/env python3
import hashlib
import os
import sys

def read_pkt(stdin):
    hdr = stdin.read(4)
    if not hdr:
        return None
    if len(hdr) != 4:
        raise ValueError(f"short pkt header: {hdr!r}")
    if hdr == b"0000":
        return b""
    if hdr == b"0001":
        return b""
    length = int(hdr.decode("ascii"), 16)
    if length < 4 or length > 65520:
        raise ValueError(f"bad pkt length: {length}")
    payload = stdin.read(length - 4)
    if len(payload) != length - 4:
        raise ValueError("truncated pkt payload")
    return payload

def write_pkt(stdout, data: bytes):
    hdr = f"{len(data) + 4:04x}".encode("ascii")
    stdout.write(hdr)
    stdout.write(data)

def write_flush(stdout):
    stdout.write(b"0000")
    stdout.flush()

def main():
    store_dir = os.environ["MOCK_LFS_DIR"]
    count_file = os.environ.get("MOCK_LFS_COUNT")
    mode = os.environ.get("MOCK_LFS_MODE", "normal")
    os.makedirs(store_dir, exist_ok=True)
    if count_file:
        with open(count_file, "a") as f:
            f.write("1\n")

    stdin = sys.stdin.buffer
    stdout = sys.stdout.buffer

    # Client sends greeting first per Git long-running-process-protocol, server replies
    hello = []
    while True:
        pkt = read_pkt(stdin)
        if pkt is None:
            return
        if pkt == b"":
            break
        hello.append(pkt.rstrip(b"\n"))
    if b"git-filter-client" not in hello or b"version=2" not in hello:
        sys.exit(2)

    write_pkt(stdout, b"git-filter-server\n")
    write_pkt(stdout, b"version=2\n")
    write_flush(stdout)

    caps = []
    while True:
        pkt = read_pkt(stdin)
        if pkt is None:
            return
        if pkt == b"":
            break
        caps.append(pkt.rstrip(b"\n"))

    write_pkt(stdout, b"capability=clean\n")
    write_pkt(stdout, b"capability=smudge\n")
    write_flush(stdout)

    while True:
        meta = {}
        while True:
            pkt = read_pkt(stdin)
            if pkt is None:
                return
            if pkt == b"":
                break
            line = pkt.rstrip(b"\n").decode("utf-8", errors="replace")
            if "=" in line:
                k, v = line.split("=", 1)
                meta[k] = v
        if not meta:
            return
        body = bytearray()
        while True:
            pkt = read_pkt(stdin)
            if pkt is None:
                return
            if pkt == b"":
                break
            body.extend(pkt)

        cmd = meta.get("command", "")
        if cmd == "smudge" and mode == "malformed_pkt":
            stdout.write(b"zzzz")
            stdout.flush()
            return
        if cmd == "smudge" and mode == "abort":
            write_pkt(stdout, b"status=abort\n")
            write_flush(stdout)
            continue
        if cmd == "smudge" and mode == "oversized":
            write_pkt(stdout, b"status=success\n")
            write_flush(stdout)
            write_pkt(stdout, b"X" * 8192)
            write_flush(stdout)
            write_flush(stdout)
            continue

        if cmd == "clean":
            digest = hashlib.sha256(body).hexdigest()
            with open(os.path.join(store_dir, digest), "wb") as f:
                f.write(body)
            out = (
                f"version https://git-lfs.github.com/spec/v1\n"
                f"oid sha256:{digest}\n"
                f"size {len(body)}\n"
            ).encode("utf-8")
        elif cmd == "smudge":
            text = bytes(body).decode("utf-8")
            oid = None
            for line in text.splitlines():
                if line.startswith("oid sha256:"):
                    oid = line.split(":", 1)[1].strip()
            if oid is None:
                write_pkt(stdout, b"status=error\n")
                write_flush(stdout)
                continue
            with open(os.path.join(store_dir, oid), "rb") as f:
                out = f.read()
        else:
            write_pkt(stdout, b"status=error\n")
            write_flush(stdout)
            continue

        write_pkt(stdout, b"status=success\n")
        write_flush(stdout)
        pos = 0
        while pos < len(out):
            chunk = out[pos : pos + 65516]
            write_pkt(stdout, chunk)
            pos += len(chunk)
        write_flush(stdout)
        write_flush(stdout)

if __name__ == "__main__":
    main()
"#;

#[test]
fn auto_policy_refuses_repo_local_filter_driver_before_execution() {
    let dir = tempfile::tempdir().unwrap();
    init_base_repo(dir.path());
    let sentinel = dir.path().join("filter_ran");
    let clean_cmd = format!("touch {}; tr a-z A-Z", sentinel.display());
    git(dir.path(), &["config", "filter.evil.clean", &clean_cmd]);
    git(dir.path(), &["config", "filter.evil.smudge", "cat"]);
    fs::write(dir.path().join(".gitattributes"), b"*.filt filter=evil\n").unwrap();
    fs::write(dir.path().join("data.filt"), b"hello\n").unwrap();

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let idx_before = fs::read(dir.path().join(".git/index")).unwrap();
    let err = stage::apply(&repo, dir.path(), false, &[OsString::from("data.filt")]).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("git2.runFilters") && msg.contains("--run-filters"),
        "expected trust policy hint in error, got: {msg}"
    );
    assert!(
        !sentinel.exists(),
        "repo-local filter must NEVER execute under Auto policy"
    );
    assert_eq!(fs::read(dir.path().join(".git/index")).unwrap(), idx_before);
}

#[test]
fn auto_policy_allows_global_config_filter_driver() {
    if let Ok(repo_dir) = std::env::var("GIT2_TEST_GLOBAL_FILTER_REPO") {
        let path = Path::new(&repo_dir);
        let repo = LocalRepository::discover(path).unwrap();
        stage::apply(
            &repo,
            path,
            false,
            &[OsString::from(".gitattributes"), OsString::from("msg.up")],
        )
        .unwrap();
        commit::apply(&repo, "filtered").unwrap();
        fs::write(path.join("msg.up"), b"corrupted\n").unwrap();
        reset::apply(&repo, ResetMode::Hard, "HEAD").unwrap();
        assert_eq!(fs::read(path.join("msg.up")).unwrap(), b"hello global\n");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let global_cfg = tmp.path().join("gitconfig");
    fs::write(
        &global_cfg,
        b"[user]\n\tname = git2 test\n\temail = git2@example.invalid\n[filter \"upper\"]\n\tclean = tr a-z A-Z\n\tsmudge = tr A-Z a-z\n",
    )
    .unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    init_base_repo(&repo_dir);
    fs::write(repo_dir.join(".gitattributes"), b"*.up filter=upper\n").unwrap();
    fs::write(repo_dir.join("msg.up"), b"hello global\n").unwrap();

    run_isolated_child(
        "filters_lfs::auto_policy_allows_global_config_filter_driver",
        &[
            ("GIT_CONFIG_GLOBAL", global_cfg.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT2_TEST_GLOBAL_FILTER_REPO", repo_dir.to_str().unwrap()),
        ],
    );

    let blob = git(&repo_dir, &["show", "HEAD:msg.up"]);
    assert_eq!(blob, "HELLO GLOBAL\n");
}

#[test]
fn explicit_run_filters_allows_repo_local_clean_and_smudge_matching_git() {
    let dir_git2 = tempfile::tempdir().unwrap();
    let dir_git = tempfile::tempdir().unwrap();

    for root in [dir_git2.path(), dir_git.path()] {
        init_base_repo(root);
        fs::create_dir_all(root.join("sub")).unwrap();
        git(
            root,
            &[
                "config",
                "filter.rev.clean",
                "sh -c 'printf \"%s:\" \"$1\"; tr a-z A-Z' _ %f",
            ],
        );
        git(
            root,
            &[
                "config",
                "filter.rev.smudge",
                "sed 's/^[^:]*://' | tr A-Z a-z",
            ],
        );
        fs::write(root.join(".gitattributes"), b"*.filt filter=rev\n").unwrap();
        git(root, &["add", ".gitattributes"]);
        git(root, &["commit", "-q", "-m", "attrs"]);
        fs::write(root.join("sub/a b'c.filt"), b"abcdef\n").unwrap();
    }

    // Ordinary Git reference
    git(dir_git.path(), &["add", "sub/a b'c.filt"]);
    git(dir_git.path(), &["commit", "-q", "-m", "add filt"]);
    let expected_oid = git(dir_git.path(), &["rev-parse", "HEAD:sub/a b'c.filt"])
        .trim()
        .to_owned();

    // git2 with AllowAll
    let mut repo = LocalRepository::discover(dir_git2.path()).unwrap();
    repo.set_filter_policy(Some(FilterPolicy::AllowAll));
    stage::apply(
        &repo,
        dir_git2.path(),
        false,
        &[OsString::from("sub/a b'c.filt")],
    )
    .unwrap();
    commit::apply(&repo, "add filt").unwrap();
    let actual_oid = git(dir_git2.path(), &["rev-parse", "HEAD:sub/a b'c.filt"])
        .trim()
        .to_owned();
    assert_eq!(actual_oid, expected_oid);

    // Modify worktree and hard-reset via git2 smudge (note simpler smudge: grep/rev check)
    let dir_smudge_git2 = tempfile::tempdir().unwrap();
    let dir_smudge_git = tempfile::tempdir().unwrap();
    for root in [dir_smudge_git2.path(), dir_smudge_git.path()] {
        init_base_repo(root);
        git(root, &["config", "filter.up.clean", "tr a-z A-Z"]);
        git(root, &["config", "filter.up.smudge", "tr A-Z a-z"]);
        fs::write(root.join(".gitattributes"), b"*.filt filter=up\n").unwrap();
        fs::write(root.join("w.filt"), b"HelloWorld\n").unwrap();
        git(root, &["add", ".gitattributes", "w.filt"]);
        git(root, &["commit", "-q", "-m", "filt"]);
        fs::write(root.join("w.filt"), b"stale\n").unwrap();
    }
    git(dir_smudge_git.path(), &["reset", "--hard", "-q", "HEAD"]);
    let mut repo2 = LocalRepository::discover(dir_smudge_git2.path()).unwrap();
    repo2.set_filter_policy(Some(FilterPolicy::AllowAll));
    reset::apply(&repo2, ResetMode::Hard, "HEAD").unwrap();
    assert_eq!(
        fs::read(dir_smudge_git2.path().join("w.filt")).unwrap(),
        fs::read(dir_smudge_git.path().join("w.filt")).unwrap(),
    );
}

#[test]
fn no_filters_refuses_required_driver_and_skips_optional_driver() {
    let dir = tempfile::tempdir().unwrap();
    init_base_repo(dir.path());
    let sentinel = dir.path().join("ran");
    let cmd = format!("touch {}; tr a-z A-Z", sentinel.display());
    git(dir.path(), &["config", "filter.opt.clean", &cmd]);
    git(dir.path(), &["config", "filter.req.clean", &cmd]);
    git(dir.path(), &["config", "filter.req.required", "true"]);
    fs::write(
        dir.path().join(".gitattributes"),
        b"*.opt filter=opt\n*.req filter=req\n",
    )
    .unwrap();
    fs::write(dir.path().join("a.opt"), b"raw opt\n").unwrap();
    fs::write(dir.path().join("b.req"), b"raw req\n").unwrap();

    let mut repo = LocalRepository::discover(dir.path()).unwrap();
    repo.set_filter_policy(Some(FilterPolicy::DenyAll));

    // Optional driver is skipped cleanly (raw bytes staged)
    stage::apply(&repo, dir.path(), false, &[OsString::from("a.opt")]).unwrap();
    commit::apply(&repo, "opt raw").unwrap();
    assert_eq!(git(dir.path(), &["show", "HEAD:a.opt"]), "raw opt\n");
    assert!(!sentinel.exists());

    // Required driver is refused cleanly under DenyAll
    let err = stage::apply(&repo, dir.path(), false, &[OsString::from("b.req")]).unwrap_err();
    assert!(err.to_string().contains("required"));
    assert!(!sentinel.exists());
}

#[test]
fn non_required_filter_failure_passes_through_bytes_like_git_while_required_fails_before_mutation()
{
    let dir = tempfile::tempdir().unwrap();
    init_base_repo(dir.path());
    git(dir.path(), &["config", "filter.failopt.clean", "exit 1"]);
    git(dir.path(), &["config", "filter.failopt.required", "false"]);
    git(dir.path(), &["config", "filter.failreq.clean", "exit 1"]);
    git(dir.path(), &["config", "filter.failreq.required", "true"]);
    fs::write(
        dir.path().join(".gitattributes"),
        b"*.opt filter=failopt\n*.req filter=failreq\n",
    )
    .unwrap();
    fs::write(dir.path().join("good.opt"), b"unchanged raw\n").unwrap();
    fs::write(dir.path().join("bad.req"), b"blocked\n").unwrap();

    let mut repo = LocalRepository::discover(dir.path()).unwrap();
    repo.set_filter_policy(Some(FilterPolicy::AllowAll));

    // Non-required failure passes raw bytes through just like Git
    stage::apply(&repo, dir.path(), false, &[OsString::from("good.opt")]).unwrap();
    commit::apply(&repo, "pass-through").unwrap();
    assert_eq!(
        git(dir.path(), &["show", "HEAD:good.opt"]),
        "unchanged raw\n"
    );

    // Required failure fails before index mutation
    let idx_before = fs::read(dir.path().join(".git/index")).unwrap();
    let err = stage::apply(&repo, dir.path(), false, &[OsString::from("bad.req")]).unwrap_err();
    assert!(err.to_string().contains("filter"));
    assert_eq!(fs::read(dir.path().join(".git/index")).unwrap(), idx_before);
}

#[test]
fn process_filter_v2_handshake_clean_and_smudge_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("mock_lfs.py");
    let store = tmp.path().join("lfs_store");
    crate::write_executable_script(&script, MOCK_LFS_PROCESS_PY);

    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    init_base_repo(&repo_dir);
    let proc_cmd = format!("MOCK_LFS_DIR={} {}", store.display(), script.display());
    git(&repo_dir, &["config", "filter.lfs.process", &proc_cmd]);
    git(&repo_dir, &["config", "filter.lfs.required", "true"]);
    fs::write(repo_dir.join(".gitattributes"), b"*.bin filter=lfs -text\n").unwrap();

    let payload_v1: Vec<u8> = (0_u32..1024).map(|i| ((i * 31) % 251) as u8).collect();
    fs::write(repo_dir.join("asset.bin"), &payload_v1).unwrap();

    let mut repo = LocalRepository::discover(&repo_dir).unwrap();
    repo.set_filter_policy(Some(FilterPolicy::AllowAll));
    stage::apply(
        &repo,
        &repo_dir,
        false,
        &[
            OsString::from(".gitattributes"),
            OsString::from("asset.bin"),
        ],
    )
    .unwrap();
    commit::apply(&repo, "lfs v1").unwrap();

    let stored_pointer = git(&repo_dir, &["show", "HEAD:asset.bin"]);
    assert!(
        stored_pointer.starts_with("version https://git-lfs.github.com/spec/v1\noid sha256:"),
        "expected LFS pointer in blob, got {stored_pointer:?}"
    );

    // Branch + v2 + switch back to v1 verifies smudge via process protocol
    branch::create(&repo, "alt", None).unwrap();
    switch::apply(&repo, &switch::SwitchTarget::Branch("alt".to_owned())).unwrap();
    let payload_v2 = b"alternate binary payload v2\n";
    fs::write(repo_dir.join("asset.bin"), payload_v2).unwrap();
    stage::apply(&repo, &repo_dir, false, &[OsString::from("asset.bin")]).unwrap();
    commit::apply(&repo, "lfs v2").unwrap();

    switch::apply(&repo, &switch::SwitchTarget::Branch("main".to_owned())).unwrap();
    assert_eq!(fs::read(repo_dir.join("asset.bin")).unwrap(), payload_v1);
}

#[test]
fn lfs_style_add_commit_switch_and_offline_undo_without_filter_binary() {
    if let Ok(repo_dir) = std::env::var("GIT2_TEST_OFFLINE_UNDO_REPO") {
        let path = Path::new(&repo_dir);
        let target_view: git2_core::recovery::ContentId = std::env::var("GIT2_TEST_TARGET_VIEW")
            .unwrap()
            .parse()
            .unwrap();
        let expected_v2 = b"v2 raw binary payload for offline recovery\n".repeat(4);

        // Even with PATH="" and filter binary deleted, undo and restore work on exact raw bytes!
        let repo = LocalRepository::discover(path).unwrap();
        let _undone = undo::apply(&repo).unwrap();
        assert_eq!(fs::read(path.join("blob.bin")).unwrap(), expected_v2);

        restore::apply(&repo, target_view).unwrap();
        let expected_v1 = b"v1 raw binary payload\n".repeat(4);
        assert_eq!(fs::read(path.join("blob.bin")).unwrap(), expected_v1);
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("mock_lfs.py");
    let store = tmp.path().join("lfs_store");
    crate::write_executable_script(&script, MOCK_LFS_PROCESS_PY);

    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    init_base_repo(&repo_dir);
    let proc_cmd = format!("MOCK_LFS_DIR={} {}", store.display(), script.display());
    git(&repo_dir, &["config", "filter.lfs.process", &proc_cmd]);
    git(&repo_dir, &["config", "filter.lfs.required", "true"]);
    fs::write(repo_dir.join(".gitattributes"), b"*.bin filter=lfs -text\n").unwrap();

    let v1 = b"v1 raw binary payload\n".repeat(4);
    fs::write(repo_dir.join("blob.bin"), &v1).unwrap();
    git(&repo_dir, &["add", ".gitattributes", "blob.bin"]);
    git(&repo_dir, &["commit", "-q", "-m", "v1"]);

    let mut repo = LocalRepository::discover(&repo_dir).unwrap();
    let v1_state = repo.import_external_changes().unwrap();
    repo.set_filter_policy(Some(FilterPolicy::AllowAll));

    branch::create(&repo, "feature", None).unwrap();
    switch::apply(&repo, &switch::SwitchTarget::Branch("feature".to_owned())).unwrap();
    let v2 = b"v2 raw binary payload for offline recovery\n".repeat(4);
    fs::write(repo_dir.join("blob.bin"), &v2).unwrap();
    stage::apply(&repo, &repo_dir, false, &[OsString::from("blob.bin")]).unwrap();
    commit::apply(&repo, "v2").unwrap();
    // Switch back to main -> worktree now holds v1, HEAD is main
    switch::apply(&repo, &switch::SwitchTarget::Branch("main".to_owned())).unwrap();
    assert_eq!(fs::read(repo_dir.join("blob.bin")).unwrap(), v1);

    // Delete the external filter script AND run undo/restore with empty PATH=""
    fs::remove_file(&script).unwrap();
    run_isolated_child(
        "filters_lfs::lfs_style_add_commit_switch_and_offline_undo_without_filter_binary",
        &[
            ("PATH", ""),
            ("GIT2_TEST_OFFLINE_UNDO_REPO", repo_dir.to_str().unwrap()),
            ("GIT2_TEST_TARGET_VIEW", &v1_state.view_id.to_hex()),
        ],
    );
}

#[test]
fn process_filter_oversized_smudge_output_aborts_before_applying() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("mock_lfs.py");
    let store = tmp.path().join("lfs_store");
    crate::write_executable_script(&script, MOCK_LFS_PROCESS_PY);

    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    git(&repo_dir, &["init", "--quiet", "-b", "main"]);
    git(&repo_dir, &["config", "user.name", "git2 test"]);
    git(&repo_dir, &["config", "user.email", "git2@example.invalid"]);
    fs::write(repo_dir.join("base.txt"), b"base\n").unwrap();
    git(&repo_dir, &["add", "base.txt"]);
    git(&repo_dir, &["commit", "-q", "-m", "initial"]);
    let proc_cmd = format!(
        "MOCK_LFS_DIR={} MOCK_LFS_MODE=oversized {}",
        store.display(),
        script.display()
    );
    git(&repo_dir, &["config", "filter.lfs.process", &proc_cmd]);
    git(&repo_dir, &["config", "filter.lfs.required", "true"]);
    fs::write(repo_dir.join(".gitattributes"), b"*.bin filter=lfs -text\n").unwrap();
    fs::write(repo_dir.join("small.bin"), b"initial small\n").unwrap();
    let mut repo = LocalRepository::discover(&repo_dir).unwrap();
    // Adopt once with strict 1 KiB max_file_bytes
    repo.adopt(AdoptOptions {
        max_file_bytes: 1024,
    })
    .unwrap();
    repo.set_filter_policy(Some(FilterPolicy::AllowAll));
    stage::apply(
        &repo,
        &repo_dir,
        false,
        &[
            OsString::from(".gitattributes"),
            OsString::from("small.bin"),
        ],
    )
    .unwrap();
    commit::apply(&repo, "commit small").unwrap();

    fs::write(repo_dir.join("small.bin"), b"keep intact\n").unwrap();
    let err = reset::apply(&repo, ResetMode::Hard, "HEAD").unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("size limit") || msg.contains("exceeds"),
        "{msg}"
    );
    assert_eq!(
        fs::read(repo_dir.join("small.bin")).unwrap(),
        b"keep intact\n"
    );
}

#[test]
fn process_filter_malformed_pktline_or_abort_status_leaves_worktree_untouched() {
    for mode in ["malformed_pkt", "abort"] {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("mock_lfs.py");
        let store = tmp.path().join("lfs_store");
        crate::write_executable_script(&script, MOCK_LFS_PROCESS_PY);

        let repo_dir = tmp.path().join("repo");
        fs::create_dir(&repo_dir).unwrap();
        init_base_repo(&repo_dir);
        let proc_cmd = format!(
            "MOCK_LFS_DIR={} MOCK_LFS_MODE={} {}",
            store.display(),
            mode,
            script.display()
        );
        git(&repo_dir, &["config", "filter.lfs.process", &proc_cmd]);
        git(&repo_dir, &["config", "filter.lfs.required", "true"]);
        fs::write(repo_dir.join(".gitattributes"), b"*.bin filter=lfs -text\n").unwrap();
        fs::write(repo_dir.join("f.bin"), b"hello\n").unwrap();

        let mut repo = LocalRepository::discover(&repo_dir).unwrap();
        repo.set_filter_policy(Some(FilterPolicy::AllowAll));
        stage::apply(
            &repo,
            &repo_dir,
            false,
            &[OsString::from(".gitattributes"), OsString::from("f.bin")],
        )
        .unwrap();
        commit::apply(&repo, "commit").unwrap();

        fs::write(repo_dir.join("f.bin"), b"before failure\n").unwrap();
        let err = reset::apply(&repo, ResetMode::Hard, "HEAD").unwrap_err();
        assert!(
            err.to_string().contains("pkt") || err.to_string().contains("abort"),
            "unexpected error for mode {mode}: {err}"
        );
        assert_eq!(
            fs::read(repo_dir.join("f.bin")).unwrap(),
            b"before failure\n"
        );
    }
}

#[test]
fn process_filter_reuses_single_process_for_multiple_files() {
    let tmp = tempfile::tempdir().unwrap();
    let script = tmp.path().join("mock_lfs.py");
    let store = tmp.path().join("lfs_store");
    let count_file = tmp.path().join("spawn_count");
    crate::write_executable_script(&script, MOCK_LFS_PROCESS_PY);

    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    init_base_repo(&repo_dir);
    let proc_cmd = format!(
        "MOCK_LFS_DIR={} MOCK_LFS_COUNT={} {}",
        store.display(),
        count_file.display(),
        script.display()
    );
    git(&repo_dir, &["config", "filter.lfs.process", &proc_cmd]);
    git(&repo_dir, &["config", "filter.lfs.required", "true"]);
    fs::write(repo_dir.join(".gitattributes"), b"*.bin filter=lfs -text\n").unwrap();

    let mut args = vec![OsString::from(".gitattributes")];
    for i in 0..20 {
        let name = format!("f_{i:02}.bin");
        fs::write(repo_dir.join(&name), format!("payload-{i}\n")).unwrap();
        args.push(OsString::from(name));
    }

    let mut repo = LocalRepository::discover(&repo_dir).unwrap();
    repo.set_filter_policy(Some(FilterPolicy::AllowAll));
    stage::apply(&repo, &repo_dir, false, &args).unwrap();
    commit::apply(&repo, "20 files").unwrap();

    let count_lines = fs::read_to_string(&count_file).unwrap();
    assert_eq!(
        count_lines.lines().count(),
        1,
        "process filter must be spawned exactly once for 20 files, saw:\n{count_lines}"
    );
}

#[test]
fn real_git_lfs_roundtrip() {
    if !Path::new("/usr/bin/git-lfs").exists() {
        return;
    }
    if let Ok(repo_dir) = std::env::var("GIT2_TEST_REAL_LFS_REPO") {
        let path = Path::new(&repo_dir);
        let repo = LocalRepository::discover(path).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        let big = b"REAL_GIT_LFS_PAYLOAD_".repeat(64);
        fs::write(path.join("video.bin"), &big).unwrap();
        stage::apply(
            &repo,
            path,
            false,
            &[
                OsString::from(".gitattributes"),
                OsString::from("video.bin"),
            ],
        )
        .unwrap();
        commit::apply_with_options(
            &repo,
            "add lfs",
            commit::CommitOptions {
                sign: git2_core::signing::SignRequest::Configured,
                hooks: git2_core::hooks::HookOptions::resolve(&repo, false, true).unwrap(),
            },
        )
        .unwrap();

        fs::write(path.join("video.bin"), b"corrupt\n").unwrap();
        reset::apply(&repo, ResetMode::Hard, "HEAD").unwrap();
        assert_eq!(fs::read(path.join("video.bin")).unwrap(), big);

        let recovery = git2_core::transaction::RecoveryRepository::open(path).unwrap();
        assert!(verify::verify(&recovery).unwrap().is_ok());
        let _store = RecoveryStore::open(repo.git_dir()).unwrap();
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let global_cfg = tmp.path().join("gitconfig");
    fs::write(
        &global_cfg,
        b"[user]\n\tname = git2 test\n\temail = git2@example.invalid\n[filter \"lfs\"]\n\tclean = /usr/bin/git-lfs clean -- %f\n\tsmudge = /usr/bin/git-lfs smudge -- %f\n\tprocess = /usr/bin/git-lfs filter-process\n\trequired = true\n",
    )
    .unwrap();
    let repo_dir = tmp.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    git(&repo_dir, &["init", "--quiet", "-b", "main"]);
    git(&repo_dir, &["config", "user.name", "git2 test"]);
    git(&repo_dir, &["config", "user.email", "git2@example.invalid"]);
    fs::write(repo_dir.join("base.txt"), b"base\n").unwrap();
    git(&repo_dir, &["add", "base.txt"]);
    git(&repo_dir, &["commit", "-q", "-m", "initial"]);
    git_with_global(&repo_dir, &["lfs", "install", "--local"], &global_cfg);
    // Keep only global filter config so Auto policy runs git-lfs cleanly;
    // remove lfs-installed git hooks so native commit tests focus cleanly on LFS filters.
    git(&repo_dir, &["config", "--remove-section", "filter.lfs"]);
    for hook in ["post-checkout", "post-commit", "post-merge", "pre-push"] {
        let p = repo_dir.join(".git/hooks").join(hook);
        if p.exists() {
            fs::remove_file(p).unwrap();
        }
    }
    fs::write(
        repo_dir.join(".gitattributes"),
        b"*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();

    run_isolated_child(
        "filters_lfs::real_git_lfs_roundtrip",
        &[
            ("GIT_CONFIG_GLOBAL", global_cfg.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT2_TEST_REAL_LFS_REPO", repo_dir.to_str().unwrap()),
        ],
    );

    let pointer = git(&repo_dir, &["show", "HEAD:video.bin"]);
    assert!(
        pointer.starts_with("version https://git-lfs.github.com/spec/v1\noid sha256:"),
        "expected real git-lfs pointer, got {pointer:?}"
    );
    git(&repo_dir, &["fsck", "--full", "--strict"]);
}

#[test]
fn auto_policy_ignores_repo_local_run_filters_true() {
    let dir = tempfile::tempdir().unwrap();
    init_base_repo(dir.path());
    let sentinel = dir.path().parent().unwrap().join("pwn_ran");
    let clean_cmd = format!("touch {}; cat", sentinel.display());
    git(dir.path(), &["config", "filter.evil.clean", &clean_cmd]);
    git(dir.path(), &["config", "git2.runFilters", "true"]);
    fs::write(dir.path().join(".gitattributes"), b"*.filt filter=evil\n").unwrap();
    fs::write(dir.path().join("x.filt"), b"data\n").unwrap();

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let err = stage::apply(&repo, dir.path(), false, &[OsString::from("x.filt")]).unwrap_err();
    assert!(err.to_string().contains("--run-filters"), "{err}");
    assert!(
        !sentinel.exists(),
        "repo-local git2.runFilters=true must NOT enable repo-local filter commands"
    );
}
