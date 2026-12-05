//! Differential pathspec coverage against real Git.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use git2_core::clean::{self, CleanOptions};
use git2_core::diff::{self, DiffOptions};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restore_path::{self, PathRestoreOptions};
use git2_core::status::StatusOptions;
use git2_core::{stage, undo};

fn git_cmd(directory: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("git must be installed")
}

fn git_raw(directory: &Path, args: &[&OsStr]) -> Vec<u8> {
    let output = git_cmd(directory, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(directory: &Path, args: &[&str]) -> Vec<u8> {
    let owned: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    git_raw(directory, &owned)
}

fn git_string(directory: &Path, args: &[&str]) -> String {
    String::from_utf8(git(directory, args)).unwrap()
}

fn init(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    git(directory, &["config", "user.name", "Test User"]);
    git(directory, &["config", "user.email", "test@example.invalid"]);
}

fn write_base(directory: &Path) {
    fs::create_dir_all(directory.join("src/nested")).unwrap();
    fs::create_dir_all(directory.join("dir")).unwrap();
    fs::create_dir_all(directory.join("sub")).unwrap();
    for (path, content) in [
        ("top.txt", b"top\n".as_slice()),
        ("README.md", b"readme\n"),
        ("src/lib.rs", b"lib\n"),
        ("src/nested/deep.rs", b"deep\n"),
        ("dir/d.txt", b"dir\n"),
        ("sub/root.rs", b"root\n"),
        ("a*b", b"literal\n"),
        (".gitignore", b"*.log\n"),
    ] {
        fs::write(directory.join(path), content).unwrap();
    }
    git(directory, &["add", "."]);
    git(directory, &["commit", "--quiet", "-m", "base"]);
}

fn twin() -> (tempfile::TempDir, tempfile::TempDir) {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    for directory in [left.path(), right.path()] {
        init(directory);
        write_base(directory);
    }
    (left, right)
}

fn reset(directory: &Path) {
    git(directory, &["reset", "--quiet", "--hard", "HEAD"]);
    git(directory, &["clean", "--quiet", "-fd"]);
}

fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn index(directory: &Path) -> Vec<u8> {
    git(directory, &["ls-files", "--stage", "-z"])
}

fn status_z(directory: &Path) -> Vec<u8> {
    git(
        directory,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
}

fn worktree_bytes(directory: &Path, path: &str) -> Option<Vec<u8>> {
    fs::read(directory.join(path)).ok()
}

/// Align a fixture to a fresh wall-clock second so stat writes stay in one whole second.
fn wait_for_next_second() {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let remaining =
        Duration::from_secs(1).saturating_sub(Duration::from_nanos(u64::from(now.subsec_nanos())));
    std::thread::sleep(remaining + Duration::from_millis(5));
}

fn prepare_changes(directory: &Path) {
    for path in [
        "top.txt",
        "src/lib.rs",
        "src/nested/deep.rs",
        "README.md",
        "dir/d.txt",
        "a*b",
    ] {
        fs::write(directory.join(path), b"changed\n").unwrap();
    }
    fs::write(directory.join("notes.txt"), b"notes\n").unwrap();
    fs::write(directory.join("src/new.rs"), b"new\n").unwrap();
    fs::write(directory.join("src/skip.md"), b"skip\n").unwrap();
}

#[test]
fn add_pathspec_magic_matches_git() {
    let (left, right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for (subdir, specs) in [
        ("", vec!["*.rs"]),
        ("", vec![":(glob)src/**/*.rs"]),
        ("", vec![":!*.md"]),
        ("", vec![":(literal)a*b"]),
        ("", vec![":(icase)SRC/LIB.RS"]),
        ("", vec!["dir"]),
        ("sub", vec![":/top.txt"]),
    ] {
        reset(left.path());
        reset(right.path());
        prepare_changes(left.path());
        prepare_changes(right.path());
        let cwd = left.path().join(subdir);
        let right_cwd = right.path().join(subdir);

        let left_specs = os_args(&specs);
        let mut git_specs = vec![OsStr::new("add"), OsStr::new("--")];
        git_specs.extend(left_specs.iter().map(OsString::as_os_str));
        let right_output = git_cmd(&right_cwd, &git_specs);
        assert!(
            right_output.status.success(),
            "git add {specs:?}: {}",
            String::from_utf8_lossy(&right_output.stderr)
        );
        stage::apply(&repo, &cwd, false, &left_specs).unwrap_or_else(|error| {
            panic!("git2 add {specs:?} from {cwd:?}: {error}");
        });

        assert_eq!(index(left.path()), index(right.path()), "specs {specs:?}");
        assert_eq!(
            status_z(left.path()),
            status_z(right.path()),
            "specs {specs:?}"
        );
    }
}

#[test]
fn add_unmatched_pathspec_is_refused_before_mutation_and_undo_round_trips() {
    let (left, right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    prepare_changes(left.path());
    prepare_changes(right.path());
    let before = index(left.path());
    let error = stage::apply(&repo, left.path(), false, &os_args(&["*.zzz"])).unwrap_err();
    assert!(
        error.to_string().contains("did not match any files"),
        "{error}"
    );
    assert_eq!(index(left.path()), before, "refusal must precede mutation");

    stage::apply(&repo, left.path(), false, &os_args(&["*.rs"])).unwrap();
    assert_ne!(index(left.path()), before);
    undo::apply(&repo).unwrap();
    assert_eq!(index(left.path()), before);
}

#[test]
fn status_rehashes_same_size_same_second_edit_after_later_index_write() {
    // A same-size edit inside the index entry's whole second leaves the seconds unchanged. Git's
    // index refresh marks that untouched entry by clearing its cached size; git2 must do the same
    // so the next status re-hashes instead of trusting stale stat data.
    for _ in 0..10 {
        wait_for_next_second();
        let directory = tempfile::tempdir().unwrap();
        init(directory.path());
        let path = directory.path().join("a*b");
        fs::write(&path, b"literal\n").unwrap();
        git(directory.path(), &["add", "a*b"]);
        git(directory.path(), &["commit", "--quiet", "-m", "base"]);
        let entry = fs::metadata(&path).unwrap();
        let repo = LocalRepository::discover(directory.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        fs::write(&path, b"changed\n").unwrap();
        let edited = fs::metadata(&path).unwrap();
        if edited.mtime() != entry.mtime() || edited.ctime() != entry.ctime() {
            continue;
        }

        // Rewrite the index in the next whole second so gix's racy-clean fallback cannot hide the
        // edit merely because the index timestamp is newer. The writer must preserve Git's
        // "cleared size" marker for the untouched racily-clean entry.
        wait_for_next_second();
        fs::write(directory.path().join("other.txt"), b"other\n").unwrap();
        stage::apply(&repo, directory.path(), false, &os_args(&["other.txt"])).unwrap();

        let actual = repo.status().unwrap().porcelain_v1(true);
        let expected = git(
            directory.path(),
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        );
        assert_eq!(actual, expected, "a same-second edit must be rehashed");
        assert!(
            actual
                .windows(b" M a*b".len())
                .any(|window| window == b" M a*b"),
            "the edit was not reported: {actual:?}"
        );
        return;
    }
    panic!("could not keep the fixture's stat changes inside one whole second");
}

#[test]
fn restore_pathspec_magic_matches_git_in_worktree_and_index_modes() {
    let (left, right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for specs in [
        vec!["*.rs"],
        vec![":(glob)src/**/*.rs"],
        vec![":!*.md"],
        vec![":(exclude)dir"],
        vec![":(literal)a*b"],
        vec![":(icase)SRC/LIB.RS"],
        vec!["dir"],
    ] {
        reset(left.path());
        reset(right.path());
        prepare_changes(left.path());
        prepare_changes(right.path());
        let left_specs = os_args(&specs);
        let mut git_specs = vec![OsStr::new("restore"), OsStr::new("--")];
        git_specs.extend(left_specs.iter().map(OsString::as_os_str));
        let right_output = git_cmd(right.path(), &git_specs);
        assert!(
            right_output.status.success(),
            "git restore {specs:?}: {}",
            String::from_utf8_lossy(&right_output.stderr)
        );
        restore_path::apply(
            &repo,
            left.path(),
            &PathRestoreOptions {
                staged: false,
                worktree: true,
                source: None,
                source_only: false,
            },
            &left_specs,
        )
        .unwrap_or_else(|error| panic!("git2 restore {specs:?}: {error}"));
        for path in [
            "top.txt",
            "src/lib.rs",
            "src/nested/deep.rs",
            "README.md",
            "dir/d.txt",
            "a*b",
        ] {
            assert_eq!(
                worktree_bytes(left.path(), path),
                worktree_bytes(right.path(), path),
                "specs {specs:?} path {path}"
            );
        }
        assert_eq!(index(left.path()), index(right.path()), "specs {specs:?}");
    }

    // Staged restore from HEAD.
    reset(left.path());
    reset(right.path());
    prepare_changes(left.path());
    prepare_changes(right.path());
    git(left.path(), &["add", "-A"]);
    git(right.path(), &["add", "-A"]);
    let specs = os_args(&[":(glob)src/**/*.rs"]);
    let mut git_specs = vec![
        OsStr::new("restore"),
        OsStr::new("--staged"),
        OsStr::new("--"),
    ];
    git_specs.extend(specs.iter().map(OsString::as_os_str));
    let right_output = git_cmd(right.path(), &git_specs);
    assert!(right_output.status.success());
    restore_path::apply(
        &repo,
        left.path(),
        &PathRestoreOptions {
            staged: true,
            worktree: false,
            source: None,
            source_only: false,
        },
        &specs,
    )
    .unwrap();
    assert_eq!(index(left.path()), index(right.path()));
    assert_eq!(status_z(left.path()), status_z(right.path()));
}

#[test]
fn restore_pathspec_unmatched_is_refused_without_mutation() {
    let (left, _right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    prepare_changes(left.path());
    let before_index = index(left.path());
    let before_file = worktree_bytes(left.path(), "src/lib.rs");
    let error = restore_path::apply(
        &repo,
        left.path(),
        &PathRestoreOptions {
            staged: false,
            worktree: true,
            source: None,
            source_only: false,
        },
        &os_args(&["*.zzz"]),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("did not match any files"),
        "{error}"
    );
    assert_eq!(index(left.path()), before_index);
    assert_eq!(worktree_bytes(left.path(), "src/lib.rs"), before_file);
}

fn preview_lines(directory: &Path, options: &CleanOptions, cwd: &Path) -> Vec<String> {
    let repo = LocalRepository::discover(directory).unwrap();
    let plan = clean::plan(&repo, cwd, options).unwrap();
    let cwd_rel = clean::cwd_relative(&repo, cwd).unwrap();
    plan.entries
        .iter()
        .map(|entry| clean::format_clean_line("Would remove ", entry, cwd_rel.as_slice()))
        .collect()
}

fn clean_options(dirs: bool, specs: &[&str]) -> CleanOptions {
    CleanOptions {
        dry_run: true,
        force: false,
        dirs,
        paths: os_args(specs),
    }
}

#[test]
fn clean_pathspec_magic_preview_matches_git() {
    let (left, right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::write(directory.join("loose.txt"), b"loose\n").unwrap();
        fs::write(directory.join("src/untracked.rs"), b"u\n").unwrap();
        fs::write(directory.join("src/nested/other.txt"), b"o\n").unwrap();
        fs::write(directory.join("dir/secret.log"), b"ignored\n").unwrap();
        fs::write(directory.join("other.txt"), b"other\n").unwrap();
        fs::create_dir_all(directory.join("loose_dir/sub")).unwrap();
        fs::write(directory.join("loose_dir/a.txt"), b"a\n").unwrap();
        fs::write(directory.join("loose_dir/sub/b.rs"), b"b\n").unwrap();
    }
    let weird = OsStr::from_bytes(b"raw_\xff.rs");
    fs::write(left.path().join(weird), b"weird\n").unwrap();
    fs::write(right.path().join(weird), b"weird\n").unwrap();

    for dirs in [false, true] {
        for specs in [
            vec!["*.rs"],
            vec![":(glob)src/**/*.rs"],
            vec![":!*.md"],
            vec![":(exclude)dir"],
            vec![":(literal)a*b"],
            vec![":(icase)SRC/UNTRACKED.RS"],
            vec!["dir"],
            vec!["loose_dir"],
            vec!["other.txt"],
        ] {
            let options = clean_options(dirs, &specs);
            let actual = preview_lines(left.path(), &options, left.path());
            let first = if dirs { "-nd" } else { "-n" };
            let mut git_args = vec!["clean", first, "--"];
            git_args.extend(specs.iter().copied());
            let expected = git_string(right.path(), &git_args);
            assert_eq!(
                actual,
                expected.lines().collect::<Vec<_>>(),
                "dirs={dirs} specs={specs:?}"
            );
        }
    }

    // `:(top)` pathspec from a subdirectory.
    let actual = preview_lines(
        left.path(),
        &clean_options(false, &[":/other.txt"]),
        &left.path().join("src"),
    );
    let expected = git_string(
        &right.path().join("src"),
        &["clean", "-n", "--", ":/other.txt"],
    );
    assert_eq!(actual, expected.lines().collect::<Vec<_>>());
}

#[test]
fn diff_pathspec_magic_matches_git() {
    let (left, right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    prepare_changes(left.path());
    prepare_changes(right.path());

    for specs in [
        vec!["*.rs"],
        vec![":(glob)src/**/*.rs"],
        vec![":!*.md"],
        vec![":(exclude)dir"],
        vec![":(literal)a*b"],
        vec![":(icase)README.MD"],
        vec!["dir"],
    ] {
        let paths = os_args(&specs);
        for stat in [false, true] {
            let actual = diff::diff(
                &repo,
                left.path(),
                &DiffOptions {
                    staged: false,
                    stat,
                    commits: &[],
                    paths: &paths,
                    ..DiffOptions::default()
                },
            )
            .unwrap();
            let mut git_args = vec!["diff"];
            if stat {
                git_args.push("--stat");
            }
            git_args.push("--");
            git_args.extend(specs.iter().copied());
            let expected = git(right.path(), &git_args);
            assert_eq!(actual, expected, "stat={stat} specs={specs:?}");
        }
    }

    // Top-level pathspec from a subdirectory.
    let destructive = left.path().join("src");
    let paths = os_args(&[":/top.txt"]);
    let actual = diff::diff(
        &repo,
        &destructive,
        &DiffOptions {
            staged: false,
            stat: false,
            commits: &[],
            paths: &paths,
            ..DiffOptions::default()
        },
    )
    .unwrap();
    let expected = git(&right.path().join("src"), &["diff", "--", ":/top.txt"]);
    assert_eq!(actual, expected);
}

#[test]
fn status_pathspec_magic_matches_git_porcelain() {
    let (left, right) = twin();
    for directory in [left.path(), right.path()] {
        let mv = Command::new("git")
            .args(["mv", "top.txt", "renamed.txt"])
            .current_dir(directory)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap();
        assert!(mv.success());
        fs::write(directory.join("renamed.txt"), b"top changed\n").unwrap();
        fs::write(directory.join("src/lib.rs"), b"lib changed\n").unwrap();
        fs::write(directory.join("README.md"), b"readme changed\n").unwrap();
        fs::write(directory.join("dir/d.txt"), b"dir changed\n").unwrap();
        fs::write(directory.join("untracked.rs"), b"untracked\n").unwrap();
        fs::write(directory.join("untracked.md"), b"untracked md\n").unwrap();
    }
    let repo = LocalRepository::discover(left.path()).unwrap();

    for (subdir, specs) in [
        ("", vec!["*.rs"]),
        ("", vec![":(glob)src/**/*.rs"]),
        ("", vec![":!*.md"]),
        ("", vec![":(exclude)dir"]),
        ("", vec![":(literal)a*b"]),
        ("", vec![":(icase)README.MD"]),
        ("", vec!["renamed.txt"]),
        ("", vec!["top.txt"]),
        ("sub", vec![":/top.txt"]),
        ("", vec!["dir"]),
    ] {
        let paths = os_args(&specs);
        let cwd = left.path().join(subdir);
        let actual = repo
            .status_with_pathspec(
                StatusOptions {
                    find_renames: true,
                    rename_threshold: None,
                    ..StatusOptions::default()
                },
                &cwd,
                &paths,
            )
            .unwrap()
            .porcelain_v1(true);
        let right_cwd = right.path().join(subdir);
        let mut git_args = vec![
            OsStr::new("status"),
            OsStr::new("--porcelain=v1"),
            OsStr::new("-z"),
            OsStr::new("--untracked-files=all"),
            OsStr::new("-M"),
            OsStr::new("--"),
        ];
        git_args.extend(paths.iter().map(OsString::as_os_str));
        let expected = git_raw(&right_cwd, &git_args);
        assert_eq!(actual, expected, "cwd={cwd:?} specs={specs:?}");
    }
}

#[test]
fn non_utf8_pathspec_matches_git() {
    let (left, right) = twin();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let name = OsStr::from_bytes(b"raw_\xff.rs");
    for directory in [left.path(), right.path()] {
        fs::write(directory.join(name), b"raw\n").unwrap();
    }

    let mut spec = OsString::from(":(literal)");
    spec.push(name);
    let left_specs = vec![spec.clone()];
    stage::apply(&repo, left.path(), false, &left_specs).unwrap();
    let right_output = git_cmd(
        right.path(),
        &[OsStr::new("add"), OsStr::new("--"), spec.as_os_str()],
    );
    assert!(
        right_output.status.success(),
        "{}",
        String::from_utf8_lossy(&right_output.stderr)
    );
    assert_eq!(index(left.path()), index(right.path()));

    let status_paths = vec![OsString::from("*.rs")];
    let actual = repo
        .status_with_pathspec(StatusOptions::default(), left.path(), &status_paths)
        .unwrap()
        .porcelain_v1(true);
    let expected = git_raw(
        right.path(),
        &[
            OsStr::new("status"),
            OsStr::new("--porcelain=v1"),
            OsStr::new("-z"),
            OsStr::new("--untracked-files=all"),
            OsStr::new("--"),
            OsStr::new("*.rs"),
        ],
    );
    assert_eq!(actual, expected);
}

#[test]
fn worktree_scoped_paths_do_not_leak_outside_the_repository() {
    let directory = tempfile::tempdir().unwrap();
    init(directory.path());
    write_base(directory.path());
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let outside = PathBuf::from("..");
    let error =
        stage::apply(&repo, directory.path(), false, &[outside.into_os_string()]).unwrap_err();
    assert!(
        error.to_string().contains("escapes repository worktree"),
        "{error}"
    );
}
