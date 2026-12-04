use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::diff::{self, DiffOptions};
use git2_core::object::ObjectKind;
use git2_core::repository::LocalRepository;
use git2_core::show;
use git2_core::store::ObjectStore;

fn git_cmd(path: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0300")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0300")
        .output()
        .unwrap()
}

fn git(path: &Path, args: &[&str]) -> Vec<u8> {
    let os_args: Vec<OsString> = vec![OsString::from("-c"), OsString::from("core.quotePath=true")];
    let mut all: Vec<OsString> = os_args;
    all.extend(args.iter().map(OsString::from));
    let refs: Vec<&OsStr> = all.iter().map(OsString::as_os_str).collect();
    let output = git_cmd(path, &refs);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_plain(path: &Path, args: &[&str]) -> Vec<u8> {
    let refs: Vec<OsString> = args.iter().map(OsString::from).collect();
    let os_refs: Vec<&OsStr> = refs.iter().map(OsString::as_os_str).collect();
    let output = git_cmd(path, &os_refs);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn init(dir: &Path) {
    git_plain(
        dir,
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
}

fn write(dir: &Path, name: &OsStr, bytes: &[u8]) {
    fs::write(dir.join(name), bytes).unwrap();
}

fn core_diff(dir: &Path, cwd: &Path, options: &DiffOptions<'_>) -> Vec<u8> {
    let repo = LocalRepository::discover(dir).unwrap();
    diff::diff(&repo, cwd, options).unwrap()
}

fn base_fixture(dir: &Path) {
    init(dir);
    write(dir, OsStr::new("keep.txt"), b"one\ntwo\nthree\n");
    write(
        dir,
        OsStr::new("modify.txt"),
        b"line1\nline2\nline3\nline4\nline5\nline6\nline7\n",
    );
    write(dir, OsStr::new("gone.txt"), b"gone\n");
    write(dir, OsStr::new("exec.sh"), b"echo hi\n");
    write(dir, OsStr::new("bin.dat"), b"\x00\x01\xff\r\n\x00");
    write(dir, OsStr::new("nonl.txt"), b"no newline");
    write(dir, OsStr::from_bytes(b"weird_\xff tab\tname"), b"weird\n");
    write(dir, OsStr::from_bytes(b"new\nline.txt"), b"new line\n");
    write(dir, OsStr::new("-leading"), b"leading dash\n");
    symlink("modify.txt", dir.join("link")).unwrap();
    fs::create_dir(dir.join("sub")).unwrap();
    write(
        dir.join("sub").as_path(),
        OsStr::new("nested.txt"),
        b"nested\n",
    );
    let os_args: Vec<OsString> = vec![OsString::from("add"), OsString::from("-A")];
    let refs: Vec<&OsStr> = os_args.iter().map(OsString::as_os_str).collect();
    git_cmd(dir, &refs);
    git_plain(dir, &["commit", "--quiet", "-m", "base"]);
}

fn mutate(dir: &Path) {
    write(
        dir,
        OsStr::new("modify.txt"),
        b"line1\nchanged\nline3\nLINE4\nline5\nline6\nline7\n",
    );
    fs::remove_file(dir.join("gone.txt")).unwrap();
    write(dir, OsStr::new("new.txt"), b"brand new\n");
    let perms = fs::metadata(dir.join("exec.sh")).unwrap().permissions();
    let mut perms = perms;
    perms.set_mode(0o755);
    fs::set_permissions(dir.join("exec.sh"), perms).unwrap();
    write(dir, OsStr::new("bin.dat"), b"\x00\x01\xff\r\nCHANGED\x00");
    write(dir, OsStr::new("nonl.txt"), b"changed no newline");
    write(dir, OsStr::from_bytes(b"weird_\xff tab\tname"), b"weird2\n");
    fs::remove_file(dir.join("link")).unwrap();
    symlink("nonl.txt", dir.join("link")).unwrap();
}

fn second_commit(dir: &Path) {
    write(dir, OsStr::new("keep.txt"), b"one\ntwo\nthree\nfour\n");
    git_plain(dir, &["add", "keep.txt"]);
    git_plain(
        dir,
        &["commit", "--quiet", "-m", "second commit\n\nbody line"],
    );
}

#[test]
fn worktree_diff_is_byte_identical_to_git() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    base_fixture(a.path());
    base_fixture(b.path());
    mutate(a.path());
    mutate(b.path());

    let expected = git(a.path(), &["diff"]);
    let actual = core_diff(
        b.path(),
        b.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected);
    assert!(String::from_utf8_lossy(&actual).contains("Binary files"));
    assert!(String::from_utf8_lossy(&actual).contains("\\ No newline at end of file"));
    git_plain(b.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn staged_diff_and_unborn_head_match_git() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    base_fixture(a.path());
    base_fixture(b.path());
    mutate(a.path());
    mutate(b.path());
    git_plain(a.path(), &["add", "-A"]);
    git_plain(b.path(), &["add", "-A"]);

    for extra in [[].as_slice(), ["--stat"].as_slice()] {
        let mut args = vec!["diff", "--cached"];
        args.extend_from_slice(extra);
        let expected = git(a.path(), &args);
        let actual = core_diff(
            b.path(),
            b.path(),
            &DiffOptions {
                staged: true,
                stat: extra.contains(&"--stat"),
                commits: &[],
                paths: &[],
                ..DiffOptions::default()
            },
        );
        assert_eq!(actual, expected, "args {args:?}");
    }

    let unborn = tempfile::tempdir().unwrap();
    init(unborn.path());
    write(unborn.path(), OsStr::new("new.txt"), b"new\n");
    git_plain(unborn.path(), &["add", "new.txt"]);
    let expected = git(unborn.path(), &["diff", "--cached"]);
    let actual = core_diff(
        unborn.path(),
        unborn.path(),
        &DiffOptions {
            staged: true,
            stat: false,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected);
    assert!(String::from_utf8_lossy(&actual).contains("new file mode 100644"));
}

#[test]
fn commit_range_diffs_match_git() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    base_fixture(a.path());
    base_fixture(b.path());
    second_commit(a.path());
    second_commit(b.path());
    mutate(a.path());
    mutate(b.path());

    let base = String::from_utf8(git_plain(b.path(), &["rev-parse", "HEAD~1"])).unwrap();
    let base = base.trim().to_owned();
    for (label, args, revisions) in [
        (
            "one commit",
            vec!["diff", "HEAD~1"],
            vec!["HEAD~1".to_owned()],
        ),
        (
            "two commits",
            vec!["diff", "HEAD~1", "HEAD"],
            vec!["HEAD~1".to_owned(), "HEAD".to_owned()],
        ),
        (
            "two commits stat",
            vec!["diff", "--stat", "HEAD~1", "HEAD"],
            vec!["HEAD~1".to_owned(), "HEAD".to_owned()],
        ),
        (
            "one commit staged",
            vec!["diff", "--cached", "HEAD~1"],
            vec![base.clone()],
        ),
    ] {
        let expected = git(a.path(), &args);
        let actual = core_diff(
            b.path(),
            b.path(),
            &DiffOptions {
                staged: args.contains(&"--cached"),
                stat: args.contains(&"--stat"),
                commits: &revisions,
                paths: &[],
                ..DiffOptions::default()
            },
        );
        assert_eq!(actual, expected, "{label}");
    }
}

#[test]
fn stat_output_matches_git_for_binary_long_and_mode_only_changes() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for dir in [a.path(), b.path()] {
        init(dir);
        write(dir, OsStr::new("short.txt"), b"x\n");
        write(dir, OsStr::from_bytes(&b"b".repeat(90)), b"y\n");
        write(dir, OsStr::new("bin.dat"), b"\x00abc");
        write(dir, OsStr::new("mode.sh"), b"echo hi\n");
        git_plain(dir, &["add", "-A"]);
        git_plain(dir, &["commit", "--quiet", "-m", "base"]);
        write(dir, OsStr::new("short.txt"), b"x\ny\n");
        write(dir, OsStr::from_bytes(&b"b".repeat(90)), b"y\nz\n");
        write(dir, OsStr::new("bin.dat"), b"\x00xyz");
        let mut perms = fs::metadata(dir.join("mode.sh")).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(dir.join("mode.sh"), perms).unwrap();
    }
    let expected = git(a.path(), &["diff", "--stat"]);
    let actual = core_diff(
        b.path(),
        b.path(),
        &DiffOptions {
            staged: false,
            stat: true,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected);
    let text = String::from_utf8_lossy(&actual);
    assert!(text.contains("Bin 4 -> 4 bytes"));
    assert!(!text.contains("1 file changed, 0 insertions(+), 0 deletions(-)"));
}

#[test]
fn literal_pathspecs_from_subdirectory_match_git() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    base_fixture(a.path());
    base_fixture(b.path());
    mutate(a.path());
    mutate(b.path());
    write(
        a.path().join("sub").as_path(),
        OsStr::new("star*.txt"),
        b"wild\n",
    );
    write(
        b.path().join("sub").as_path(),
        OsStr::new("star*.txt"),
        b"wild\n",
    );
    write(
        a.path().join("sub").as_path(),
        OsStr::new("star_other.txt"),
        b"must stay untracked\n",
    );
    write(
        b.path().join("sub").as_path(),
        OsStr::new("star_other.txt"),
        b"must stay untracked\n",
    );

    let specs: Vec<OsString> = [
        OsStr::new("modify.txt").to_os_string(),
        OsStr::from_bytes(b"new\nline.txt").to_os_string(),
        OsStr::new("-leading").to_os_string(),
        OsStr::new("star*.txt").to_os_string(),
        OsStr::new("sub").to_os_string(),
    ]
    .into_iter()
    .collect();
    let mut git_specs: Vec<&OsStr> = vec![
        OsStr::new("--literal-pathspecs"),
        OsStr::new("diff"),
        OsStr::new("--"),
    ];
    git_specs.extend(specs.iter().map(OsString::as_os_str));
    let expected = git_cmd(a.path(), &git_specs);
    assert!(
        expected.status.success(),
        "{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = core_diff(
        b.path(),
        b.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &specs,
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected.stdout);

    // CWD-relative literal paths from a nested directory resolve against the worktree root.
    let nested = [
        OsString::from("../modify.txt"),
        OsString::from("nested.txt"),
    ];
    let mut git_nested: Vec<&OsStr> = vec![
        OsStr::new("--literal-pathspecs"),
        OsStr::new("diff"),
        OsStr::new("--"),
    ];
    git_nested.extend(nested.iter().map(OsString::as_os_str));
    let expected = git_cmd(&a.path().join("sub"), &git_nested);
    assert!(
        expected.status.success(),
        "{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = core_diff(
        b.path(),
        &b.path().join("sub"),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &nested,
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected.stdout);
}

#[test]
fn diff_arguments_are_disambiguated_like_git() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    base_fixture(a.path());
    base_fixture(b.path());
    mutate(a.path());
    mutate(b.path());
    let repo = LocalRepository::discover(b.path()).unwrap();

    let cases: Vec<(&str, Vec<OsString>, bool, Vec<&str>)> = vec![
        (
            "path only",
            vec![OsString::from("modify.txt")],
            false,
            vec!["diff", "modify.txt"],
        ),
        (
            "commit and path",
            vec![OsString::from("HEAD"), OsString::from("modify.txt")],
            false,
            vec!["diff", "HEAD", "modify.txt"],
        ),
        (
            "staged path",
            vec![OsString::from("modify.txt")],
            true,
            vec!["diff", "--cached", "modify.txt"],
        ),
    ];
    for (label, args, staged, git_args) in cases {
        let (commits, paths) = diff::resolve_diff_args(&repo, b.path(), &args, &[], false).unwrap();
        assert_eq!(paths.len(), 1, "{label}");
        let actual = diff::diff(
            &repo,
            b.path(),
            &DiffOptions {
                staged,
                stat: false,
                commits: &commits,
                paths: &paths,
                ..DiffOptions::default()
            },
        )
        .unwrap();
        let expected = git(a.path(), &git_args);
        assert_eq!(actual, expected, "{label}");
    }

    // Explicit separators keep the previous behavior: pre-`--` values are revisions only.
    let (commits, paths) =
        diff::resolve_diff_args(&repo, b.path(), &[OsString::from("modify.txt")], &[], true)
            .unwrap();
    assert_eq!(commits, vec!["modify.txt".to_owned()]);
    assert!(paths.is_empty());
    let error = diff::diff(
        &repo,
        b.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &commits,
            paths: &paths,
            ..DiffOptions::default()
        },
    )
    .unwrap_err();
    assert!(matches!(error, Error::UnsupportedRepository(_)));

    for dir in [a.path(), b.path()] {
        write(dir, OsStr::new("main"), b"file named like the branch\n");
    }
    let ambiguous = [OsString::from("main")];
    let error = diff::resolve_diff_args(&repo, b.path(), &ambiguous, &[], false).unwrap_err();
    assert!(matches!(error, Error::UnsupportedRepository(_)));
    assert!(error.to_string().contains("both revision and filename"));
    let git_error = git_cmd(a.path(), &[OsStr::new("diff"), OsStr::new("main")]);
    assert!(!git_error.status.success());

    let unknown = [OsString::from("no-such-thing")];
    let error = diff::resolve_diff_args(&repo, b.path(), &unknown, &[], false).unwrap_err();
    assert!(matches!(error, Error::UnsupportedRepository(_)));
    assert!(error.to_string().contains("unknown revision or path"));
    let git_error = git_cmd(a.path(), &[OsStr::new("diff"), OsStr::new("no-such-thing")]);
    assert!(!git_error.status.success());
}

