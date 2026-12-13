# TLA+ Formal Protocol Specifications & Trace Validation

`spec/tla/` models `git2`'s ten safety-critical protocols plus six end-to-end runtime trace validators:

| Spec | Protocol & invariants | Rust implementation |
| --- | --- | --- |
| `PendingTransaction.tla` | 4-phase pending journal (`Prepared -> Applying -> Finalizing -> Committed`), crash recovery, rollback, pre-view durability | `crates/git2-kernel/src/journal_fsm.rs`, `crates/git2-core/src/transaction.rs` |
| `DelegatedHistory.tla` | `pending/delegated` merge/rebase/cherry-pick/revert lifecycle, multi-continue preservation of `before_view`, atomic abort/rollback | `crates/git2-core/src/transaction/delegated.rs`, `history.rs` |
| `GcHorizon.tla` | Reachability-verified GC & `.git/git2/horizon` (including `HEAD` chain, pending roots, and `.git/git2/tags/*` roots), crash-safe deletion order | `crates/git2-kernel/src/gc_graph.rs`, `crates/git2-core/src/gc.rs` |
| `LockConcurrency.tla` | Staged-inode `(st_dev, st_ino)` lock attribution, optimistic capture retries, foreign lock safety | `crates/git2-core/src/consistency.rs`, `transaction.rs` |
| `ReftableStack.tla` | Reftable `tables.list.lock` append, geometric compaction, atomic rollback, linked-worktree isolation | `crates/git2-core/src/reftable.rs` |
| `SparseTreeRetention.tla` | Sparse index `sdir` tree boundary retention, cone-mode collapse/expand preservation | `crates/git2-core/src/retention.rs`, `sparse.rs` |
| `ShallowRetention.tla` | Shallow graft-bounded Git object retention and transactional `<common_dir>/shallow` writes | `crates/git2-core/src/shallow.rs`, `retention.rs` |
| `SidecarMigrate.tla` | Crash-recoverable Format 4 -> Format 5 sidecar migration (`pending/migrate`), preserving loose CAS until `format` flips to `5\n` | `crates/git2-core/src/migrate.rs` |
| `PackedCasGc.tla` | Reachability-safe packed CAS GC across loose `cas/`, `recipes/`, and `.g2p`/`.g2i` packs without dangling recipe chunks | `crates/git2-kernel/src/gc_graph.rs`, `crates/git2-core/src/recovery/pack.rs`, `gc.rs` |
| `NativeMergeSequencer.tla` | Multi-step native ORT merge/rebase/cherry-pick/revert sequencer pauses (`Conflict`, `Edit`, `Break`, `ExecFailed`), atomic `--update-refs`, and `.git/rr-cache/` preservation | `crates/git2-kernel/src/journal_fsm.rs`, `crates/git2-core/src/sequencer.rs`, `rebase.rs` |
| `PendingTransactionTrace.tla` | Validates real failpoint execution traces from `protocol_traces.rs` against `PendingTransaction!Init` and `PendingTransaction!Next` | `crates/git2-core/src/trace.rs` |
| `GcHorizonTrace.tla` | Validates real GC horizon + failpoint recovery traces against `GcHorizon!Init` and `GcHorizon!Next` | `crates/git2-core/src/trace.rs`, `gc.rs` |
| `SidecarMigrateTrace.tla` | Validates real Format `4 -> 5` failpoint, rollback, and resume traces against `SidecarMigrate!Init` and `SidecarMigrate!Next` | `crates/git2-core/src/trace.rs`, `migrate.rs` |
| `PackedCasGcTrace.tla` | Validates real Format 5 packed CAS compaction + `AfterNewPackWritten` failpoint traces against `PackedCasGc!Init` and `PackedCasGc!Next` | `crates/git2-core/src/trace.rs`, `gc.rs` |
| `ReftableStackTrace.tla` | Validates real reftable append + `AfterTablePublish` compaction failpoint/recovery traces against `ReftableStack!Init` and `ReftableStack!Next` | `crates/git2-core/src/trace.rs`, `reftable.rs` |
| `NativeMergeSequencerTrace.tla` | Validates real native multi-step conflict rebase + `--update-refs` + `rr-cache` traces against `NativeMergeSequencer!Init` and `NativeMergeSequencer!Next` | `crates/git2-core/src/trace.rs`, `delegate.rs`, `rebase.rs`, `sequencer.rs` |

Run all 10 specifications and all 6 runtime trace validators locally with Java 21 + pinned `tla2tools.jar`:

```sh
TLA2TOOLS_JAR=/tmp/tla2tools.jar bash scripts/verify-tla.sh
```
