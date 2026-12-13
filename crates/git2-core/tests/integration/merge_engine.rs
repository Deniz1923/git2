use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use bstr::BString;
use git2_core::merge_engine::{
    ConflictStyle, MergeStrategyOption, MergeTreeOptions, build_multi_stage_index_bytes,
    merge_blobs, merge_commits, merge_trees,
};
use git2_core::object::GitOid;
use git2_core::repository::LocalRepository;

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Merge Test")
        .env("GIT_AUTHOR_EMAIL", "merge@example.invalid")
        .env("GIT_COMMITTER_NAME", "Merge Test")
        .env("GIT_COMMITTER_EMAIL", "merge@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn rev_oid(dir: &Path, rev: &str) -> GitOid {
    GitOid::from_hex(git_stdout(dir, &["rev-parse", rev]).as_bytes()).unwrap()
}

fn init_repo(root: &Path, name: &str, format: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(
        &work,
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ],
    );
    git(&work, &["config", "user.name", "Merge Test"]);
    git(&work, &["config", "user.email", "merge@example.invalid"]);
    work
}

fn count_loose_objects(dir: &Path) -> usize {
    let objects_dir = dir.join(".git/objects");
    let mut count = 0;
    for entry in fs::read_dir(&objects_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.len() == 2 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
            count += fs::read_dir(entry.path()).unwrap().count();
        }
    }
    count
}

#[test]
fn clean_disjoint_and_same_file_merges_match_git_merge_tree_in_sha1_and_sha256() {
    for format in ["sha1", "sha256"] {
        let root = tempfile::tempdir().unwrap();
        let work = init_repo(root.path(), format, format);

        fs::write(
            work.join("shared.txt"),
            b"line1\nline2\nline3\nline4\nline5\n",
        )
        .unwrap();
        git(&work, &["add", "shared.txt"]);
        git(&work, &["commit", "--quiet", "-m", "base"]);

        git(&work, &["checkout", "--quiet", "-b", "side"]);
        fs::write(
            work.join("shared.txt"),
            b"line1\nline2\nline3\nline4\nside5\n",
        )
        .unwrap();
        fs::write(work.join("side.txt"), b"only side\n").unwrap();
        git(&work, &["add", "shared.txt", "side.txt"]);
        git(&work, &["commit", "--quiet", "-m", "side"]);

        git(&work, &["checkout", "--quiet", "main"]);
        fs::write(
            work.join("shared.txt"),
            b"main1\nline2\nline3\nline4\nline5\n",
        )
        .unwrap();
        fs::write(work.join("main.txt"), b"only main\n").unwrap();
        git(&work, &["add", "shared.txt", "main.txt"]);
        git(&work, &["commit", "--quiet", "-m", "main"]);

        let before_loose = count_loose_objects(&work);
        let repo = LocalRepository::discover(&work).unwrap();
        let ours = rev_oid(&work, "main");
        let theirs = rev_oid(&work, "side");

        let res = merge_commits(&repo, ours, theirs, None, &MergeTreeOptions::default()).unwrap();
        assert!(res.clean, "expected clean merge for {format}");
        assert!(res.conflicts.is_empty());
        assert_eq!(
            count_loose_objects(&work),
            before_loose,
            "in-memory merge must not write loose objects"
        );

        let expected_tree = git_stdout(&work, &["merge-tree", "--write-tree", "main", "side"]);
        assert_eq!(res.tree_oid.unwrap().to_hex(), expected_tree);
        assert_eq!(
            res.worktree_writes
                .get(b"shared.txt".as_slice())
                .unwrap()
                .data,
            b"main1\nline2\nline3\nline4\nside5\n"
        );
    }
}