#[test]
fn crlf_files_are_normalized_before_comparison() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for dir in [a.path(), b.path()] {
        init(dir);
        git_plain(dir, &["config", "core.autocrlf", "true"]);
        write(dir, OsStr::new("crlf.txt"), b"one\ntwo\n");
        git_plain(dir, &["add", "crlf.txt"]);
        git_plain(dir, &["commit", "--quiet", "-m", "base"]);
        write(dir, OsStr::new("crlf.txt"), b"one\r\ntwo\r\n");
    }
    let expected = git(a.path(), &["diff"]);
    let actual = core_diff(
        b.path(),
        b.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected);
    assert!(actual.is_empty(), "CRLF-only edits must be normalized away");
    write(a.path(), OsStr::new("crlf.txt"), b"ONE\r\ntwo\r\n");
    write(b.path(), OsStr::new("crlf.txt"), b"ONE\r\ntwo\r\n");
    let expected = git(a.path(), &["diff"]);
    let actual = core_diff(
        b.path(),
        b.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    assert_eq!(actual, expected);
}

#[test]
fn abbreviated_object_ids_resolve_loose_and_packed_and_refuse_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path());
    write(dir.path(), OsStr::new("f"), b"one\n");
    git_plain(dir.path(), &["add", "f"]);
    git_plain(dir.path(), &["commit", "--quiet", "-m", "base"]);
    let head = String::from_utf8(git_plain(dir.path(), &["rev-parse", "HEAD"])).unwrap();
    let head = head.trim();

    let repo = LocalRepository::discover(dir.path()).unwrap();
    for len in [4, 7, 12, 39] {
        let prefix = &head[..len];
        let actual = show::show(&repo, Some(prefix)).unwrap();
        let expected = git_plain(dir.path(), &["show", head]);
        assert_eq!(actual, expected, "prefix {prefix}");
    }
    git_plain(dir.path(), &["gc", "--quiet", "--prune=now"]);
    let packed = show::show(&repo, Some(&head[..8])).unwrap();
    assert_eq!(packed, git_plain(dir.path(), &["show", head]));

    // Create enough distinct loose blobs for a birthday collision in the 4-hex prefix space.
    let mut by_prefix = std::collections::BTreeMap::new();
    let mut ambiguous = None;
    for index in 0..1200 {
        let input = format!("collision candidate {index}\n");
        let mut child = Command::new("git")
            .args(["hash-object", "-w", "--stdin"])
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let oid = String::from_utf8(output.stdout).unwrap();
        let prefix = oid[..4].to_owned();
        if let Some(first) = by_prefix.insert(prefix.clone(), oid.trim().to_owned())
            && first != oid.trim()
        {
            ambiguous = Some(prefix);
            break;
        }
    }
    let prefix = ambiguous.expect("two objects with a shared four-digit prefix");
    let error = show::show(&repo, Some(&prefix)).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(_)),
        "unexpected error: {error:?}"
    );
    assert!(error.to_string().contains("ambiguous object ID prefix"));
}

