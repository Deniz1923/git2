use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use bstr::BString;
use git2_core::commit::{self, CommitOptions};
use git2_core::gc::{self, CollectionFailpoint, Options as GcOptions};
use git2_core::history::{self, HistoryKind, HistoryStatus, MergeOptions, RebaseOptions};
use git2_core::migrate::{
    MigrateFailpoint, MigrateOptions, migrate_sidecar, migrate_sidecar_with_hook,
    rollback_migration,
};
use git2_core::object::{GitOid, ObjectFormat};
use git2_core::reftable_support::{
    CompactionFailpoint, LogRecord, LogValue, RefUpdate, RefValue, append_updates, compact_stack,
    compact_stack_with_hook, read_stack,
};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::sequencer;
use git2_core::stage;
use git2_core::trace::{
    GcHorizonTraceState, PackedCasGcTraceState, ProtocolHookEvent, ReftableStackTraceState,
    ReftableTraceTable, SequencerTraceState, SidecarMigrateTraceState, TraceCaptureGuard,
    TraceEvent, TxTraceState, format_gc_horizon_trace_tla, format_packed_cas_gc_trace_tla,
    format_pending_trace_tla, format_reftable_stack_trace_tla, format_sequencer_trace_tla,
    format_sidecar_migrate_trace_tla,
};
use git2_core::transaction::{self, Failpoint, RecoveryOutcome, RecoveryRepository};
use git2_core::verify;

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
    let last_delegated = events
        .iter()
        .rev()
        .find(|e| matches!(e, TraceEvent::Delegated { .. }));
    assert!(matches!(
        last_delegated,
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

fn export_trace_if_requested(filename: &str, contents: &str) {
    if let Ok(export_dir) = std::env::var("GIT2_EXPORT_TRACE_DIR") {
        let out_path = Path::new(&export_dir).join(filename);
        fs::write(out_path, contents).unwrap();
    }
}

fn pseudo_random_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push(state.to_le_bytes()[4]);
    }
    out
}

