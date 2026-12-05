use std::ffi::OsString;
use std::fmt::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::repository::LocalRepository;
use git2_core::status::StatusOptions;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("Git must be installed for status tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// A Git `-M` flag paired with the similarity fraction it must parse to.
#[derive(Debug, Clone, Copy)]
struct Threshold<'a> {
    flag: &'a str,
    fraction: f32,
}

const fn threshold(flag: &str, fraction: f32) -> Threshold<'_> {
    Threshold { flag, fraction }
}

fn git_status(
    directory: &Path,
    nul: bool,
    renames: bool,
    threshold: Option<Threshold<'_>>,
) -> Vec<u8> {
    let mut args: Vec<String> = if renames {
        vec!["-c".to_owned(), "status.renames=true".to_owned()]
    } else {
        vec!["-c".to_owned(), "diff.renames=false".to_owned()]
    };
    args.extend(
        ["status", "--porcelain=v1", "--untracked-files=all"]
            .iter()
            .map(|arg| (*arg).to_owned()),
    );
    if nul {
        args.push("-z".to_owned());
    }
    if renames {
        match threshold {
            None => args.push("-M".to_owned()),
            Some(value) => args.push(value.flag.to_owned()),
        }
    }
    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
    git(directory, &borrowed).stdout
}

fn git_status_plain(directory: &Path, renames: bool) -> Vec<u8> {
    if renames {
        git(
            directory,
            &[
                "-c",
                "status.renames=true",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "-M",
            ],
        )
        .stdout
    } else {
        git(
            directory,
            &[
                "-c",
                "diff.renames=false",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
            ],
        )
        .stdout
    }
}

fn git2_status(
    directory: &Path,
    nul: bool,
    find_renames: bool,
    threshold: Option<Threshold<'_>>,
) -> Vec<u8> {
    let options = StatusOptions {
        find_renames,
        rename_threshold: threshold.map(|value| value.fraction),
        ..StatusOptions::default()
    };
    LocalRepository::discover(directory)
        .unwrap()
        .status_with_options(options)
        .unwrap()
        .porcelain_v1(nul)
}

fn base_repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    std::fs::write(directory.path().join("a.txt"), b"line one\n".repeat(100)).unwrap();
    git(directory.path(), &["add", "a.txt"]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    directory
}

fn reset(directory: &Path) {
    git(directory, &["reset", "--quiet", "--hard", "HEAD"]);
}

#[test]
fn pure_staged_rename_matches_git_in_both_forms() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), false, true, None),
        git_status_plain(directory.path(), true)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        b"R  b.txt\0a.txt\0"
    );
}

#[test]
fn combined_rm_state_matches_git() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);
    std::fs::write(
        directory.path().join("b.txt"),
        b"line one\nextra line\n".repeat(100),
    )
    .unwrap();

    let actual = git2_status(directory.path(), true, true, None);
    assert_eq!(actual, git_status(directory.path(), true, true, None));
    assert!(actual.starts_with(b"RM b.txt\0a.txt\0"), "{actual:?}");
}

#[test]
fn rename_with_edit_above_and_below_threshold_matches_git() {
    let directory = base_repository();
    std::fs::copy(
        directory.path().join("a.txt"),
        directory.path().join("b.txt"),
    )
    .unwrap();
    std::fs::remove_file(directory.path().join("a.txt")).unwrap();
    // Change one of 100 lines (~99% similar).
    let mut content = std::fs::read(directory.path().join("b.txt")).unwrap();
    content.splice(0..9, b"CHANGED\n".iter().copied());
    std::fs::write(directory.path().join("b.txt"), &content).unwrap();
    git(directory.path(), &["add", "-A"]);

    for threshold in [
        None,
        Some(threshold("-M50%", 0.5)),
        Some(threshold("-M90%", 0.9)),
        Some(threshold("-M100%", 1.0)),
    ] {
        assert_eq!(
            git2_status(directory.path(), true, true, threshold),
            git_status(directory.path(), true, true, threshold),
            "threshold {threshold:?}"
        );
    }
    // A 100% threshold only detects exact renames, so this edit is a delete/add pair.
    assert_eq!(
        git2_status(directory.path(), true, true, Some(threshold("-M100%", 1.0))),
        b"D  a.txt\0A  b.txt\0"
    );

    // Below a 90% threshold, Git and git2 both split the rename.
    reset(directory.path());
    std::fs::write(
        directory.path().join("b.txt"),
        b"totally different\n".repeat(100),
    )
    .unwrap();
    std::fs::remove_file(directory.path().join("a.txt")).unwrap();
    git(directory.path(), &["add", "-A"]);
    let ninety = Some(threshold("-M90%", 0.9));
    assert_eq!(
        git2_status(directory.path(), true, true, ninety),
        git_status(directory.path(), true, true, ninety)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, ninety),
        b"D  a.txt\0A  b.txt\0"
    );
}