#[test]
fn show_commit_tag_tree_and_blob_match_git() {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for dir in [a.path(), b.path()] {
        init(dir);
        write(dir, OsStr::new("f.txt"), b"one\ntwo\n");
        git_plain(dir, &["add", "f.txt"]);
        git_plain(dir, &["commit", "--quiet", "-m", "root commit"]);
        write(dir, OsStr::new("f.txt"), b"one\ntwo edited\n");
        git_plain(dir, &["add", "f.txt"]);
        git_plain(dir, &["commit", "--quiet", "-m", "second commit"]);
        git_plain(dir, &["tag", "-a", "-m", "tag message here", "mytag"]);
    }
    let repo = LocalRepository::discover(b.path()).unwrap();
    let tree = String::from_utf8(git_plain(b.path(), &["rev-parse", "HEAD^{tree}"])).unwrap();
    let blob = String::from_utf8(git_plain(b.path(), &["rev-parse", "HEAD:f.txt"])).unwrap();
    for (label, rev) in [
        ("default", None),
        ("head", Some("HEAD")),
        ("tag", Some("mytag")),
        ("tree-oid", Some(tree.trim())),
        ("tree-rev", Some("HEAD^{tree}")),
        ("blob-oid", Some(blob.trim())),
        ("blob-path", Some("HEAD:f.txt")),
    ] {
        let actual = show::show(&repo, rev).unwrap();
        let mut args = vec!["show"];
        if let Some(rev) = rev {
            args.push(rev);
        }
        let expected = git_plain(a.path(), &args);
        assert_eq!(actual, expected, "{label}");
    }

    // Annotated tags pointing at non-commit objects print their target inline.
    for dir in [a.path(), b.path()] {
        git_plain(
            dir,
            &["tag", "-a", "-m", "blob tag", "blob-tag", "HEAD:f.txt"],
        );
        git_plain(
            dir,
            &["tag", "-a", "-m", "tree tag", "tree-tag", "HEAD^{tree}"],
        );
    }
    for rev in ["blob-tag", "tree-tag"] {
        let actual = show::show(&repo, Some(rev)).unwrap();
        let expected = git_plain(a.path(), &["show", rev]);
        assert_eq!(actual, expected, "annotated tag {rev}");
    }

    // Merges print the header only (documented deviation from Git's combined diff).
    for dir in [a.path(), b.path()] {
        git_plain(dir, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
        write(dir, OsStr::new("s.txt"), b"side\n");
        git_plain(dir, &["add", "s.txt"]);
        git_plain(dir, &["commit", "--quiet", "-m", "side"]);
        git_plain(dir, &["checkout", "--quiet", "main"]);
        git_plain(
            dir,
            &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
        );
    }
    let actual = show::show(&repo, Some("HEAD")).unwrap();
    let expected = git_plain(a.path(), &["show", "HEAD"]);
    assert_eq!(actual, expected);
    assert!(!String::from_utf8_lossy(&actual).contains("diff --git"));
}

#[test]
fn diff_and_show_refuse_unsupported_states_before_reading() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path());
    let repo = LocalRepository::discover(dir.path()).unwrap();

    let error = show::show(&repo, None).unwrap_err();
    assert!(matches!(error, Error::UnsupportedRepository(_)));
    assert!(error.to_string().contains("does not have any commits yet"));

    let error = show::show(&repo, Some("HEAD~1")).unwrap_err();
    assert!(matches!(error, Error::UnsupportedRepository(_)));

    let three = ["a".to_owned(), "b".to_owned(), "c".to_owned()];
    let error = diff::diff(
        &repo,
        dir.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &three,
            paths: &[],
            ..DiffOptions::default()
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("at most two commits"));

    let two = ["a".to_owned(), "b".to_owned()];
    let error = diff::diff(
        &repo,
        dir.path(),
        &DiffOptions {
            staged: true,
            stat: false,
            commits: &two,
            paths: &[],
            ..DiffOptions::default()
        },
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("--staged accepts at most one commit")
    );

    let outside = [OsString::from("../outside")];
    let error = diff::diff(
        &repo,
        dir.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &outside,
            ..DiffOptions::default()
        },
    )
    .unwrap_err();
    assert!(matches!(error, Error::UnsupportedRepository(_)));
}