#[test]
#[allow(clippy::too_many_lines)]
fn gc_horizon_failpoint_and_trace_export() {
    let dir = adopted_repo();
    let local = LocalRepository::discover(dir.path()).unwrap();
    for idx in 1..=3 {
        let name = format!("f{idx}.txt");
        fs::write(dir.path().join(&name), format!("v{idx}\n")).unwrap();
        stage::apply(&local, dir.path(), false, &[OsString::from(name)]).unwrap();
        commit::apply(&local, &format!("commit {idx}")).unwrap();
    }
    let rec = RecoveryRepository::open(dir.path()).unwrap();
    let store = rec.store();
    // Pin an older view with a checkpoint tag so view-pinning is exercised during GC.
    let head_view = store.current_view().unwrap();
    store.write_tag("pinned", head_view, false).unwrap();

    let gc_opts = GcOptions {
        keep_last: Some(2),
        keep_days: None,
    };

    let guard = TraceCaptureGuard::start();
    let err = gc::apply_with_hook(store, gc_opts, |fp| {
        if fp == CollectionFailpoint::AfterDelete(0) {
            Err(git2_core::Error::Io(io::Error::other(
                "injected gc horizon crash",
            )))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(err.to_string().contains("injected gc horizon crash"));

    let report = gc::apply(store, gc_opts).unwrap();
    assert!(report.horizon.is_some());
    assert!(verify::verify(&rec).unwrap().is_ok());

    let events = guard.finish();
    let hooks: Vec<(&str, Option<&str>, bool)> = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Hook(ProtocolHookEvent::GcHorizonStep {
                event,
                namespace,
                horizon_set,
            }) => Some((*event, *namespace, *horizon_set)),
            _ => None,
        })
        .collect();
    assert!(hooks.iter().any(|(e, _, h)| *e == "publish_horizon" && *h));
    assert!(hooks.iter().any(|(e, _, _)| *e == "crash"));
    assert!(hooks.iter().any(|(e, _, _)| *e == "resume_from_horizon"));
    assert!(hooks.iter().any(|(e, _, _)| *e == "finish"));

    // Project real runtime GC hook sequence onto the finite GcHorizon TLA+ model.
    let mut cur = GcHorizonTraceState {
        event: "init",
        horizon: 0,
        gc_phase: "Idle",
        live_ops: vec![1, 2, 3, 4, 5],
        live_views: vec![1, 2, 3, 4, 5],
        live_cas: vec![1, 2, 3, 4, 5],
    };
    let mut trace = vec![cur.clone()];
    let mut unreach_ops = vec![5_usize, 1, 2];
    let mut unreach_views = vec![5_usize];
    let mut unreach_cas = vec![5_usize];

    for (ev, ns, _) in hooks {
        match ev {
            "publish_horizon" => {
                cur.horizon = 3;
                cur.gc_phase = "HorizonPublished";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "crash" => {
                if cur.gc_phase != "Idle" {
                    cur.gc_phase = "Idle";
                    cur.event = ev;
                    trace.push(cur.clone());
                }
            }
            "resume_from_horizon" => {
                if cur.gc_phase == "Idle" && cur.horizon != 0 {
                    cur.gc_phase = "DeletingOps";
                    cur.event = ev;
                    trace.push(cur.clone());
                }
            }
            "delete_record" => match ns {
                Some("operations") => {
                    if cur.gc_phase == "HorizonPublished" {
                        cur.gc_phase = "DeletingOps";
                        cur.event = "start_deleting_ops";
                        trace.push(cur.clone());
                    }
                    if let Some(op) = unreach_ops.pop() {
                        cur.live_ops.retain(|&x| x != op);
                        cur.event = "delete_op";
                        trace.push(cur.clone());
                    }
                }
                Some("views") => {
                    if cur.gc_phase == "HorizonPublished" {
                        cur.gc_phase = "DeletingOps";
                        cur.event = "start_deleting_ops";
                        trace.push(cur.clone());
                    }
                    while let Some(op) = unreach_ops.pop() {
                        cur.live_ops.retain(|&x| x != op);
                        cur.event = "delete_op";
                        trace.push(cur.clone());
                    }
                    if cur.gc_phase == "DeletingOps" {
                        cur.gc_phase = "DeletingViews";
                        cur.event = "start_deleting_views";
                        trace.push(cur.clone());
                    }
                    if let Some(v) = unreach_views.pop() {
                        cur.live_views.retain(|&x| x != v);
                        cur.event = "delete_view";
                        trace.push(cur.clone());
                    }
                }
                Some("cas") => {
                    if cur.gc_phase == "HorizonPublished" {
                        cur.gc_phase = "DeletingOps";
                        cur.event = "start_deleting_ops";
                        trace.push(cur.clone());
                    }
                    while let Some(op) = unreach_ops.pop() {
                        cur.live_ops.retain(|&x| x != op);
                        cur.event = "delete_op";
                        trace.push(cur.clone());
                    }
                    if cur.gc_phase == "DeletingOps" {
                        cur.gc_phase = "DeletingViews";
                        cur.event = "start_deleting_views";
                        trace.push(cur.clone());
                    }
                    while let Some(v) = unreach_views.pop() {
                        cur.live_views.retain(|&x| x != v);
                        cur.event = "delete_view";
                        trace.push(cur.clone());
                    }
                    if cur.gc_phase == "DeletingViews" {
                        cur.gc_phase = "DeletingCas";
                        cur.event = "start_deleting_cas";
                        trace.push(cur.clone());
                    }
                    if let Some(c) = unreach_cas.pop() {
                        cur.live_cas.retain(|&x| x != c);
                        cur.event = "delete_cas";
                        trace.push(cur.clone());
                    }
                }
                _ => {}
            },
            "finish" => {
                if cur.gc_phase == "HorizonPublished" {
                    cur.gc_phase = "DeletingOps";
                    cur.event = "start_deleting_ops";
                    trace.push(cur.clone());
                }
                while let Some(op) = unreach_ops.pop() {
                    cur.live_ops.retain(|&x| x != op);
                    cur.event = "delete_op";
                    trace.push(cur.clone());
                }
                if cur.gc_phase == "DeletingOps" {
                    cur.gc_phase = "DeletingViews";
                    cur.event = "start_deleting_views";
                    trace.push(cur.clone());
                }
                while let Some(v) = unreach_views.pop() {
                    cur.live_views.retain(|&x| x != v);
                    cur.event = "delete_view";
                    trace.push(cur.clone());
                }
                if cur.gc_phase == "DeletingViews" {
                    cur.gc_phase = "DeletingCas";
                    cur.event = "start_deleting_cas";
                    trace.push(cur.clone());
                }
                while let Some(c) = unreach_cas.pop() {
                    cur.live_cas.retain(|&x| x != c);
                    cur.event = "delete_cas";
                    trace.push(cur.clone());
                }
                if cur.gc_phase == "DeletingCas" {
                    cur.gc_phase = "Idle";
                    cur.event = "finish";
                    trace.push(cur.clone());
                }
            }
            _ => {}
        }
    }

    assert_eq!(trace.last().unwrap().gc_phase, "Idle");
    let tla = format_gc_horizon_trace_tla(&trace);
    assert!(tla.contains("MODULE GcHorizonTraceData"));
    export_trace_if_requested("GcHorizonTraceData.tla", &tla);
}

#[test]
#[allow(clippy::too_many_lines)]
fn sidecar_migrate_failpoint_rollback_and_trace_export() {
    let dir = adopted_repo();
    let local = LocalRepository::discover(dir.path()).unwrap();
    let mut payload = pseudo_random_bytes(0x51de_cafe, 128 * 1024);
    fs::write(dir.path().join("small.txt"), b"small loose\n").unwrap();
    fs::write(dir.path().join("big1.bin"), &payload).unwrap();
    stage::apply(
        &local,
        dir.path(),
        false,
        &[OsString::from("small.txt"), OsString::from("big1.bin")],
    )
    .unwrap();
    commit::apply(&local, "add small and big1").unwrap();

    payload[1024] ^= 0x55;
    fs::write(dir.path().join("big2.bin"), &payload).unwrap();
    stage::apply(&local, dir.path(), false, &[OsString::from("big2.bin")]).unwrap();
    commit::apply(&local, "add big2").unwrap();

    // Downgrade the fresh Format 5 store without packs/recipes back into clean Format 4.
    let git_dir = dir.path().join(".git");
    let sidecar = git_dir.join("git2");
    fs::remove_dir_all(sidecar.join("packs")).unwrap();
    fs::remove_dir_all(sidecar.join("recipes")).unwrap();
    fs::write(sidecar.join("format"), b"4\n").unwrap();
    fs::set_permissions(sidecar.join("format"), fs::Permissions::from_mode(0o600)).unwrap();

    let opts = MigrateOptions {
        dry_run: false,
        pack_existing: true,
    };

    let guard = TraceCaptureGuard::start();
    // Phase 1: migrate -> pack -> crash before format flip -> rollback back to clean Format 4.
    let err1 = migrate_sidecar_with_hook(&git_dir, opts, |fp| {
        if fp == MigrateFailpoint::AfterPackCas {
            Err(git2_core::Error::Io(io::Error::other(
                "injected after pack crash",
            )))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(err1.to_string().contains("injected after pack crash"));
    assert!(rollback_migration(&git_dir).unwrap());
    assert_eq!(fs::read(sidecar.join("format")).unwrap(), b"4\n");

    // Phase 2: migrate -> pack -> switch format to 5 -> crash -> resume -> cleanup loose -> finish.
    let err2 = migrate_sidecar_with_hook(&git_dir, opts, |fp| {
        if fp == MigrateFailpoint::AfterWriteFormat5 {
            Err(git2_core::Error::Io(io::Error::other(
                "injected after format5 crash",
            )))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(err2.to_string().contains("injected after format5 crash"));
    assert_eq!(fs::read(sidecar.join("format")).unwrap(), b"5\n");

    let outcome = migrate_sidecar(&git_dir, opts).unwrap();
    assert_eq!(outcome.to_format, 5);
    assert!(!outcome.already_migrated);
    let rec = RecoveryRepository::open(dir.path()).unwrap();
    assert!(verify::verify(&rec).unwrap().is_ok());

    let events = guard.finish();
    let hooks: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Hook(ProtocolHookEvent::SidecarMigrateStep { event, .. }) => Some(*event),
            _ => None,
        })
        .collect();
    assert!(hooks.contains(&"write_marker"));
    assert!(hooks.contains(&"create_dirs"));
    assert!(hooks.contains(&"pack_cas"));
    assert!(hooks.contains(&"rollback"));
    assert!(hooks.contains(&"switch_format5"));
    assert!(hooks.contains(&"resume_format5"));
    assert!(hooks.contains(&"cleanup_loose"));
    assert!(hooks.contains(&"finish"));

    let mut cur = SidecarMigrateTraceState {
        event: "init",
        format_marker: "4",
        migrate_marker: "None",
        dirs_ready: false,
        loose_cas: vec![1, 2, 3],
        packed_recipes: Vec::new(),
        phase: "Idle4",
    };
    let mut trace = vec![cur.clone()];
    let mut loose_to_clean = vec![2_usize, 3];

    for ev in hooks {
        match ev {
            "write_marker" => {
                cur.migrate_marker = "Active";
                cur.phase = "MarkerWritten";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "create_dirs" => {
                cur.dirs_ready = true;
                cur.phase = "DirsCreated";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "pack_cas" => {
                cur.packed_recipes = vec![2, 3];
                cur.phase = "Packed";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "rollback" => {
                cur.dirs_ready = false;
                cur.packed_recipes.clear();
                cur.migrate_marker = "None";
                cur.phase = "Idle4";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "switch_format5" => {
                cur.format_marker = "5";
                cur.phase = "Format5";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "crash" | "resume_format5" | "resume_format4" => {
                cur.event = ev;
                trace.push(cur.clone());
            }
            "cleanup_loose" => {
                if let Some(id) = loose_to_clean.pop() {
                    cur.loose_cas.retain(|&x| x != id);
                    cur.event = ev;
                    trace.push(cur.clone());
                }
            }
            "finish" => {
                while let Some(id) = loose_to_clean.pop() {
                    cur.loose_cas.retain(|&x| x != id);
                    cur.event = "cleanup_loose";
                    trace.push(cur.clone());
                }
                cur.migrate_marker = "None";
                cur.phase = "CleanedUp";
                cur.event = ev;
                trace.push(cur.clone());
            }
            _ => {}
        }
    }

    assert_eq!(trace.last().unwrap().phase, "CleanedUp");
    let tla = format_sidecar_migrate_trace_tla(&trace);
    assert!(tla.contains("MODULE SidecarMigrateTraceData"));
    export_trace_if_requested("SidecarMigrateTraceData.tla", &tla);
}

#[test]
#[allow(clippy::too_many_lines)]
fn packed_cas_gc_failpoint_and_trace_export() {
    let dir = adopted_repo();
    let local = LocalRepository::discover(dir.path()).unwrap();
    let mut payload = pseudo_random_bytes(0xface_b00c, 512 * 1024);
    fs::write(dir.path().join("big.bin"), &payload).unwrap();
    stage::apply(&local, dir.path(), false, &[OsString::from("big.bin")]).unwrap();
    commit::apply(&local, "v1").unwrap();

    // Mutate only a tiny region so FastCDC shares chunks between v1 and v2.
    payload[1024] ^= 0x33;
    fs::write(dir.path().join("big.bin"), &payload).unwrap();
    stage::apply(&local, dir.path(), false, &[OsString::from("big.bin")]).unwrap();
    commit::apply(&local, "v2").unwrap();

    payload[2048] ^= 0x77;
    fs::write(dir.path().join("big.bin"), &payload).unwrap();
    stage::apply(&local, dir.path(), false, &[OsString::from("big.bin")]).unwrap();
    commit::apply(&local, "v3").unwrap();

    let rec = RecoveryRepository::open(dir.path()).unwrap();
    let store = rec.store();
    let packed = store.pack_loose_cas(64 * 1024).unwrap();
    assert!(packed.records_packed >= 3);

    let gc_opts = GcOptions {
        keep_last: Some(1),
        keep_days: None,
    };

    let guard = TraceCaptureGuard::start();
    let err = gc::apply_packed_with_hook(store, gc_opts, false, |fp| {
        if fp == CollectionFailpoint::AfterNewPackWritten {
            Err(git2_core::Error::Io(io::Error::other(
                "injected packed gc crash",
            )))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(err.to_string().contains("injected packed gc crash"));
    assert!(verify::verify(&rec).unwrap().is_ok());

    let report = gc::apply_packed(store, gc_opts, true).unwrap();
    assert_eq!(report.after.pack_count, 1);
    assert!(verify::verify(&rec).unwrap().is_ok());

    let events = guard.finish();
    let hooks: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Hook(ProtocolHookEvent::PackedCasGcStep { event, .. }) => Some(*event),
            _ => None,
        })
        .collect();
    assert!(hooks.contains(&"publish_horizon"));
    assert!(hooks.contains(&"write_compacted_pack"));
    assert!(hooks.contains(&"crash"));
    assert!(hooks.contains(&"delete_recipe"));
    assert!(hooks.contains(&"remove_old_pack"));
    assert!(hooks.contains(&"finish"));

    let mut cur = PackedCasGcTraceState {
        event: "init",
        gc_phase: "Idle",
        live_recipes: vec!["R1", "R2", "R3"],
        has_p1: true,
        has_p2: true,
        has_p_new: false,
    };
    let mut trace = vec![cur.clone()];
    for ev in hooks {
        match ev {
            "publish_horizon" if cur.gc_phase == "Idle" => {
                cur.gc_phase = "HorizonPublished";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "write_compacted_pack" if !cur.has_p_new => {
                cur.has_p_new = true;
                cur.gc_phase = "NewPackWritten";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "crash" if cur.gc_phase != "Idle" => {
                cur.gc_phase = "HorizonPublished";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "delete_recipe" if cur.live_recipes.contains(&"R1") => {
                cur.live_recipes.retain(|&r| r != "R1");
                cur.gc_phase = "DeletingRecipes";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "remove_old_pack" if cur.has_p1 => {
                cur.has_p1 = false;
                cur.gc_phase = "OldPacksRemoved";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "finish" if cur.gc_phase != "Idle" => {
                cur.gc_phase = "Idle";
                cur.event = ev;
                trace.push(cur.clone());
            }
            _ => {}
        }
    }

    assert_eq!(trace.last().unwrap().gc_phase, "Idle");
    assert!(!trace.last().unwrap().has_p1);
    assert!(trace.last().unwrap().has_p_new);
    let tla = format_packed_cas_gc_trace_tla(&trace);
    assert!(tla.contains("MODULE PackedCasGcTraceData"));
    export_trace_if_requested("PackedCasGcTraceData.tla", &tla);
}

#[test]
#[allow(clippy::too_many_lines)]
fn reftable_stack_compaction_failpoint_and_trace_export() {
    let dir = tempfile::tempdir().unwrap();
    let common = dir.path();
    fs::create_dir_all(common.join("reftable")).unwrap();
    fs::write(common.join("reftable/tables.list"), b"").unwrap();

    let oid1 = GitOid::from_hex_for(
        b"1111111111111111111111111111111111111111",
        ObjectFormat::Sha1,
    )
    .unwrap();
    let oid2 = GitOid::from_hex_for(
        b"2222222222222222222222222222222222222222",
        ObjectFormat::Sha1,
    )
    .unwrap();

    let guard = TraceCaptureGuard::start();
    // Append table 1 (refs/heads/a = v1).
    append_updates(
        common,
        ObjectFormat::Sha1,
        &[RefUpdate {
            name: BString::from("refs/heads/a"),
            value: Some(RefValue::Oid {
                oid: oid1,
                peeled: None,
            }),
        }],
        &[],
    )
    .unwrap();

    // Append table 2 (refs/heads/b = v2 + log l1).
    append_updates(
        common,
        ObjectFormat::Sha1,
        &[RefUpdate {
            name: BString::from("refs/heads/b"),
            value: Some(RefValue::Oid {
                oid: oid2,
                peeled: None,
            }),
        }],
        &[LogRecord {
            refname: BString::from("refs/heads/b"),
            update_index: 0,
            value: LogValue::Update {
                old_oid: GitOid::from_bytes([0_u8; 20]),
                new_oid: oid2,
                name: BString::from("Trace Test"),
                email: BString::from("trace@example.invalid"),
                time: 1_700_000_000,
                tz_offset: 0,
                message: BString::from("create b"),
            },
        }],
    )
    .unwrap();

    let before_compact = read_stack(common).unwrap();
    assert_eq!(before_compact.tables.len(), 2);

    // Inject compaction failpoint after table publish, before tables.list rename.
    let err = compact_stack_with_hook(common, |fp| {
        assert_eq!(fp, CompactionFailpoint::AfterTablePublish);
        Err(git2_core::Error::Io(io::Error::other(
            "injected reftable compact crash",
        )))
    })
    .unwrap_err();
    assert!(err.to_string().contains("injected reftable compact crash"));
    assert_eq!(read_stack(common).unwrap(), before_compact);

    // Retry compaction -> merges 2 tables into 1 with identical logical refs & logs.
    assert!(compact_stack(common).unwrap());
    let after_compact = read_stack(common).unwrap();
    assert_eq!(after_compact.tables.len(), 1);
    assert_eq!(after_compact.refs, before_compact.refs);
    assert_eq!(after_compact.logs, before_compact.logs);

    let events = guard.finish();
    let hooks: Vec<(&str, usize)> = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Hook(ProtocolHookEvent::ReftableStep { event, table_count }) => {
                Some((*event, *table_count))
            }
            _ => None,
        })
        .collect();
    assert!(hooks.iter().any(|(e, _)| *e == "rename_list"));
    assert!(hooks.iter().any(|(e, _)| *e == "compact_crash"));
    assert!(hooks.iter().any(|(e, c)| *e == "compact_done" && *c == 1));

    let t_a = ReftableTraceTable {
        ref_a: "v1",
        ref_b: "absent",
        has_l1: false,
    };
    let t_b = ReftableTraceTable {
        ref_a: "absent",
        ref_b: "v2",
        has_l1: true,
    };
    let t_merged = ReftableTraceTable {
        ref_a: "v1",
        ref_b: "v2",
        has_l1: true,
    };

    let mut cur = ReftableStackTraceState {
        event: "init",
        stack: Vec::new(),
        logical_a: "none",
        logical_b: "none",
        logical_l1: false,
        state: "Idle",
        pending: ReftableTraceTable::EMPTY,
    };
    let mut trace = vec![cur.clone()];
    let mut appends = 0_usize;

    for (ev, _) in hooks {
        match ev {
            "rename_list" => {
                appends += 1;
                if appends == 1 {
                    cur.stack.push(t_a);
                    cur.logical_a = "v1";
                    cur.event = "git_append_a";
                    trace.push(cur.clone());
                } else if appends == 2 {
                    cur.stack.push(t_b);
                    cur.logical_b = "v2";
                    cur.logical_l1 = true;
                    cur.event = "git_append_b";
                    trace.push(cur.clone());
                }
            }
            "compact_crash" => {
                // Unlisted compacted table does not alter logical state or committed stack.
                cur.event = ev;
                trace.push(cur.clone());
            }
            "compact_done" => {
                cur.stack = vec![t_merged];
                cur.event = ev;
                trace.push(cur.clone());
            }
            _ => {}
        }
    }
    // ResumeDone confirms logical state reached target.
    cur.state = "Done";
    cur.event = "resume_done";
    trace.push(cur);

    assert_eq!(trace.last().unwrap().state, "Done");
    assert_eq!(trace.last().unwrap().stack.len(), 1);
    let tla = format_reftable_stack_trace_tla(&trace);
    assert!(tla.contains("MODULE ReftableStackTraceData"));
    export_trace_if_requested("ReftableStackTraceData.tla", &tla);
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_merge_sequencer_conflict_and_trace_export() {
    let dir = adopted_repo();
    // Create an rr-cache sentinel so we verify rr_cache_intact across the whole sequencer lifecycle.
    let rr_sentinel = dir.path().join(".git/rr-cache/sentinel/preimage");
    fs::create_dir_all(rr_sentinel.parent().unwrap()).unwrap();
    fs::write(&rr_sentinel, b"keep-me\n").unwrap();

    // Branch `topic` with 3 commits: step 1 clean, step 2 conflicts with main, step 3 clean.
    git(dir.path(), &["checkout", "--quiet", "-b", "topic"]);
    fs::write(dir.path().join("clean1.txt"), b"c1\n").unwrap();
    git(dir.path(), &["add", "clean1.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "topic clean 1"]);
    git(dir.path(), &["branch", "mid"]);

    fs::write(dir.path().join("base.txt"), b"topic conflict line\n").unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-am", "topic conflict 2"],
    );

    fs::write(dir.path().join("clean3.txt"), b"c3\n").unwrap();
    git(dir.path(), &["add", "clean3.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "topic clean 3"]);

    // Advance `main` with a conflicting edit to `base.txt`.
    git(dir.path(), &["checkout", "--quiet", "main"]);
    fs::write(dir.path().join("base.txt"), b"main conflict line\n").unwrap();
    git(dir.path(), &["commit", "--quiet", "-am", "main change"]);

    git(dir.path(), &["checkout", "--quiet", "topic"]);
    let mid_before = git(dir.path(), &["rev-parse", "mid"]).trim().to_owned();

    let local = LocalRepository::discover(dir.path()).unwrap();
    let guard = TraceCaptureGuard::start();

    let opts = RebaseOptions {
        upstream: Some("main".to_owned()),
        onto: None,
        branch: None,
        root: false,
        interactive: false,
        autosquash: false,
        update_refs: true,
        exec: Vec::new(),
        rebase_merges: None,
        quiet: true,
    };
    let paused = history::rebase(&local, &opts).unwrap();
    assert_eq!(paused.status, HistoryStatus::Stopped);

    // Resolve the conflict using native conflict-add, then continue to completion.
    fs::write(dir.path().join("base.txt"), b"resolved both\n").unwrap();
    let rec = RecoveryRepository::open(dir.path()).unwrap();
    let _ = sequencer::conflict_add_with_hook(
        &rec,
        dir.path(),
        false,
        &[OsString::from("base.txt")],
        |_| Ok(()),
    )
    .unwrap();
    let done = history::continue_operation_quiet(&rec, HistoryKind::Rebase, true).unwrap();
    assert_eq!(done.status, HistoryStatus::Applied);
    assert!(done.operation_id.is_some());

    let mid_after = git(dir.path(), &["rev-parse", "mid"]).trim().to_owned();
    assert_ne!(mid_before, mid_after, "--update-refs must publish `mid`");
    assert_eq!(fs::read(&rr_sentinel).unwrap(), b"keep-me\n");

    let events = guard.finish();
    let hooks: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            TraceEvent::Hook(ProtocolHookEvent::SequencerStep { event, .. }) => Some(*event),
            _ => None,
        })
        .collect();
    assert!(hooks.contains(&"start"));
    assert!(hooks.contains(&"step_clean"));
    assert!(hooks.contains(&"pause_conflict"));
    assert!(hooks.contains(&"resolve_conflict"));
    assert!(hooks.contains(&"continue"));
    assert!(hooks.contains(&"commit"));

    let mut cur = SequencerTraceState {
        event: "init",
        state: "Idle",
        pending_present: false,
        before_durable: true,
        conflict_present: false,
        repo_view: "Before",
        refs_published: false,
        rr_cache_intact: true,
        ops_appended: 0,
        steps_remaining: 3,
    };
    let mut trace = vec![cur.clone()];

    for ev in hooks {
        match ev {
            "start" if cur.state == "Idle" => {
                cur.state = "Running";
                cur.pending_present = true;
                cur.event = ev;
                trace.push(cur.clone());
            }
            "step_clean" if cur.state == "Running" && cur.steps_remaining > 1 => {
                cur.repo_view = "Partial";
                cur.steps_remaining -= 1;
                cur.event = ev;
                trace.push(cur.clone());
            }
            "pause_conflict" if cur.state == "Running" => {
                cur.state = "PausedConflict";
                cur.repo_view = "Partial";
                cur.conflict_present = true;
                cur.event = ev;
                trace.push(cur.clone());
            }
            "resolve_conflict" if cur.state == "PausedConflict" && cur.conflict_present => {
                cur.conflict_present = false;
                cur.event = ev;
                trace.push(cur.clone());
            }
            "continue" if cur.state == "PausedConflict" && !cur.conflict_present => {
                cur.state = "Running";
                cur.event = ev;
                trace.push(cur.clone());
            }
            "commit" if cur.state == "Running" => {
                while cur.steps_remaining > 1 {
                    cur.repo_view = "Partial";
                    cur.steps_remaining -= 1;
                    cur.event = "step_clean";
                    trace.push(cur.clone());
                }
                cur.state = "Committed";
                cur.repo_view = "After";
                cur.refs_published = true;
                cur.pending_present = false;
                cur.steps_remaining = 0;
                cur.ops_appended += 1;
                cur.event = ev;
                trace.push(cur.clone());
            }
            _ => {}
        }
    }

    assert_eq!(trace.last().unwrap().state, "Committed");
    assert!(trace.last().unwrap().refs_published);
    assert!(trace.last().unwrap().rr_cache_intact);
    assert_eq!(trace.last().unwrap().ops_appended, 1);
    let tla = format_sequencer_trace_tla(&trace);
    assert!(tla.contains("MODULE NativeMergeSequencerTraceData"));
    export_trace_if_requested("NativeMergeSequencerTraceData.tla", &tla);
}
