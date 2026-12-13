use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::history::{self, HistoryKind, HistoryStatus, MergeOptions};
use git2_core::object::ObjectFormat;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::rerere;
use git2_core::transaction::RecoveryRepository;
use git2_core::undo;

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Rerere Test")
        .env("GIT_AUTHOR_EMAIL", "rerere@example.invalid")
        .env("GIT_COMMITTER_NAME", "Rerere Test")
        .env("GIT_COMMITTER_EMAIL", "rerere@example.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn setup_conflict_repo(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Rerere Test"]);
    git(&work, &["config", "user.email", "rerere@example.invalid"]);
    git(&work, &["config", "rerere.enabled", "true"]);
    fs::write(work.join("file.txt"), b"header\nbase\nfooter\n").unwrap();
    git(&work, &["add", "file.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("file.txt"), b"header\nside\nfooter\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "side"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("file.txt"), b"header\nmain\nfooter\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main"]);

    let repo = LocalRepository::discover(&work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    work
}

#[test]
fn rerere_conflict_id_is_symmetric_and_strips_diff3_base() {
    let a = b"ctx\n<<<<<<< HEAD\nalpha\n=======\nbeta\n>>>>>>> side\nend\n";
    let b = b"ctx\n<<<<<<< side\nbeta\n||||||| base\nold\n=======\nalpha\n>>>>>>> main\nend\n";
    let (id_a, norm_a) = rerere::normalize_conflict_file(a, ObjectFormat::Sha1).unwrap();
    let (id_b, norm_b) = rerere::normalize_conflict_file(b, ObjectFormat::Sha1).unwrap();
    assert_eq!(id_a, id_b);
    assert_eq!(norm_a, norm_b);
    assert_eq!(id_a.len(), 40);

    let (id_256, _) = rerere::normalize_conflict_file(a, ObjectFormat::Sha256).unwrap();
    assert_eq!(id_256.len(), 64);
}

#[test]
fn rerere_records_resolution_auto_resolves_after_undo_and_survives_abort() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_conflict_repo(root.path(), "rr-roundtrip");

    // First conflict: records preimage in `.git/rr-cache/`.
    let repo = LocalRepository::discover(&work).unwrap();
    let stopped = history::merge(
        &repo,
        &MergeOptions {
            commit: "side".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);

    let conflict_repo = LocalRepository::discover_allowing_conflicts(&work).unwrap();
    assert_eq!(
        rerere::status(&conflict_repo).unwrap(),
        vec![bstr::BString::from("file.txt")]
    );
    assert_eq!(
        rerere::remaining(&conflict_repo).unwrap(),
        vec![bstr::BString::from("file.txt")]
    );

    // Resolve and commit -> records postimage in `.git/rr-cache/`.
    fs::write(work.join("file.txt"), b"header\nboth\nfooter\n").unwrap();
    let rec = RecoveryRepository::open(&work).unwrap();
    let cwd = work.clone();
    let _ = git2_core::sequencer::conflict_add_with_hook(
        &rec,
        &cwd,
        false,
        &[std::ffi::OsString::from("file.txt")],
        |_| Ok(()),
    )
    .unwrap();
    let finished = history::continue_operation(&rec, HistoryKind::Merge).unwrap();
    assert_eq!(finished.status, HistoryStatus::Applied);

    // Undo the merge -> `.git/rr-cache/` MUST survive untouched!
    let repo = LocalRepository::discover(&work).unwrap();
    undo::apply(&repo).unwrap();
    assert_eq!(
        fs::read_to_string(work.join("file.txt")).unwrap(),
        "header\nmain\nfooter\n"
    );

    // Enable `rerere.autoUpdate = true` and repeat the merge -> auto-resolved AND auto-staged!
    git(&work, &["config", "rerere.autoUpdate", "true"]);
    let repo = LocalRepository::discover(&work).unwrap();
    let second = history::merge(
        &repo,
        &MergeOptions {
            commit: "side".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(second.status, HistoryStatus::Stopped);
    assert_eq!(
        fs::read_to_string(work.join("file.txt")).unwrap(),
        "header\nboth\nfooter\n"
    );
    // Because autoUpdate staged the resolution, `merge --continue` succeeds directly!
    let rec = RecoveryRepository::open(&work).unwrap();
    let cont = history::continue_operation(&rec, HistoryKind::Merge).unwrap();
    assert_eq!(cont.status, HistoryStatus::Applied);

    // Undo again, conflict again, then `--abort` -> rr-cache postimage STILL preserved!
    undo::apply(&LocalRepository::discover(&work).unwrap()).unwrap();
    let third = history::merge(
        &LocalRepository::discover(&work).unwrap(),
        &MergeOptions {
            commit: "side".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(third.status, HistoryStatus::Stopped);
    let _ = history::abort(
        &RecoveryRepository::open(&work).unwrap(),
        HistoryKind::Merge,
    )
    .unwrap();

    // Verify `rr-cache` still holds the entry with `postimage`.
    let entries: Vec<_> = fs::read_dir(work.join(".git/rr-cache"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert!(entries.iter().any(|p| p.join("postimage").is_file()));
}

#[test]
fn rerere_interoperates_bidirectionally_with_git_rerere() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_conflict_repo(root.path(), "rr-git-interop");

    // 1. Trigger conflict with ordinary `git merge`, let `git rerere` record preimage + postimage!
    let out = Command::new("git")
        .args(["merge", "side"])
        .current_dir(&work)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(!out.status.success());
    fs::write(work.join("file.txt"), b"header\ngit-resolved\nfooter\n").unwrap();
    git(&work, &["add", "file.txt"]);
    git(&work, &["commit", "--quiet", "--no-edit"]);

    // Reset back to pre-merge commit so `git2` sees the same conflict using Git's rr-cache entry!
    git(&work, &["reset", "--quiet", "--hard", "HEAD~1"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let stopped = history::merge(
        &repo,
        &MergeOptions {
            commit: "side".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    assert_eq!(
        fs::read_to_string(work.join("file.txt")).unwrap(),
        "header\ngit-resolved\nfooter\n",
        "git2 rerere must reuse the conflict-ID written by ordinary `git rerere`"
    );
}