#[test]
fn random_patch_applies_cleanly_and_produces_the_target_bytes() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path());
    let mut seed = 42_u64;
    let mut next = || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) as usize
    };
    let base: Vec<String> = (0..200)
        .map(|i| format!("line {i} alpha beta gamma\n"))
        .collect();
    let mut target = base.clone();
    for _ in 0..60 {
        let start = next() % target.len();
        let end = (start + 1 + next() % 8).min(target.len());
        match next() % 3 {
            0 => {
                target.drain(start..end);
            }
            1 => {
                let inserted: Vec<String> = (start..end)
                    .map(|i| format!("inserted {}\n", next().saturating_mul(i + 1)))
                    .collect();
                target.splice(start..start, inserted);
            }
            _ => {
                let changed: Vec<String> =
                    (start..end).map(|i| format!("modified {i}\n")).collect();
                target.splice(start..end, changed);
            }
        }
    }
    write(dir.path(), OsStr::new("big.txt"), base.concat().as_bytes());
    git_plain(dir.path(), &["add", "big.txt"]);
    git_plain(dir.path(), &["commit", "--quiet", "-m", "base"]);
    write(
        dir.path(),
        OsStr::new("big.txt"),
        target.concat().as_bytes(),
    );

    let patch = core_diff(
        dir.path(),
        dir.path(),
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    let scratch = tempfile::tempdir().unwrap();
    write(
        scratch.path(),
        OsStr::new("big.txt"),
        base.concat().as_bytes(),
    );
    for extra in [vec!["--check"], Vec::new()] {
        let mut args = vec!["apply"];
        args.extend(extra.iter().copied());
        args.push("-");
        let mut child = Command::new("git")
            .args(&args)
            .current_dir(scratch.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&patch).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        fs::read(scratch.path().join("big.txt")).unwrap(),
        target.concat().as_bytes()
    );
}

