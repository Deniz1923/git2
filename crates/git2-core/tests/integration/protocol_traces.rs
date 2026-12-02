use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;

use git2_core::commit::{self, CommitOptions};
use git2_core::gc::{self, Options as GcOptions};
use git2_core::history::{self, HistoryKind, HistoryStatus, MergeOptions};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::stage;
use git2_core::trace::{TraceCaptureGuard, TraceEvent, TxTraceState, format_pending_trace_tla};
use git2_core::transaction::{self, Failpoint, RecoveryOutcome, RecoveryRepository};

fn git(path: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "trace test")
        .env("GIT_AUTHOR_EMAIL", "trace@example.invalid")
        .env("GIT_COMMITTER_NAME", "trace test")
        .env("GIT_COMMITTER_EMAIL", "trace@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn adopted_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Trace Test"]);
    git(
        dir.path(),
        &["config", "user.email", "trace@example.invalid"],
    );
    fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "initial"]);
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    dir
}

fn fail_on(target: Failpoint) -> impl FnMut(Failpoint) -> git2_core::Result<()> {
    move |fp| {
        if fp == target {
            Err(git2_core::Error::UnsupportedRepository(format!(
                "injected failpoint {fp:?}"
            )))
        } else {
            Ok(())
        }
    }
}

#[test]
fn pending_transaction_failpoints_and_trace_export() {
    let dir = adopted_repo();
    fs::write(dir.path().join("a.txt"), b"alpha\n").unwrap();
    fs::write(dir.path().join("b.txt"), b"beta\n").unwrap();

    let guard = TraceCaptureGuard::start();
    let local = LocalRepository::discover(dir.path()).unwrap();
    let paths = [OsString::from("a.txt"), OsString::from("b.txt")];
    let err = stage::apply_with_hook(
        &local,
        dir.path(),
        false,
        &paths,
        fail_on(Failpoint::BeforeFinalize),
    )
    .unwrap_err();
    assert!(err.to_string().contains("injected failpoint"));

    let rec = RecoveryRepository::open(dir.path()).unwrap();
    let err2 = transaction::recover_with_hook(&rec, fail_on(Failpoint::RecoverAfterOperationWrite))
        .unwrap_err();
    assert!(err2.to_string().contains("injected failpoint"));

    let outcome = transaction::recover(&rec).unwrap();
    assert!(matches!(outcome, RecoveryOutcome::Finalized { .. }));

    // Round 2: prepare commit and roll back at Prepared.
    let err3 = commit::apply_with_options_with_hook(
        &local,
        "staged two files",
        CommitOptions::default(),
        fail_on(Failpoint::AfterPrepare),
    )
    .unwrap_err();
    assert!(err3.to_string().contains("injected failpoint"));
    let rb = transaction::rollback(&rec).unwrap();
    assert!(matches!(rb, RecoveryOutcome::RolledBack { .. }));

    let events = guard.finish();
    let tx_steps: Vec<TxTraceState> = events
        .iter()
        .filter_map(|event| match event {
            TraceEvent::Tx(state) => Some(state.clone()),
            _ => None,
        })
        .collect();
    assert!(tx_steps.len() >= 10);
    assert!(tx_steps.iter().all(|s| s.before_durable));
    assert_eq!(tx_steps.last().unwrap().phase, "None");
    assert!(!tx_steps.last().unwrap().pending_present);
    assert_eq!(tx_steps.last().unwrap().tx_round, 2);

    let max_actions = tx_steps
        .iter()
        .map(|s| s.total_actions)
        .max()
        .unwrap_or(1)
        .max(1);
    let tla = format_pending_trace_tla(max_actions, &tx_steps);
    assert!(tla.contains("MODULE PendingTransactionTraceData"));
    if let Ok(export_dir) = std::env::var("GIT2_EXPORT_TRACE_DIR") {
        let out_path = Path::new(&export_dir).join("PendingTransactionTraceData.tla");
        fs::write(out_path, tla).unwrap();
    }
    let encoded_json = events[0].to_json().to_json_string();
    assert!(encoded_json.contains("\"schema_version\":1"));
}