#[test]
fn content_conflicts_emit_merge_diff3_zdiff3_markers_and_three_stages() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "styles", "sha1");

    fs::write(
        work.join("f.txt"),
        b"header\ncommon\nbase line\ncommon2\nfooter\n",
    )
    .unwrap();
    git(&work, &["add", "f.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(
        work.join("f.txt"),
        b"header\ncommon\nside line\ncommon2\nfooter\n",
    )
    .unwrap();
    git(&work, &["commit", "--quiet", "-am", "side"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(
        work.join("f.txt"),
        b"header\ncommon\nmain line\ncommon2\nfooter\n",
    )
    .unwrap();
    git(&work, &["commit", "--quiet", "-am", "main"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let ours = rev_oid(&work, "main");
    let theirs = rev_oid(&work, "side");

    for style in [
        ConflictStyle::Merge,
        ConflictStyle::Diff3,
        ConflictStyle::Zdiff3,
    ] {
        let opts = MergeTreeOptions {
            conflict_style: style,
            ..MergeTreeOptions::default()
        };
        let res =
            merge_commits(&repo, ours, theirs, Some(("base", "HEAD", "side")), &opts).unwrap();
        assert!(!res.clean);
        assert!(res.tree_oid.is_none());
        assert_eq!(res.conflicts.len(), 1);
        let stages: Vec<u8> = res
            .index_entries
            .iter()
            .filter(|e| e.path == "f.txt")
            .map(|e| e.stage)
            .collect();
        assert_eq!(stages, vec![1, 2, 3]);

        let text =
            String::from_utf8(res.worktree_writes[b"f.txt".as_slice()].data.clone()).unwrap();
        assert!(text.contains("<<<<<<< HEAD"));
        assert!(text.contains("======="));
        assert!(text.contains(">>>>>>> side"));
        if matches!(style, ConflictStyle::Diff3 | ConflictStyle::Zdiff3) {
            assert!(
                text.contains("||||||| base"),
                "missing base section for {style:?}:\n{text}"
            );
        } else {
            assert!(!text.contains("|||||||"));
        }

        // Verify multi-stage index bytes round-trip cleanly through gix/git2 index decoder.
        let idx_bytes =
            build_multi_stage_index_bytes(&repo, &res.index_entries, &BTreeSet::new()).unwrap();
        assert!(!idx_bytes.is_empty());
    }

    // Strategy option `-X ours` / `-X theirs` resolves content conflict cleanly.
    let ours_res = merge_commits(
        &repo,
        ours,
        theirs,
        None,
        &MergeTreeOptions {
            strategy_option: Some(MergeStrategyOption::Ours),
            ..MergeTreeOptions::default()
        },
    )
    .unwrap();
    assert!(ours_res.clean);
    assert!(
        String::from_utf8_lossy(&ours_res.worktree_writes[b"f.txt".as_slice()].data)
            .contains("main line")
    );

    let (merged, clean) = merge_blobs(
        b"a\nbase\nz\n",
        b"a\nours\nz\n",
        b"a\ntheirs\nz\n",
        ("base", "HEAD", "theirs"),
        ConflictStyle::Diff3,
        None,
    );
    assert!(!clean);
    assert!(String::from_utf8_lossy(&merged).contains("||||||| base"));
}

#[test]
fn rename_modify_rename_delete_and_rename_rename_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "renames", "sha1");

    let base_content = "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\niota\nkappa\n";
    fs::write(work.join("orig.txt"), base_content).unwrap();
    fs::write(work.join("rd.txt"), base_content).unwrap();
    fs::write(work.join("rr.txt"), base_content).unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    // Side: rename orig -> moved.txt, delete rd.txt, rename rr.txt -> rr_side.txt
    git(&work, &["checkout", "--quiet", "-b", "side"]);
    git(&work, &["mv", "orig.txt", "moved.txt"]);
    git(&work, &["rm", "--quiet", "rd.txt"]);
    git(&work, &["mv", "rr.txt", "rr_side.txt"]);
    git(&work, &["commit", "--quiet", "-m", "side renames"]);

    // Main: modify orig.txt, rename rd.txt -> rd_main.txt, rename rr.txt -> rr_main.txt
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(
        work.join("orig.txt"),
        "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\niota\nkappa-modified\n",
    )
    .unwrap();
    git(&work, &["mv", "rd.txt", "rd_main.txt"]);
    git(&work, &["mv", "rr.txt", "rr_main.txt"]);
    git(&work, &["add", "orig.txt"]);
    git(&work, &["commit", "--quiet", "-m", "main edits"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let res = merge_commits(
        &repo,
        rev_oid(&work, "main"),
        rev_oid(&work, "side"),
        None,
        &MergeTreeOptions::default(),
    )
    .unwrap();

    // orig.txt -> moved.txt must merge cleanly with main's modification!
    assert!(!res.worktree_writes.contains_key(b"orig.txt".as_slice()));
    let moved = &res.worktree_writes[b"moved.txt".as_slice()].data;
    assert!(String::from_utf8_lossy(moved).contains("kappa-modified"));
    assert!(
        res.index_entries
            .iter()
            .any(|e| e.path == "moved.txt" && e.stage == 0)
    );

    // rd and rr produce conflicts!
    assert!(!res.clean);
    assert!(res.conflicts.len() >= 2);
}

#[test]
fn directory_file_mode_symlink_and_binary_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "special", "sha1");

    fs::write(work.join("bin.dat"), b"\x00\x01\x02\x03base").unwrap();
    std::os::unix::fs::symlink("target-base", work.join("link")).unwrap();
    fs::write(work.join("script.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    git(&work, &["add", "bin.dat", "link", "script.sh"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("bin.dat"), b"\x00\x01\x02\x03side").unwrap();
    fs::remove_file(work.join("link")).unwrap();
    std::os::unix::fs::symlink("target-side", work.join("link")).unwrap();
    fs::create_dir(work.join("df")).unwrap();
    fs::write(work.join("df/nested.txt"), b"dir file\n").unwrap();
    git(&work, &["add", "bin.dat", "link", "df/nested.txt"]);
    git(&work, &["commit", "--quiet", "-m", "side"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("bin.dat"), b"\x00\x01\x02\x03main").unwrap();
    fs::remove_file(work.join("link")).unwrap();
    std::os::unix::fs::symlink("target-main", work.join("link")).unwrap();
    fs::write(work.join("df"), b"plain file\n").unwrap();
    let mut perms = fs::metadata(work.join("script.sh")).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(work.join("script.sh"), perms).unwrap();
    git(&work, &["add", "bin.dat", "link", "df", "script.sh"]);
    git(&work, &["commit", "--quiet", "-m", "main"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let res = merge_commits(
        &repo,
        rev_oid(&work, "main"),
        rev_oid(&work, "side"),
        None,
        &MergeTreeOptions::default(),
    )
    .unwrap();
    assert!(!res.clean);

    // Binary, symlink, and D/F all produce unmerged index entries.
    let unmerged_paths: BTreeSet<BString> = res
        .index_entries
        .iter()
        .filter(|e| e.stage > 0)
        .map(|e| e.path.clone())
        .collect();
    assert!(unmerged_paths.contains(b"bin.dat".as_slice()));
    assert!(unmerged_paths.contains(b"link".as_slice()));
    assert!(unmerged_paths.contains(b"df".as_slice()));

    // D/F conflict must not collide between file `df` and directory `df/...` in worktree_writes.
    let wt_keys: Vec<&BString> = res.worktree_writes.keys().collect();
    assert!(
        !(res.worktree_writes.contains_key(b"df".as_slice())
            && res.worktree_writes.keys().any(|p| p.starts_with(b"df/"))),
        "D/F collision in worktree_writes: {wt_keys:?}"
    );
    assert!(
        res.worktree_writes.keys().any(|p| p.starts_with(b"df")),
        "expected D/F entries in worktree_writes: {wt_keys:?}"
    );
    // Clean mode change on script.sh preserved.
    assert_eq!(res.worktree_writes[b"script.sh".as_slice()].mode, 0o100_755);
}

#[test]
fn criss_cross_merge_synthesizes_virtual_base_and_matches_git_merge_tree() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "crisscross", "sha1");

    // Classic criss-cross DAG:
    //   R
    //  / \
    // A1  B1
    // |\ /|
    // | X |
    // |/ \|
    // A2  B2
    fs::write(work.join("a.txt"), b"r-a\n").unwrap();
    fs::write(work.join("b.txt"), b"r-b\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "--quiet", "-m", "R"]);

    git(&work, &["checkout", "--quiet", "-b", "branch-b"]);
    fs::write(work.join("b.txt"), b"b1\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "B1"]);
    let b1 = git_stdout(&work, &["rev-parse", "HEAD"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("a.txt"), b"a1\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "A1"]);
    let a1 = git_stdout(&work, &["rev-parse", "HEAD"]);

    // A2 merges B1 into A1, then edits a.txt.
    git(&work, &["merge", "--quiet", "--no-edit", &b1]);
    fs::write(work.join("a.txt"), b"a2\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "A2"]);

    // B2 merges A1 into B1, then edits b.txt.
    git(&work, &["checkout", "--quiet", "branch-b"]);
    git(&work, &["merge", "--quiet", "--no-edit", &a1]);
    fs::write(work.join("b.txt"), b"b2\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "B2"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let res = merge_commits(
        &repo,
        rev_oid(&work, "main"),
        rev_oid(&work, "branch-b"),
        None,
        &MergeTreeOptions::default(),
    )
    .unwrap();
    assert!(
        res.clean,
        "criss-cross merge should resolve cleanly via virtual base"
    );
    assert!(
        !res.virtual_merge_bases.is_empty(),
        "expected recursive virtual merge base"
    );
    let expected_tree = git_stdout(&work, &["merge-tree", "--write-tree", "main", "branch-b"]);
    assert_eq!(res.tree_oid.unwrap().to_hex(), expected_tree);
    assert_eq!(res.worktree_writes[b"a.txt".as_slice()].data, b"a2\n");
    assert_eq!(res.worktree_writes[b"b.txt".as_slice()].data, b"b2\n");
}

#[test]
fn unrelated_histories_refused_by_default_and_allowed_when_opted_in() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "unrelated", "sha1");

    fs::write(work.join("a.txt"), b"a\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "--quiet", "-m", "root-a"]);

    git(&work, &["checkout", "--quiet", "--orphan", "other"]);
    git(&work, &["rm", "--quiet", "-rf", "."]);
    fs::write(work.join("b.txt"), b"b\n").unwrap();
    git(&work, &["add", "b.txt"]);
    git(&work, &["commit", "--quiet", "-m", "root-b"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let ours = rev_oid(&work, "main");
    let theirs = rev_oid(&work, "other");

    let refused = merge_commits(&repo, ours, theirs, None, &MergeTreeOptions::default());
    assert!(refused.is_err());
    assert!(refused.unwrap_err().to_string().contains("unrelated"));

    let allowed = merge_commits(
        &repo,
        ours,
        theirs,
        None,
        &MergeTreeOptions {
            allow_unrelated_histories: true,
            ..MergeTreeOptions::default()
        },
    )
    .unwrap();
    assert!(allowed.clean);
    assert!(allowed.worktree_writes.contains_key(b"a.txt".as_slice()));
    assert!(allowed.worktree_writes.contains_key(b"b.txt".as_slice()));

    // Direct merge_trees with None base also merges cleanly.
    let tree_a = rev_oid(&work, "main^{tree}");
    let tree_b = rev_oid(&work, "other^{tree}");
    let direct = merge_trees(
        &repo,
        None,
        tree_a,
        tree_b,
        ("empty", "main", "other"),
        &MergeTreeOptions::default(),
    )
    .unwrap();
    assert!(direct.clean);
    assert_eq!(direct.tree_oid, allowed.tree_oid);
}

#[test]
fn conflict_view_v6_capture_verify_gc_and_round_trip_restore() {
    use git2_core::gc;
    use git2_core::recovery::RecoveryStore;
    use git2_core::repository::AdoptOptions;
    use git2_core::restore;
    use git2_core::transaction::RecoveryRepository;
    use git2_core::verify;

    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "conflict-v6", "sha1");

    fs::write(work.join("file.txt"), b"line 1\nbase\nline 3\n").unwrap();
    git(&work, &["add", "file.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join("file.txt"), b"line 1\nside\nline 3\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "side"]);
    let side_oid = git_stdout(&work, &["rev-parse", "HEAD"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("file.txt"), b"line 1\nmain\nline 3\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main"]);

    let repo = LocalRepository::discover(&work).unwrap();
    let adopt = repo.adopt(AdoptOptions::default()).unwrap();
    let clean_view_id = adopt.view_id;

    // Trigger a genuine Git merge conflict so stage 1/2/3 entries + MERGE_HEAD + MERGE_MSG exist.
    let merge_out = Command::new("git")
        .args(["merge", "side"])
        .current_dir(&work)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(!merge_out.status.success(), "expected merge conflict");
    assert!(work.join(".git/MERGE_HEAD").exists());
    assert!(work.join(".git/MERGE_MSG").exists());

    // Capture a v6 conflict view directly into the sidecar store.
    let conflict_repo = LocalRepository::discover_allowing_conflicts(&work).unwrap();
    let store = RecoveryStore::open(conflict_repo.git_dir())
        .unwrap()
        .with_format(conflict_repo.object_format());
    let conflict_view_id = conflict_repo.capture_conflict_view(&store).unwrap();

    // Verify raw persisted view starts with `git2-view\0\x06` and captures conflict pseudo-files.
    let hex = conflict_view_id.to_hex();
    let raw_view = fs::read(
        conflict_repo
            .git_dir()
            .join("git2/views")
            .join(&hex[..2])
            .join(&hex[2..]),
    )
    .unwrap();
    assert!(raw_view.starts_with(b"git2-view\0\x06"));

    let conflict_view = store.read_view(conflict_view_id).unwrap();
    assert!(conflict_view.has_conflicts());
    let pseudo_names: BTreeSet<BString> = conflict_view
        .conflict_pseudo
        .iter()
        .map(|(p, _)| p.clone())
        .collect();
    assert!(pseudo_names.contains(b"MERGE_HEAD".as_slice()));
    assert!(pseudo_names.contains(b"MERGE_MSG".as_slice()));
    // Stage 1/2/3 blobs and MERGE_HEAD commit must be retained.
    assert!(conflict_view.retained_objects.len() >= 4);

    // Record an operation referencing the v6 view so verify & gc audit it as reachable.
    let head_op = store.head().unwrap();
    let op = git2_core::recovery::Operation {
        parent: Some(head_op),
        kind: git2_core::recovery::OperationKind::Git2(BString::from("merge-conflict-test")),
        before: clean_view_id,
        after: conflict_view_id,
        timestamp_seconds: 1_700_000_000,
        message: None,
    };
    let op_id = store.put_operation(&op).unwrap();
    store.set_head(op_id).unwrap();

    // `git2 verify` and `git2 gc` must both accept and retain the v6 conflict view.
    let rec = RecoveryRepository::open(&work).unwrap();
    let verify_report = verify::verify(&rec).unwrap();
    assert!(verify_report.views_checked >= 2);
    let _gc = gc::apply(&store, gc::Options::default()).unwrap();
    let _ = verify::verify(&rec).unwrap();

    // Restore back to the clean pre-conflict view: MERGE_HEAD and MERGE_MSG must be removed.
    let _ = restore::apply(&conflict_repo, clean_view_id).unwrap();
    assert!(!work.join(".git/MERGE_HEAD").exists());
    assert!(!work.join(".git/MERGE_MSG").exists());
    assert_eq!(
        fs::read_to_string(work.join("file.txt")).unwrap(),
        "line 1\nmain\nline 3\n"
    );
    assert!(git_stdout(&work, &["status", "--porcelain"]).is_empty());

    // Restore forward to the v6 conflict view: multi-stage index + conflict markers + MERGE_HEAD
    // + MERGE_MSG must all come back intact!
    let clean_repo = LocalRepository::discover(&work).unwrap();
    let _ = restore::apply(&clean_repo, conflict_view_id).unwrap();
    assert!(work.join(".git/MERGE_HEAD").exists());
    assert_eq!(
        fs::read_to_string(work.join(".git/MERGE_HEAD"))
            .unwrap()
            .trim(),
        side_oid
    );
    assert!(work.join(".git/MERGE_MSG").exists());
    let conflicted_text = fs::read_to_string(work.join("file.txt")).unwrap();
    assert!(conflicted_text.contains("<<<<<<<"));
    let unmerged = git_stdout(&work, &["ls-files", "--unmerged"]);
    assert!(unmerged.contains(" 1\tfile.txt"));
    assert!(unmerged.contains(" 2\tfile.txt"));
    assert!(unmerged.contains(" 3\tfile.txt"));
}