#[test]
fn exact_rename_matches_git_at_100_percent() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);
    let exact = Some(threshold("-M100%", 1.0));
    assert_eq!(
        git2_status(directory.path(), true, true, exact),
        git_status(directory.path(), true, true, exact)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, exact),
        b"R  b.txt\0a.txt\0"
    );
}

#[test]
fn rename_into_new_directory_matches_git() {
    let directory = base_repository();
    std::fs::create_dir(directory.path().join("deep")).unwrap();
    git(directory.path(), &["mv", "a.txt", "deep/renamed.txt"]);
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        b"R  deep/renamed.txt\0a.txt\0"
    );
}

#[test]
fn multiple_rename_candidates_match_git() {
    let directory = base_repository();
    std::fs::write(directory.path().join("x.txt"), b"other line\n".repeat(100)).unwrap();
    std::fs::write(directory.path().join("z.txt"), b"unique\n").unwrap();
    git(directory.path(), &["add", "x.txt", "z.txt"]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "candidates",
        ],
    );
    git(directory.path(), &["mv", "a.txt", "one.txt"]);
    git(directory.path(), &["mv", "x.txt", "two.txt"]);

    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        b"R  one.txt\0a.txt\0R  two.txt\0x.txt\0"
    );
}

#[test]
fn byte_unsafe_rename_paths_match_git_in_both_forms() {
    let directory = base_repository();
    let source = OsString::from("with space\ttab\nnewline.bin");
    std::fs::rename(
        directory.path().join("a.txt"),
        directory.path().join(&source),
    )
    .unwrap();
    git(directory.path(), &["add", "-A"]);

    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), false, true, None),
        git_status_plain(directory.path(), true)
    );

    reset(directory.path());
    let raw_dest = OsString::from_vec(vec![b'n', b'e', b'w', 0xfe, b'.', b'b', b'i', b'n']);
    std::fs::rename(
        directory.path().join("a.txt"),
        directory.path().join(&raw_dest),
    )
    .unwrap();
    git(directory.path(), &["add", "-A"]);
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), false, true, None),
        git_status_plain(directory.path(), true)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        b"R  new\xfe.bin\0a.txt\0"
    );
}

#[test]
fn rename_paths_with_spaces_are_quoted_in_plain_output() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "new name.txt"]);

    let actual = git2_status(directory.path(), false, true, None);
    assert_eq!(actual, git_status_plain(directory.path(), true));
    assert_eq!(actual, b"R  a.txt -> \"new name.txt\"\n");
}

#[test]
fn non_rename_paths_are_quoted_in_plain_output() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    let spaced = OsString::from("with space.txt");
    let tabbed = OsString::from("with\ttab.txt");
    let non_utf8 = OsString::from_vec(vec![b'r', b'a', b'w', 0xff, b'.', b'b', b'i', b'n']);
    for name in [&spaced, &tabbed, &non_utf8] {
        std::fs::write(directory.path().join(name), b"base\n").unwrap();
    }
    git(directory.path(), &["add", "-A"]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );

    std::fs::write(directory.path().join(&spaced), b"staged\n").unwrap();
    git(directory.path(), &["add", "-A"]);
    std::fs::write(directory.path().join(&spaced), b"unstaged too\n").unwrap();
    std::fs::write(directory.path().join(&tabbed), b"changed\n").unwrap();
    std::fs::remove_file(directory.path().join(&non_utf8)).unwrap();
    std::fs::write(directory.path().join("untracked\nname.txt"), b"junk\n").unwrap();

    for find_renames in [false, true] {
        let expected = git_status_plain(directory.path(), find_renames);
        let actual = git2_status(directory.path(), false, find_renames, None);
        assert_eq!(actual, expected, "find_renames={find_renames}");
    }

    let actual = git2_status(directory.path(), false, false, None);
    let text = String::from_utf8(actual).unwrap();
    assert!(text.contains("MM \"with space.txt\"\n"), "{text}");
    assert!(text.contains(" M \"with\\ttab.txt\"\n"), "{text}");
    assert!(text.contains(" D \"raw\\377.bin\"\n"), "{text}");
    assert!(text.contains("?? \"untracked\\nname.txt\"\n"), "{text}");
}

