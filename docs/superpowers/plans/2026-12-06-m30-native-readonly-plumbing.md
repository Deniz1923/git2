# Milestone 30 — Native Local Read-Only Plumbing & Inspection Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` (recommended) or `superpowers:executing-plans` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace every local delegated read-only plumbing command from M25 (`config` reads, `rev-parse`, `reflog`, `grep`, `blame`, `describe`, `check-ignore`, `merge-base`, `ls-files`, `shortlog`, `fsck`, `archive`) plus `range-diff` with native Rust in `git2-core`, so all 13 local inspection/plumbing commands pass the existing M25 differential test suite with `PATH=""` (zero installed `git` binary).

**Architecture:** Retire `crates/git2-core/src/plumbing.rs`'s `run_git_passthrough` for every local read-only command, routing `PlumbingCommand` dispatch to focused native submodules under `crates/git2-core/src/plumbing/` (leaving only `PlumbingCommand::LsRemote` delegated to network `git`, and keeping `config` write flags temporarily delegated until M31 Task 1). Reuse existing `git2-core` building blocks (`refs.rs`, `pathspec.rs`, `reftable.rs`, `reflog.rs`, `sparse.rs`, `diff.rs`, `log.rs`, `store.rs`, `color.rs`) plus `gix` crates already in `Cargo.lock` (`gix-config`, `gix-ignore`, `gix-attributes`, `gix-object`, `gix-pack`, `gix-imara-diff`). Every command preserves exact M25 refusal rules (e.g., `reflog expire/delete/drop`, `fsck --lost-found`, `archive --remote/--exec`), byte-safe Unix path handling, `-z` NUL output, SHA-1 + SHA-256, linked worktrees, reftable, and sparse indexes.

**Tech Stack:** Rust `1.98.0` (edition `2024`, `unsafe_code = "forbid"`), `gix 0.84.0`, `regex`, `flate2`, `bstr`, `rustix`.