#[test]
fn read_only_commands_never_create_recovery_metadata() {
    let dir = tempfile::tempdir().unwrap();
    base_fixture(dir.path());
    mutate(dir.path());
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let before = show::show(&repo, Some("HEAD")).unwrap();
    let _ = core_diff(
        dir.path(),
        dir.path(),
        &DiffOptions {
            staged: false,
            stat: true,
            commits: &[],
            paths: &[],
            ..DiffOptions::default()
        },
    );
    assert!(!dir.path().join(".git/git2").exists());
    let objects = ObjectStore::open(dir.path()).unwrap();
    let head = String::from_utf8(git_plain(dir.path(), &["rev-parse", "HEAD"])).unwrap();
    let head = git2_core::object::GitOid::from_hex(head.trim().as_bytes()).unwrap();
    assert_eq!(objects.read(head).unwrap().kind, ObjectKind::Commit);
    assert_eq!(before, git_plain(dir.path(), &["show", "HEAD"]));
}

#[test]
fn show_and_diff_expand_identical_subtrees_at_each_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    for folder in ["a", "b"] {
        fs::create_dir(root.join(folder)).unwrap();
        fs::write(root.join(folder).join("same"), b"same\n").unwrap();
    }
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "shared tree"]);
    let repo = LocalRepository::discover(root).unwrap();
    let shown = show::show(&repo, Some("HEAD")).unwrap();
    for header in [
        b"diff --git a/a/same b/a/same",
        b"diff --git a/b/same b/b/same",
    ] {
        assert!(shown.windows(header.len()).any(|window| window == header));
    }
    let options = DiffOptions {
        staged: true,
        stat: false,
        commits: &[],
        paths: &[],
        ..DiffOptions::default()
    };
    assert!(diff::diff(&repo, root, &options).unwrap().is_empty());
}