#[test]
fn rename_plus_unrelated_untracked_files_match_git() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);
    std::fs::write(directory.path().join("untracked.txt"), b"junk\n").unwrap();
    std::fs::create_dir(directory.path().join("dir")).unwrap();
    std::fs::write(directory.path().join("dir/nested.txt"), b"nested\n").unwrap();

    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        b"R  b.txt\0a.txt\0?? dir/nested.txt\0?? untracked.txt\0"
    );
}

#[test]
fn threshold_flag_variants_match_git_oracle() {
    let directory = base_repository();
    std::fs::copy(
        directory.path().join("a.txt"),
        directory.path().join("b.txt"),
    )
    .unwrap();
    std::fs::remove_file(directory.path().join("a.txt")).unwrap();
    git(directory.path(), &["add", "-A"]);

    // Exact rename: every threshold spelling agrees with Git.
    for value in [
        None,
        Some(threshold("-M1%", 0.01)),
        Some(threshold("-M50%", 0.5)),
        Some(threshold("-M90%", 0.9)),
        Some(threshold("-M100%", 1.0)),
    ] {
        assert_eq!(
            git2_status(directory.path(), true, true, value),
            git_status(directory.path(), true, true, value),
            "threshold {value:?}"
        );
    }
}

#[test]
fn git_score_spellings_match_git_for_partial_similarity() {
    // Git parses bare digits as a fraction: -M9=90%, -M5=50%, -M100=10%,
    // -M1=10%, -M.9=90%; only -M100% means exactly 100%.
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    let mut original = String::new();
    for index in 0..100 {
        writeln!(original, "line {index}").unwrap();
    }
    std::fs::write(directory.path().join("a.txt"), original.as_bytes()).unwrap();
    git(directory.path(), &["add", "a.txt"]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );

    // Keep the first 30 lines; the rest are unrelated, so similarity is ~30%.
    let changed: String = (0..30)
        .map(|index| format!("line {index}\n"))
        .chain((0..70).map(|index| format!("other {index}\n")))
        .collect();
    std::fs::write(directory.path().join("b.txt"), changed.as_bytes()).unwrap();
    std::fs::remove_file(directory.path().join("a.txt")).unwrap();
    git(directory.path(), &["add", "-A"]);

    for value in [
        threshold("-M9", 0.9),
        threshold("-M5", 0.5),
        threshold("-M100", 0.1),
        threshold("-M1", 0.1),
        threshold("-M100%", 1.0),
        threshold("-M.9", 0.9),
    ] {
        let expected = git_status(directory.path(), true, true, Some(value));
        let actual = git2_status(directory.path(), true, true, Some(value));
        assert_eq!(actual, expected, "flag {}", value.flag);
    }

    // The fixture must actually discriminate: 10% detects, 100% does not.
    let loose = git_status(directory.path(), true, true, Some(threshold("-M100", 0.1)));
    let exact = git_status(directory.path(), true, true, Some(threshold("-M100%", 1.0)));
    assert!(loose.starts_with(b"R  "), "{loose:?}");
    assert!(!exact.starts_with(b"R  "), "{exact:?}");
}

#[test]
fn without_find_renames_keeps_the_diff_renames_false_oracle() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    let expected = git_status(directory.path(), true, false, None);
    assert_eq!(git2_status(directory.path(), true, false, None), expected);
    assert_eq!(expected, b"D  a.txt\0A  b.txt\0");
}

#[test]
fn plain_worktree_rename_is_not_reported_as_a_rename() {
    // Git only detects renames between HEAD and the index; a worktree rename of a
    // tracked file to an untracked path stays a deletion plus an untracked file.
    let directory = base_repository();
    std::fs::rename(
        directory.path().join("a.txt"),
        directory.path().join("b.txt"),
    )
    .unwrap();

    assert_eq!(
        git2_status(directory.path(), true, true, None),
        git_status(directory.path(), true, true, None)
    );
    assert_eq!(
        git2_status(directory.path(), true, true, None),
        b" D a.txt\0?? b.txt\0"
    );
}

#[test]
fn diff_renames_true_oracle_also_matches_with_find_renames() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    let expected = git(
        directory.path(),
        &[
            "-c",
            "diff.renames=true",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
            "-z",
            "-M",
        ],
    )
    .stdout;
    assert_eq!(git2_status(directory.path(), true, true, None), expected);
}