**Spec:** [docs/roadmap.md](../../roadmap.md#L380-L389), [Master Plan](2026-12-06-m27-m35-master-plan.md) (ADR D051).

## Global Constraints

- **Zero-`git` verification:** Every command replaced in M30 MUST pass all existing M25 differential tests (`crates/git2-cli/tests/integration/plumbing_cli.rs`, `range_diff_cli.rs`) AND new `PATH=""` offline tests with no `git` binary reachable.
- **No sidecar creation:** Read-only plumbing commands MUST NEVER create `.git/git2/` or acquire `.git/git2/lock` (preserving D040).
- **Exact refusal parity:** Retain every M25 refusal (`reflog expire|delete|drop|write`, `fsck --lost-found`, `archive --remote|--exec`, `ls-remote --upload-pack`/`ext::`, plus abbreviated spellings of refused flags).
- **Byte-safe output & exit codes:** Match Git exit codes exactly (`grep`: `0` match / `1` no match / `>1` error; `check-ignore`: `0` ignored / `1` not ignored; `merge-base --is-ancestor`: `0` ancestor / `1` not ancestor; `reflog exists`: `0` exists / `1` missing).
- **Works across all supported repo formats:** SHA-1, SHA-256, linked worktrees, reftable, sparse indexes, shallow clones (M27), and Format 5 sidecars (M28).

## Review Focus

1. **Binary files and non-UTF-8 lines in `grep`, `blame`, and `range-diff`:** `regex::bytes::Regex` (not UTF-8 `regex::Regex`) must be used for `grep`, binary detection (`NUL` in first 8000 bytes or `-diff` attribute) must match Git's `Binary file ... matches` behavior, and `blame` must preserve raw non-UTF-8 file bytes. Pinned in Tasks 3 & 4.
2. **Merge-base octopus / criss-cross merges (`--all`, `--octopus`, `--fork-point`, `--independent`, `--is-ancestor`):** Naive BFS breaks on skewed commit timestamps; must use paint-based lowest-common-ancestor traversal matching Git's `paint_down_to_common`. Pinned in Task 2.
3. **`check-ignore` rule precedence & negative rules (`!pattern`):** Must evaluate `.gitignore` hierarchy, `.git/info/exclude`, `core.excludesFile`, and report exact `source:linenum:pattern\tpathname` for `-v` / `--verbose`, including `--non-matching` (`-n`). Pinned in Task 2.
4. **Deterministic `archive` (tar / tar.gz / zip) headers matching Git:** PAX extended headers (`pax_global_header` commit OID comment, long paths > 100 bytes), commit timestamp as mtime, `export-ignore` / `export-subst` attributes, symlinks, executable bits, and `--prefix`. Pinned in Task 5.
5. **`fsck` over packed + loose + reftable + shallow + sparse repos without false positives:** Must verify object hashes, tree entry sorting & modes, commit header syntax, tag syntax, ref/reftable targets, index checksum & entries, and dangling/missing connectivity—while honoring `.git/shallow` grafts (M27) so shallow clones don't report false missing-parent errors. Pinned in Task 5.

---

## File Structure

- Modify: `crates/git2-core/src/plumbing.rs` — dispatcher routing local read-only commands to `plumbing::*` submodules (`Config` read vs M31 write split; `LsRemote` stays network-delegated).
- Create: `crates/git2-core/src/plumbing/config_read.rs` — native `config` read queries (`--get`, `--get-all`, `--get-regexp`, `--list`, `--show-origin`, `--show-scope`, `--type=bool|int|path|color`, `-z`, `--local|--global|--system|--file`, honoring `-c` overrides).
- Create: `crates/git2-core/src/plumbing/rev_parse.rs` — native `rev-parse` (`--verify`, `--short[=N]`, `--abbrev-ref`, `--symbolic`, `--symbolic-full-name`, `--show-toplevel`, `--show-prefix`, `--show-cdup`, `--git-dir`, `--git-common-dir`, `--absolute-git-dir`, `--is-inside-work-tree`, `--is-bare-repository`, `--is-shallow-repository`, `--show-object-format`, `--show-ref-format`, `--git-path <p>`, `-q`, revision ranges).
- Create: `crates/git2-core/src/plumbing/reflog_read.rs` — native `reflog [show]`, `reflog list`, `reflog exists` (reusing `reflog.rs` + `reftable.rs` + `log.rs` `-g` machinery).
- Create: `crates/git2-core/src/plumbing/merge_base.rs` — native `merge-base` (`--all`, `--is-ancestor`, `--independent`, `--octopus`, `--fork-point`).
- Create: `crates/git2-core/src/plumbing/describe.rs` — native `describe` (`--tags`, `--all`, `--long`, `--abbrev=N`, `--always`, `--dirty[=<mark>]`, `--exact-match`, `--match <glob>`, `--exclude <glob>`, `--first-parent`, `--contains`).
- Create: `crates/git2-core/src/plumbing/check_ignore.rs` — native `check-ignore` (`-v`, `-n`, `-q`, `--no-index`, `--stdin`, `-z`).
- Create: `crates/git2-core/src/plumbing/ls_files.rs` — native `ls-files` (`-c/--cached`, `-d/--deleted`, `-m/--modified`, `-o/--others`, `-i/--ignored`, `-u/--unmerged`, `-s/--stage`, `--exclude-standard`, `--exclude=<pat>`, `-z`, `--error-unmatch`, `--full-name`, `--abbrev`, `--format`, `--sparse`).
- Create: `crates/git2-core/src/plumbing/grep.rs` — native byte-safe `grep` (`-E`, `-F`, `-P` or clear refusal if unsupported, `-i`, `-w`, `-v`, `-n`, `-c`, `-l`, `-L`, `-h`, `-H`, `-q`, `-o`, `-A/-B/-C`, `-e`, `--and`/`--or`/`--not`, `--cached`, `--untracked`, `--no-index`, `<tree-ish>...`, `-- <pathspec>...`, `-z`, `--color`).
- Create: `crates/git2-core/src/plumbing/blame.rs` — native line-history attribution (`-L <start>,<end>`, `-p`/`--porcelain`, `--line-porcelain`, `-e`/`--show-email`, `-n`, `-s`, `-w`, `-M`, `-C`, `--first-parent`, `--reverse`, `<rev> -- <path>`, reusing `gix-imara-diff` + `BoundedCache`).
- Create: `crates/git2-core/src/plumbing/shortlog.rs` — native `shortlog` (`-s/--summary`, `-n/--numbered`, `-e/--email`, `-c/--committer`, `-w`, `--group=author|committer|trailer:<key>`, revision ranges + pathspecs reusing `log.rs`).
- Create: `crates/git2-core/src/plumbing/fsck.rs` — native `.git/` object/ref/index/reftable/shallow verifier (`--full`, `--strict`, `--connectivity-only`, `--dangling`, `--no-dangling`, `--name-objects`, `--unreachable`, `--root`, `--tags`, `--cache`).
- Create: `crates/git2-core/src/plumbing/archive.rs` — native `tar`, `tar.gz`/`tgz`, and `zip` archive emitter (`--format`, `-o/--output`, `--prefix`, `-0..-9`, `<tree-ish>`, `[<path>...]`, `export-ignore`/`export-subst`, `--list`).
- Modify: `crates/git2-core/src/range_diff.rs` — replace delegated `git range-diff` with native patch-pair cost matrix + Hungarian/LAPJV minimum-cost matching + diff-of-diffs renderer (`--creation-factor`, `--no-dual-color`, `--color`, `--op <op-id>`).
- Test: `crates/git2-core/tests/integration/plumbing_native.rs`, `crates/git2-cli/tests/integration/plumbing_cli.rs`, `range_diff_cli.rs`, `release_readiness.rs` (`PATH=""` expansion).

---

### Task 1: Native `config` (Reads), `rev-parse`, and `reflog` (Read/List/Exists)

**Files:**
- Create: `crates/git2-core/src/plumbing/config_read.rs`, `rev_parse.rs`, `reflog_read.rs`
- Modify: `crates/git2-core/src/plumbing.rs`
- Test: `crates/git2-core/tests/integration/plumbing_native.rs`, `crates/git2-core/tests/integration/main.rs`

**Interfaces:**
- Consumes: `context::global_config_overrides`, `refs::resolve_revision_oid`, `reftable`, `reflog`
- Produces:
  - `plumbing::config_read::run(cwd: &Path, args: &[OsString]) -> Result<i32>` (only read flags; write flags like `--unset`, `--add`, `--replace-all`, `<key> <value>` still route to delegated fallback until M31 Task 1)
  - `plumbing::rev_parse::run(cwd: &Path, args: &[OsString]) -> Result<i32>`
  - `plumbing::reflog_read::run(cwd: &Path, args: &[OsString]) -> Result<i32>`

- [ ] **Step 1: Write failing differential & `PATH=""` tests for `config` reads, `rev-parse`, and `reflog`**
Compare byte-for-byte stdout, stderr category, and exit code against `git` across:
- `config --get`, `--get-all`, `--get-regexp`, `--list`, `--show-scope`, `--type=bool|int`, `-z`, `-c foo.bar=baz`
- `rev-parse HEAD`, `--short=7`, `--verify`, `--abbrev-ref HEAD`, `--show-toplevel`, `--git-dir`, `--git-common-dir`, `--show-prefix`, `--is-inside-work-tree`, `--is-shallow-repository`, `--show-object-format`, `--show-ref-format`, `--git-path objects` (in main + linked worktrees, SHA-1 + SHA-256, files + reftable)
- `reflog`, `reflog show main`, `reflog list`, `reflog exists HEAD` (files + reftable), plus refusal of `reflog expire`/`delete`/`drop`

- [ ] **Step 2: Run tests to verify failure under `PATH=""`**
Run: `cargo test -p git2-core --test integration plumbing_native::config_revparse_reflog`
Expected: FAIL.

- [ ] **Step 3: Implement `config_read.rs`, `rev_parse.rs`, and `reflog_read.rs`**
Use `gix::config::File` with explicit scope tracking (`System`, `Global`, `Local`, `Worktree`, `Command`) to match `--show-scope` and `--show-origin`. Reuse `refs.rs` for revision parsing and `log.rs`'s existing `-g` reflog walker for `reflog show`.

- [ ] **Step 4: Run unit + CLI plumbing tests under `PATH=""`**
Run: `cargo test -p git2-core --test integration plumbing_native:: && cargo test -p git2-cli --test integration plumbing_cli::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/plumbing.rs crates/git2-core/src/plumbing/ crates/git2-core/tests/integration/
git commit -m "feat(m30): implement native config reads, rev-parse, and reflog read plumbing"
```

---

### Task 2: Native `merge-base`, `describe`, `check-ignore`, and `ls-files`

**Files:**
- Create: `crates/git2-core/src/plumbing/merge_base.rs`, `describe.rs`, `check_ignore.rs`, `ls_files.rs`
- Modify: `crates/git2-core/src/plumbing.rs`
- Test: `crates/git2-core/tests/integration/plumbing_native.rs`

**Interfaces:**
- Produces:
  - `pub(crate) fn merge_bases(objects: &mut BoundedReader, commits: &[GitOid]) -> Result<Vec<GitOid>>` (reused directly by M32's native three-way merge engine!)
  - `pub(crate) fn is_ancestor(objects: &mut BoundedReader, ancestor: GitOid, descendant: GitOid) -> Result<bool>`
  - `plumbing::{merge_base, describe, check_ignore, ls_files}::run(cwd: &Path, args: &[OsString]) -> Result<i32>`

- [ ] **Step 1: Write failing differential & `PATH=""` tests for all four commands**
Cover:
- `merge-base`: linear, diamond, criss-cross (`--all` returns both bases), `--octopus`, `--is-ancestor`, `--independent`, `--fork-point` (consulting reflog)
- `describe`: annotated tag, `--tags` lightweight tag, exact match, `<tag>-<N>-g<abbrev>`, `--long`, `--always`, `--dirty`, `--match`/`--exclude`, `--first-parent`
- `check-ignore`: nested `.gitignore`, negated `!rule`, `-v`, `-n`, `--stdin`, `-z`, exit `0`/`1`
- `ls-files`: `-c`, `-s` (multi-stage conflicts + gitlinks), `-m`, `-d`, `-o --exclude-standard`, `-i`, `-u`, `-z`, `--sparse` on cone-mode sparse index, non-UTF-8 paths

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration plumbing_native::graph_and_index`
Expected: FAIL.

- [ ] **Step 3: Implement `merge_base.rs`, `describe.rs`, `check_ignore.rs`, and `ls_files.rs`**
Use priority-queue commit-date painting (`paint_down_to_common`) in `merge_base.rs` and `describe.rs` (handling shallow grafts cleanly). Reuse `sparse::expand_index` for `ls-files` (with `--sparse` showing `sdir` entries verbatim).

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration plumbing_native:: && cargo test -p git2-cli --test integration plumbing_cli::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/plumbing/ crates/git2-core/src/plumbing.rs crates/git2-core/tests/integration/
git commit -m "feat(m30): implement native merge-base, describe, check-ignore, and ls-files"
```

---

### Task 3: Native Byte-Safe `grep` and `shortlog`

**Files:**
- Create: `crates/git2-core/src/plumbing/grep.rs`, `shortlog.rs`
- Modify: `crates/git2-core/src/plumbing.rs`
- Test: `crates/git2-core/tests/integration/plumbing_native.rs`

**Interfaces:**
- Consumes: `pathspec`, `color`, `log` commit walker, `regex::bytes::Regex`
- Produces:
  - `plumbing::grep::run(cwd: &Path, args: &[OsString]) -> Result<i32>`
  - `plumbing::shortlog::run(cwd: &Path, args: &[OsString]) -> Result<i32>`

- [ ] **Step 1: Write failing differential & `PATH=""` tests for `grep` and `shortlog`**
Cover:
- `grep`: worktree search, `--cached`, `<tree-ish>` search, `-E` / `-F` / `-i` / `-w` / `-v` / `-n` / `-c` / `-l` / `-L` / `-A`/`-B`/`-C` / `-o` / `-e` + `--and`/`--or`/`--not`, binary file detection, non-UTF-8 lines & paths, `-z`, `--color=always` matching `git grep --color=always`, exit `0`/`1`/`2`
- `shortlog`: `-s`, `-n`, `-e`, `-c`, `-sn HEAD~5..HEAD`, `-- <pathspec>`, multi-author grouping & sorting matching `git shortlog`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration plumbing_native::grep_shortlog`
Expected: FAIL.

- [ ] **Step 3: Implement `grep.rs` (using `regex::bytes::Regex` + boolean expression evaluator for `--and`/`--or`/`--not`) and `shortlog.rs` (reusing `log.rs` traversal)**

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration plumbing_native:: && cargo test -p git2-cli --test integration plumbing_cli::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/plumbing/ crates/git2-core/src/plumbing.rs crates/git2-core/tests/integration/
git commit -m "feat(m30): implement native byte-safe grep and shortlog"
```

---

### Task 4: Native `blame` & Native `range-diff`

**Files:**
- Create: `crates/git2-core/src/plumbing/blame.rs`
- Modify: `crates/git2-core/src/range_diff.rs`, `crates/git2-core/src/plumbing.rs`
- Test: `crates/git2-core/tests/integration/plumbing_native.rs`, `crates/git2-cli/tests/integration/range_diff_cli.rs`

**Interfaces:**
- Consumes: `diff` (`gix-imara-diff` line diffing + rename detection), `BoundedCache`, `log` commit traversal, `color`
- Produces:
  - `plumbing::blame::run(cwd: &Path, args: &[OsString]) -> Result<i32>`
  - Native `range_diff::compute_range_diff(repo, range_a, range_b, options)` replacing `run_git_passthrough` in `range_diff.rs`

- [ ] **Step 1: Write failing differential & `PATH=""` tests for `blame` and `range-diff`**
Cover:
- `blame`: linear history, merge commits, file renames (`-M` / default path-rename follow), `-L 5,15`, `-p` / `--porcelain`, `--line-porcelain`, `-e`, `-n`, `-s`, `-w` (ignore whitespace), uncommitted worktree edits attributed to `00000000...` (`Not Committed Yet`), non-UTF-8 bytes
- `range-diff`: `A..B C..D`, `A...B`, `base A B`, `--creation-factor`, `--op <op-id|prefix>` (comparing pre/post rebase views), dual-color output, matching `git range-diff` on reordered/edited/added/dropped commits under `PATH=""`

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration plumbing_native::blame_rangediff && cargo test -p git2-cli --test integration range_diff_cli::`
Expected: FAIL.

- [ ] **Step 3: Implement `blame.rs` (suspect-interval priority queue walking parent commits + diffing blamed ranges with rename follow) and native `range_diff.rs` (diff-of-patches matrix + Hungarian minimum-weight bipartite matching)**

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration plumbing_native:: && cargo test -p git2-cli --test integration range_diff_cli::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/plumbing/blame.rs crates/git2-core/src/plumbing.rs crates/git2-core/src/range_diff.rs crates/git2-core/tests/integration/ crates/git2-cli/tests/integration/
git commit -m "feat(m30): implement native blame and native range-diff"
```

---

### Task 5: Native `fsck` & Native `archive` (tar, tar.gz, zip)

**Files:**
- Create: `crates/git2-core/src/plumbing/fsck.rs`, `archive.rs`
- Modify: `crates/git2-core/src/plumbing.rs`
- Test: `crates/git2-core/tests/integration/plumbing_native.rs`

**Interfaces:**
- Produces:
  - `plumbing::fsck::run(cwd: &Path, args: &[OsString]) -> Result<i32>`
  - `plumbing::archive::run(cwd: &Path, args: &[OsString]) -> Result<i32>`

- [ ] **Step 1: Write failing differential & `PATH=""` tests for `fsck` and `archive`**
Cover:
- `fsck`: healthy SHA-1/SHA-256/reftable/sparse/shallow repos exit `0`; corrupt loose object hash, unsorted tree entries, broken ref target, missing tree/blob, corrupt pack CRC/checksum, corrupt index checksum all exit non-zero with clear diagnostics; `--dangling` / `--connectivity-only` / `--strict`; `--lost-found` remains refused
- `archive`: `--format=tar`, `--format=tar.gz`/`tgz`, `--format=zip`, `--prefix=proj/`, `-o <file>`, `<tree-ish> [<path>...]`, executable modes, symlinks, `export-ignore` and `$Format:%H$` `export-subst` attributes, long paths (> 100 bytes via PAX), verified extractable with standard `tar` / `unzip` and matching `git archive` file contents & modes; `--remote`/`--exec` remain refused

- [ ] **Step 2: Run tests to verify failure**
Run: `cargo test -p git2-core --test integration plumbing_native::fsck_archive`
Expected: FAIL.

- [ ] **Step 3: Implement `fsck.rs` (verifying loose objects, packfiles + `.idx` CRCs, commits/trees/tags under strict rules, index, refs/reftable, and shallow-bounded reachability) and `archive.rs` (USTAR+PAX tar writer with `flate2::write::GzEncoder` and pure-Rust ZIP writer with CRC32 + deflate)**

- [ ] **Step 4: Run tests**
Run: `cargo test -p git2-core --test integration plumbing_native:: && cargo test -p git2-cli --test integration plumbing_cli::`
Expected: PASS.

- [ ] **Step 5: Commit**
```bash
git add crates/git2-core/src/plumbing/ crates/git2-core/src/plumbing.rs crates/git2-core/tests/integration/
git commit -m "feat(m30): implement native fsck and native tar/tar.gz/zip archive"
```

---

### Task 6: Offline `PATH=""` Smoke Expansion, Pager/Color Wiring & Docs Lockstep

**Files:**
- Modify: `crates/git2-cli/src/commands/plumbing.rs`, `crates/git2-cli/src/pager.rs` (wire pager for `grep`, `blame`, `shortlog`, `reflog`, `range-diff` matching Git)
- Modify: `crates/git2-cli/tests/integration/release_readiness.rs` (add all 13 newly-native M30 commands to the `PATH=""` zero-`git` smoke matrix)
- Modify: `README.md`, `docs/cli.md`, `docs/compatibility.md`, `docs/decisions.md` (add D051), `docs/roadmap.md`, `CHANGELOG.md`

- [ ] **Step 1: Add `PATH=""` assertions for all 13 M30 commands in `release_readiness.rs`**

- [ ] **Step 2: Run full `release_readiness` and `plumbing_cli` suites**
Run: `cargo test -p git2-cli --test integration release_readiness:: && cargo test -p git2-cli --test integration plumbing_cli::`
Expected: PASS.

- [ ] **Step 3: Update docs + ADR D051 and run full workspace CI gate**
Run: `bash scripts/check.sh full`
Expected: `All checks passed.`

- [ ] **Step 4: Commit**
```bash
git add crates/git2-cli/ docs/ README.md CHANGELOG.md
git commit -m "feat(m30): complete zero-git read-only plumbing smoke checks, docs, and ADR D051"
```