#[test]
fn literal_diff_reads_only_requested_blob_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    fs::create_dir(root.join("unrelated")).unwrap();
    fs::write(root.join("unrelated/data"), b"unrelated\n").unwrap();
    fs::write(root.join("wanted"), b"before\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-qm", "base"]);
    let oid = git(root, &["rev-parse", "HEAD:unrelated/data"]);
    let oid = std::str::from_utf8(&oid).unwrap().trim();
    fs::remove_file(root.join(".git/objects").join(&oid[..2]).join(&oid[2..])).unwrap();
    fs::write(root.join("wanted"), b"after\n").unwrap();
    let repo = LocalRepository::discover(root).unwrap();
    let paths = [OsString::from("wanted")];
    let options = DiffOptions {
        staged: false,
        stat: false,
        commits: &[],
        paths: &paths,
        ..DiffOptions::default()
    };
    assert_eq!(
        diff::diff(&repo, root, &options).unwrap(),
        git(root, &["diff", "--", "wanted"])
    );
    let report = diff::diff_stat(&repo, root, &options).unwrap();
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.files[0].path, "wanted");
    assert!(
        diff::diff(
            &repo,
            root,
            &DiffOptions {
                paths: &[],
                ..options
            }
        )
        .is_err()
    );

    git(root, &["add", "wanted"]);
    let staged = DiffOptions {
        staged: true,
        ..options
    };
    assert_eq!(
        diff::diff(&repo, root, &staged).unwrap(),
        git(root, &["diff", "--cached", "--", "wanted"])
    );
}

#[test]
fn add_and_diff_honor_core_filemode() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    git(root, &["config", "core.filemode", "false"]);
    let path = root.join("script");
    fs::write(&path, b"script\n").unwrap();
    git(root, &["add", "script"]);
    git(root, &["commit", "-qm", "base"]);
    let repo = LocalRepository::discover(root).unwrap();
    repo.adopt(git2_core::repository::AdoptOptions::default())
        .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    let options = DiffOptions {
        staged: false,
        stat: false,
        commits: &[],
        paths: &[],
        ..DiffOptions::default()
    };
    assert!(diff::diff(&repo, root, &options).unwrap().is_empty());
    git2_core::stage::apply(&repo, root, false, &[OsString::from("script")]).unwrap();
    assert!(git(root, &["diff", "--cached"]).is_empty());

    git(root, &["update-index", "--chmod=+x", "script"]);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let staged = git(root, &["ls-files", "--stage", "script"]);
    git2_core::stage::apply(&repo, root, false, &[OsString::from("script")]).unwrap();
    assert_eq!(git(root, &["ls-files", "--stage", "script"]), staged);
}