#[test]
fn delegated_history_trace_matches_protocol() {
    let dir = adopted_repo();
    git(dir.path(), &["checkout", "--quiet", "-b", "side"]);
    fs::write(dir.path().join("base.txt"), b"from side\n").unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "side change"]);
    git(dir.path(), &["checkout", "--quiet", "main"]);
    fs::write(dir.path().join("base.txt"), b"from main\n").unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "main change"]);

    let local = LocalRepository::discover(dir.path()).unwrap();

    let guard = TraceCaptureGuard::start();
    let opts = MergeOptions {
        commit: "side".to_owned(),
        ff_only: false,
        no_ff: false,
        message: None,
        quiet: true,
    };
    let merge_outcome = history::merge(&local, &opts).unwrap();
    assert_eq!(merge_outcome.status, HistoryStatus::Stopped);

    fs::write(dir.path().join("base.txt"), b"resolved\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    let rec = RecoveryRepository::open(dir.path()).unwrap();
    let cont = history::continue_operation_quiet(&rec, HistoryKind::Merge, true).unwrap();
    assert_eq!(cont.status, HistoryStatus::Applied);

    let events = guard.finish();
    assert!(events.iter().any(|e| matches!(
        e,
        TraceEvent::Delegated {
            state: "Conflicted",
            delegated_present: true,
            conflict_state: true,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TraceEvent::Delegated {
            state: "Committed",
            delegated_present: true,
            ..
        }
    )));
    assert!(matches!(
        events.last(),
        Some(TraceEvent::Delegated {
            state: "None",
            delegated_present: false,
            conflict_state: false,
            ..
        })
    ));
}

#[test]
fn gc_horizon_and_lock_traces_match_protocols() {
    let dir = adopted_repo();
    let local = LocalRepository::discover(dir.path()).unwrap();
    for idx in 1..=3 {
        let name = format!("f{idx}.txt");
        fs::write(dir.path().join(&name), format!("v{idx}\n")).unwrap();
        stage::apply(&local, dir.path(), false, &[OsString::from(name)]).unwrap();
        commit::apply(&local, &format!("commit {idx}")).unwrap();
    }

    let store = git2_core::recovery::RecoveryStore::open(local.git_dir())
        .unwrap()
        .with_format(local.object_format());

    let guard = TraceCaptureGuard::start();
    let report = gc::apply_with_hook(
        &store,
        GcOptions {
            keep_last: Some(1),
            keep_days: None,
        },
        |_| Ok(()),
    )
    .unwrap();
    assert!(report.horizon.is_some());
    let events = guard.finish();
    assert!(events.iter().any(|e| matches!(
        e,
        TraceEvent::Gc {
            phase: "HorizonPublished",
            horizon_set: true,
            target_namespace: Some("current"),
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        TraceEvent::Gc {
            phase: "Idle",
            horizon_set: true,
            ..
        }
    )));

    // Lock trace: clean capture then foreign index.lock refusal.
    let lock_guard = TraceCaptureGuard::start();
    fs::write(dir.path().join("base.txt"), b"clean\n").unwrap();
    stage::apply(&local, dir.path(), false, &[OsString::from("base.txt")]).unwrap();
    fs::write(local.git_dir().join("index.lock"), b"").unwrap();
    let lock_err =
        stage::apply(&local, dir.path(), false, &[OsString::from("base.txt")]).unwrap_err();
    let _ = fs::remove_file(local.git_dir().join("index.lock"));
    assert!(lock_err.to_string().contains("lock"));
    let lock_events = lock_guard.finish();
    assert!(lock_events.iter().any(|e| matches!(
        e,
        TraceEvent::Lock {
            lock_owner: "Git2",
            ..
        }
    )));
    assert!(lock_events.iter().any(|e| matches!(
        e,
        TraceEvent::Lock {
            lock_owner: "Foreign",
            ..
        }
    )));
}
