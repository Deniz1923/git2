use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::diff::{self, DiffAlgorithm, DiffFormat, DiffOptions, RewriteMode, WordDiffMode};
use git2_core::repository::LocalRepository;
use git2_core::show::{self, ShowOptions};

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
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let args: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let output = git_cmd(path, &args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_os(path: &Path, args: &[&OsStr]) -> Vec<u8> {
    let output = git_cmd(path, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn init(path: &Path) {
    git(path, &["init", "--quiet", "-b", "main"]);
}

fn write(path: &Path, name: &OsStr, bytes: &[u8]) {
    fs::write(path.join(name), bytes).unwrap();
}

fn core_diff(path: &Path, options: &DiffOptions<'_>) -> Vec<u8> {
    let repo = LocalRepository::discover(path).unwrap();
    diff::diff(&repo, path, options).unwrap()
}

fn core_show(path: &Path, object: Option<&str>, options: &ShowOptions<'_>) -> Vec<u8> {
    let repo = LocalRepository::discover(path).unwrap();
    show::show_with(&repo, object, options).unwrap()
}

fn base_repo(path: &Path) {
    init(path);
    write(
        path,
        OsStr::new("old.txt"),
        b"line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n",
    );
    write(
        path,
        OsStr::new("src.txt"),
        b"alpha\nbeta\ngamma\ndelta\nepsilon\n",
    );
    write(path, OsStr::new("plain.txt"), b"one\ntwo\nthree\n");
    git(path, &["add", "-A"]);
    git(path, &["commit", "--quiet", "-m", "base"]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn rename_copy_and_threshold_outputs_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    base_repo(root);
    git(root, &["mv", "old.txt", "new.txt"]);
    write(
        root,
        OsStr::new("new.txt"),
        b"line1\nline2 changed\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n",
    );
    fs::copy(root.join("src.txt"), root.join("copy.txt")).unwrap();
    write(
        root,
        OsStr::new("copy2.txt"),
        b"alpha\nbeta\ngamma CHANGED\ndelta\nepsilon\n",
    );
    git(root, &["add", "-A"]);

    for (args, options) in [
        (
            vec!["diff", "--cached", "-M"],
            DiffOptions {
                staged: true,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M50%"],
            DiffOptions {
                staged: true,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M90%"],
            DiffOptions {
                staged: true,
                renames: RewriteMode::Renames,
                rename_threshold: Some(0.9),
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "--no-renames"],
            DiffOptions {
                staged: true,
                renames: RewriteMode::Off,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-C", "--find-copies-harder"],
            DiffOptions {
                staged: true,
                renames: RewriteMode::CopiesHarder,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M", "--name-status"],
            DiffOptions {
                staged: true,
                format: DiffFormat::NameStatus,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M", "--numstat"],
            DiffOptions {
                staged: true,
                format: DiffFormat::Numstat,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M", "--raw"],
            DiffOptions {
                staged: true,
                format: DiffFormat::Raw,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M", "--summary"],
            DiffOptions {
                staged: true,
                summary: true,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "-M", "--stat"],
            DiffOptions {
                staged: true,
                stat: true,
                patch: false,
                ..DiffOptions::default()
            },
        ),
    ] {
        let expected = git(root, &args);
        let actual = core_diff(root, &options);
        assert_eq!(
            actual,
            expected,
            "args {args:?}: {}",
            String::from_utf8_lossy(&actual)
        );
    }
}

#[test]
fn diff_renames_config_is_honored_by_the_core_api() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    base_repo(root);
    git(root, &["config", "diff.renames", "false"]);
    git(root, &["mv", "old.txt", "renamed.txt"]);
    git(root, &["add", "-A"]);
    let expected = git(root, &["diff", "--cached"]);
    let options = DiffOptions {
        staged: true,
        ..DiffOptions::default()
    };
    assert_eq!(core_diff(root, &options), expected);
    assert!(!String::from_utf8_lossy(&expected).contains("rename from"));
}

#[test]
fn binary_detection_and_formats_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    write(root, OsStr::new(".gitattributes"), b"*.bin -diff\n");
    write(root, OsStr::new("nul.dat"), b"\x00one");
    write(root, OsStr::new("declared.bin"), b"text before\n");
    write(root, OsStr::new("plain.txt"), b"one\ntwo\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, OsStr::new("nul.dat"), b"\x00two");
    write(root, OsStr::new("declared.bin"), b"text after\n");
    write(root, OsStr::new("plain.txt"), b"one\ntwo\nthree\n");

    for (args, options) in [
        (
            vec!["diff"],
            DiffOptions {
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--stat"],
            DiffOptions {
                stat: true,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--numstat"],
            DiffOptions {
                format: DiffFormat::Numstat,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--raw"],
            DiffOptions {
                format: DiffFormat::Raw,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--word-diff=plain"],
            DiffOptions {
                word_diff: WordDiffMode::Plain,
                ..DiffOptions::default()
            },
        ),
    ] {
        let expected = git(root, &args);
        let actual = core_diff(root, &options);
        assert_eq!(actual, expected, "args {args:?}");
    }
    let numstat = git(root, &["diff", "--numstat"]);
    assert!(numstat.windows(4).any(|window| window == b"-\t-\t"));
}

#[test]
fn word_diff_plain_porcelain_and_regex_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    write(
        root,
        OsStr::new("words.txt"),
        b"The quick brown fox\njumps over the lazy dog\nsecond line here\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(
        root,
        OsStr::new("words.txt"),
        b"The slow brown fox\njumps over the lazy cat\nsecond line here\nnew line\n",
    );
    for (args, options) in [
        (
            vec!["diff", "--word-diff=plain"],
            DiffOptions {
                word_diff: WordDiffMode::Plain,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--word-diff=porcelain"],
            DiffOptions {
                word_diff: WordDiffMode::Porcelain,
                ..DiffOptions::default()
            },
        ),
        (
            vec![
                "diff",
                "--word-diff=plain",
                "--word-diff-regex=[^[:space:]]+",
            ],
            DiffOptions {
                word_diff: WordDiffMode::Plain,
                word_diff_regex: Some("[^[:space:]]+"),
                ..DiffOptions::default()
            },
        ),
    ] {
        let expected = git(root, &args);
        let actual = core_diff(root, &options);
        assert_eq!(actual, expected, "args {args:?}");
    }
}

#[test]
fn unified_context_and_summary_formats_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    base_repo(root);
    write(
        root,
        OsStr::new("old.txt"),
        b"line1 changed\nline2\nline3\nline4\nline5\nline6\nline7\nline8\nline9\nline10\n",
    );
    for (args, options) in [
        (
            vec!["diff", "-U0"],
            DiffOptions {
                unified: 0,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "-U10"],
            DiffOptions {
                unified: 10,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--shortstat"],
            DiffOptions {
                shortstat: true,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--name-only"],
            DiffOptions {
                format: DiffFormat::NameOnly,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--raw"],
            DiffOptions {
                format: DiffFormat::Raw,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--minimal"],
            DiffOptions {
                algorithm: DiffAlgorithm::Minimal,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--histogram"],
            DiffOptions {
                algorithm: DiffAlgorithm::Histogram,
                ..DiffOptions::default()
            },
        ),
    ] {
        let expected = git(root, &args);
        let actual = core_diff(root, &options);
        assert_eq!(actual, expected, "args {args:?}");
    }
}

#[test]
fn commit_range_diffs_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    base_repo(root);
    write(root, OsStr::new("plain.txt"), b"one\ntwo\nthree\nfour\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "second"]);

    let commits = ["HEAD~1".to_owned(), "HEAD".to_owned()];
    let options = DiffOptions {
        commits: &commits,
        ..DiffOptions::default()
    };
    assert_eq!(
        core_diff(root, &options),
        git(root, &["diff", "HEAD~1", "HEAD"])
    );

    let one = ["HEAD~1".to_owned()];
    let options = DiffOptions {
        commits: &one,
        ..DiffOptions::default()
    };
    assert_eq!(core_diff(root, &options), git(root, &["diff", "HEAD~1"]));
}

#[test]
fn merge_show_combined_separate_and_first_parent_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    write(root, OsStr::new("a.txt"), b"one\ntwo\nthree\nfour\nfive\n");
    write(root, OsStr::new("c.txt"), b"common\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    git(root, &["checkout", "--quiet", "-b", "side"]);
    write(root, OsStr::new("a.txt"), b"one\nSIDE\nthree\nfour\nfive\n");
    write(root, OsStr::new("s.txt"), b"sideonly\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "side"]);
    git(root, &["checkout", "--quiet", "main"]);
    write(root, OsStr::new("a.txt"), b"one\nMAIN\nthree\nfour\nfive\n");
    write(root, OsStr::new("m.txt"), b"mainonly\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "main"]);
    let _ = git_cmd(root, &[OsStr::new("merge"), OsStr::new("side")]);
    write(
        root,
        OsStr::new("a.txt"),
        b"one\nRESOLVED\nthree\nfour\nfive\n",
    );
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "merge resolved"]);

    let default = ShowOptions::default();
    assert_eq!(
        core_show(root, Some("HEAD"), &default),
        git(root, &["show", "HEAD"])
    );

    let separate = ShowOptions {
        separate: true,
        ..ShowOptions::default()
    };
    assert_eq!(
        core_show(root, Some("HEAD"), &separate),
        git(root, &["show", "-m", "HEAD"])
    );

    let first_parent = ShowOptions {
        first_parent: true,
        ..ShowOptions::default()
    };
    assert_eq!(
        core_show(root, Some("HEAD"), &first_parent),
        git(root, &["show", "--first-parent", "HEAD"])
    );

    let no_patch = ShowOptions {
        no_patch: true,
        ..ShowOptions::default()
    };
    assert_eq!(
        core_show(root, Some("HEAD"), &no_patch),
        git(root, &["show", "--no-patch", "HEAD"])
    );

    let oneline = ShowOptions {
        oneline: true,
        ..ShowOptions::default()
    };
    assert_eq!(
        core_show(root, Some("HEAD"), &oneline),
        git(root, &["show", "--oneline", "HEAD"])
    );

    let format = ShowOptions {
        format: Some("%h %s"),
        ..ShowOptions::default()
    };
    assert_eq!(
        core_show(root, Some("HEAD"), &format),
        git(root, &["show", "--format=%h %s", "HEAD"])
    );
}

#[test]
fn byte_unsafe_rename_and_worktree_modes_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    let old = OsStr::from_bytes(b"raw_\xff old");
    let new = OsStr::from_bytes(b"raw_\xff new");
    write(root, old, b"alpha\nbeta\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    fs::rename(root.join(old), root.join(new)).unwrap();
    write(root, new, b"alpha\nbeta\ngamma\n");
    let mut add: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("-A")];
    git_os(root, &add);
    let mut expected_args: Vec<&OsStr> = vec![
        OsStr::new("diff"),
        OsStr::new("--cached"),
        OsStr::new("-M"),
        OsStr::new("--name-status"),
    ];
    let expected = git_os(root, &expected_args);
    let options = DiffOptions {
        staged: true,
        format: DiffFormat::NameStatus,
        patch: false,
        ..DiffOptions::default()
    };
    assert_eq!(core_diff(root, &options), expected);

    add = vec![OsStr::new("diff"), OsStr::new("--cached"), OsStr::new("-M")];
    expected_args = add;
    let expected = git_os(root, &expected_args);
    let options = DiffOptions {
        staged: true,
        ..DiffOptions::default()
    };
    assert_eq!(core_diff(root, &options), expected);

    // Unstaged and worktree modes keep the rename source in the patch header.
    write(root, new, b"alpha\nbeta\ngamma\ndelta\n");
    let expected = git(root, &["diff", "-M"]);
    let options = DiffOptions {
        ..DiffOptions::default()
    };
    assert_eq!(core_diff(root, &options), expected);
}

#[test]
#[allow(clippy::format_push_string)]
fn wide_stat_layout_matches_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    let long = "directory-with-a-fairly-long-name/file-name.rs";
    fs::create_dir_all(root.join("directory-with-a-fairly-long-name")).unwrap();
    let mut contents = String::new();
    for index in 0..700 {
        contents.push_str(&format!("line {index}\n"));
    }
    write(root, OsStr::new(long), contents.as_bytes());
    write(root, OsStr::new("short.txt"), b"one\ntwo\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);

    let mut grown = contents;
    for index in 0..900 {
        grown.push_str(&format!("added {index}\n"));
    }
    write(root, OsStr::new(long), grown.as_bytes());
    write(root, OsStr::new("short.txt"), b"one\ntwo\nthree\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "wide"]);

    let commits = ["HEAD~1".to_owned(), "HEAD".to_owned()];
    for (args, options) in [
        (
            vec!["diff", "--stat", "HEAD~1", "HEAD"],
            DiffOptions {
                stat: true,
                patch: false,
                commits: &commits,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--shortstat", "HEAD~1", "HEAD"],
            DiffOptions {
                shortstat: true,
                patch: false,
                commits: &commits,
                ..DiffOptions::default()
            },
        ),
    ] {
        let expected = git(root, &args);
        let actual = core_diff(root, &options);
        assert_eq!(
            actual,
            expected,
            "args {args:?}: {}",
            String::from_utf8_lossy(&actual)
        );
    }
}

#[test]
fn merge_show_omits_hunks_matching_a_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    write(root, OsStr::new("a.txt"), b"one\ntwo\nthree\n");
    write(root, OsStr::new("b.txt"), b"one\ntwo\nthree\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);

    git(root, &["checkout", "--quiet", "-b", "side"]);
    write(root, OsStr::new("a.txt"), b"one\nside\nthree\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "side"]);

    git(root, &["checkout", "--quiet", "main"]);
    write(root, OsStr::new("b.txt"), b"one\nmain\nthree\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "main"]);
    git(
        root,
        &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
    );

    let actual = core_show(root, Some("HEAD"), &ShowOptions::default());
    let expected = git(root, &["show", "HEAD"]);
    assert_eq!(
        actual,
        expected,
        "show merge: {}",
        String::from_utf8_lossy(&actual)
    );
    assert!(!actual.windows(9).any(|window| window == b"diff --cc"));
}

#[test]
#[allow(clippy::format_push_string)]
fn basename_and_rename_limit_matching_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    for index in 0..4 {
        let mut contents = String::new();
        for line in 0..100 {
            contents.push_str(&format!("line {line}\n"));
        }
        let path = root.join("old").join(format!("f{index}.txt"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
    }
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);

    for index in 0..4 {
        let old = root.join("old").join(format!("f{index}.txt"));
        let new = root.join("new").join(format!("g{index}.txt"));
        fs::create_dir_all(new.parent().unwrap()).unwrap();
        let mut contents = fs::read(&old).unwrap();
        contents.extend_from_slice(b"changed tail\n");
        fs::remove_file(&old).unwrap();
        fs::write(&new, contents).unwrap();
    }
    git(root, &["add", "-A"]);

    for (args, options) in [
        (
            vec!["diff", "--cached", "--name-status", "-M"],
            DiffOptions {
                staged: true,
                format: DiffFormat::NameStatus,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "--stat", "-M"],
            DiffOptions {
                staged: true,
                stat: true,
                patch: false,
                ..DiffOptions::default()
            },
        ),
        (
            vec!["diff", "--cached", "--numstat", "-M"],
            DiffOptions {
                staged: true,
                format: DiffFormat::Numstat,
                patch: false,
                ..DiffOptions::default()
            },
        ),
    ] {
        let expected = git(root, &args);
        let actual = core_diff(root, &options);
        assert_eq!(
            actual,
            expected,
            "args {args:?}: {}",
            String::from_utf8_lossy(&actual)
        );
    }

    git(root, &["config", "diff.renameLimit", "1"]);
    let expected = git(root, &["diff", "--cached", "--name-status", "-M"]);
    let actual = core_diff(
        root,
        &DiffOptions {
            staged: true,
            format: DiffFormat::NameStatus,
            patch: false,
            ..DiffOptions::default()
        },
    );
    assert_eq!(
        actual,
        expected,
        "limited rename detection: {}",
        String::from_utf8_lossy(&actual)
    );
}

#[test]
fn name_status_skips_unchanged_blobs_even_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root);
    write(root, OsStr::new("unchanged.txt"), b"unchanged payload\n");
    write(root, OsStr::new("wanted.txt"), b"before\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, OsStr::new("wanted.txt"), b"after\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "edit wanted"]);

    let oid = git(root, &["rev-parse", "HEAD:unchanged.txt"]);
    let oid = std::str::from_utf8(&oid).unwrap().trim();
    let object = root.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    fs::remove_file(object).unwrap();

    let commits = ["HEAD~1".to_owned(), "HEAD".to_owned()];
    let tree_options = DiffOptions {
        format: DiffFormat::NameStatus,
        patch: false,
        renames: RewriteMode::Off,
        commits: &commits,
        ..DiffOptions::default()
    };
    assert_eq!(
        core_diff(root, &tree_options),
        git(
            root,
            &["diff", "--name-status", "--no-renames", "HEAD~1", "HEAD"]
        )
    );

    write(root, OsStr::new("wanted.txt"), b"worktree\n");
    let worktree_options = DiffOptions {
        format: DiffFormat::NameStatus,
        patch: false,
        renames: RewriteMode::Off,
        ..DiffOptions::default()
    };
    assert_eq!(
        core_diff(root, &worktree_options),
        git(root, &["diff", "--name-status", "--no-renames"])
    );
}
