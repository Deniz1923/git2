//! Differential coverage for the shared revision resolver against real `git rev-parse`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::{RevisionSet, resolve_revision_oid, resolve_revision_set};
use tempfile::TempDir;

fn git_cmd(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = git_cmd(dir, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn rev_parse(dir: &Path, rev: &str) -> String {
    String::from_utf8(git(dir, &["rev-parse", "--verify", rev]))
        .unwrap()
        .trim()
        .to_owned()
}

fn rev_parse_fails(dir: &Path, rev: &str) -> bool {
    !git_cmd(dir, &["rev-parse", "--verify", "--quiet", rev])
        .status
        .success()
}

fn write(dir: &Path, name: &str, bytes: &[u8]) {
    fs::write(dir.join(name), bytes).unwrap();
}

fn commit(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "--quiet", "-m", message]);
}

fn fixture(format: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let init_format = format!("--object-format={format}");
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", init_format.as_str()],
    );
    git(dir.path(), &["config", "user.name", "git2 test"]);
    git(
        dir.path(),
        &["config", "user.email", "git2@example.invalid"],
    );

    write(dir.path(), "base file.txt", b"one\n");
    write(dir.path(), "tab\tname.txt", b"tab\n");
    write(dir.path(), "-dash.txt", b"dash\n");
    fs::create_dir(dir.path().join("sub")).unwrap();
    write(dir.path().join("sub").as_path(), "inner.txt", b"inner\n");
    commit(dir.path(), "base commit");
    git(dir.path(), &["tag", "light"]);
    git(dir.path(), &["tag", "-a", "annot", "-m", "annotated base"]);

    git(dir.path(), &["checkout", "--quiet", "-b", "side"]);
    write(dir.path(), "side.txt", b"side\n");
    commit(dir.path(), "side commit");

    git(dir.path(), &["checkout", "--quiet", "main"]);
    write(dir.path(), "main.txt", b"main\n");
    commit(dir.path(), "main commit");
    git(
        dir.path(),
        &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
    );
    git(
        dir.path(),
        &["tag", "-a", "annotmerge", "-m", "annotated merge"],
    );

    // A local tracking ref is enough for @{u}/@{push}; gix resolves it without contacting the remote.
    git(
        dir.path(),
        &["remote", "add", "origin", "https://example.invalid/repo"],
    );
    git(
        dir.path(),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    git(dir.path(), &["config", "branch.main.remote", "origin"]);
    git(
        dir.path(),
        &["config", "branch.main.merge", "refs/heads/main"],
    );
    git(dir.path(), &["config", "branch.main.pushRemote", "origin"]);
    git(
        dir.path(),
        &[
            "config",
            "remote.origin.push",
            "refs/heads/main:refs/heads/main",
        ],
    );

    // Index-only path: present in the index and worktree, absent from every commit.
    write(dir.path(), "staged only.txt", b"staged\n");
    git(dir.path(), &["add", "staged only.txt"]);

    // Same short name in both namespaces exercises git2's stricter refusal.
    git(dir.path(), &["branch", "dup", "HEAD"]);
    git(dir.path(), &["tag", "dup", "HEAD"]);
    dir
}

fn repo(dir: &Path) -> LocalRepository {
    let repo = LocalRepository::discover(dir).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    repo
}

fn assert_single_cases(dir: &Path, repo: &LocalRepository) {
    let head = rev_parse(dir, "HEAD");
    let short = head[..7].to_owned();
    let revisions = vec![
        "@".to_owned(),
        "HEAD".to_owned(),
        "main".to_owned(),
        "refs/heads/main".to_owned(),
        "origin/main".to_owned(),
        "refs/remotes/origin/main".to_owned(),
        head,
        short,
        "HEAD^".to_owned(),
        "HEAD^1".to_owned(),
        "HEAD^2".to_owned(),
        "HEAD~1".to_owned(),
        "HEAD~2".to_owned(),
        "HEAD^2^1".to_owned(),
        "HEAD^2~1".to_owned(),
        "annotmerge~1".to_owned(),
        "annotmerge~2".to_owned(),
        "annotmerge^2".to_owned(),
        "annotmerge^2~1".to_owned(),
        "annotmerge^1^1".to_owned(),
        "annot^0".to_owned(),
        "annot".to_owned(),
        "light".to_owned(),
        "annotmerge".to_owned(),
        "annot^{}".to_owned(),
        "light^{}".to_owned(),
        "HEAD^{}".to_owned(),
        "annot^{commit}".to_owned(),
        "annotmerge^{commit}".to_owned(),
        "HEAD^{tree}".to_owned(),
        "annot^{tag}".to_owned(),
        "annotmerge^{tag}".to_owned(),
        "HEAD^{/merge}".to_owned(),
        ":/merge".to_owned(),
        "HEAD:base file.txt".to_owned(),
        "HEAD:tab\tname.txt".to_owned(),
        "HEAD:sub/inner.txt".to_owned(),
        "HEAD:-dash.txt".to_owned(),
        ":base file.txt".to_owned(),
        ":0:base file.txt".to_owned(),
        ":staged only.txt".to_owned(),
        "HEAD@{0}".to_owned(),
        "main@{1}".to_owned(),
        "@{-1}".to_owned(),
        "@{u}".to_owned(),
        "@{upstream}".to_owned(),
        "main@{u}".to_owned(),
        "main@{upstream}".to_owned(),
        "@{push}".to_owned(),
        "main@{push}".to_owned(),
        "HEAD@{2099-01-01}".to_owned(),
    ];
    for rev in revisions {
        let expected = rev_parse(dir, &rev);
        let actual = resolve_revision_oid(repo, &rev, false)
            .unwrap_or_else(|error| panic!("resolve {rev:?}: {error}"))
            .to_hex();
        assert_eq!(actual, expected, "revision {rev:?}");
    }

    for rev in [
        "HEAD",
        "annot",
        "light",
        "annotmerge",
        "HEAD^2^1",
        "origin/main",
    ] {
        let expected = rev_parse(dir, &format!("{rev}^{{commit}}"));
        let actual = resolve_revision_oid(repo, rev, true)
            .unwrap_or_else(|error| panic!("resolve {rev:?} peeled: {error}"))
            .to_hex();
        assert_eq!(actual, expected, "peeled revision {rev:?}");
    }
}

fn expected_set(dir: &Path, args: &[&str]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut command = Command::new("git");
    command.arg("rev-parse");
    command.args(args);
    let output = command
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git rev-parse {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut include = BTreeSet::new();
    let mut exclude = BTreeSet::new();
    for line in output
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|l| !l.is_empty())
    {
        let text = String::from_utf8(line.to_vec()).unwrap();
        if let Some(without_caret) = text.strip_prefix('^') {
            exclude.insert(without_caret.to_owned());
        } else {
            include.insert(text);
        }
    }
    (include, exclude)
}

fn set_hex(set: &RevisionSet) -> (BTreeSet<String>, BTreeSet<String>) {
    (
        set.include.iter().map(|oid| oid.to_hex()).collect(),
        set.exclude.iter().map(|oid| oid.to_hex()).collect(),
    )
}

fn assert_range_cases(dir: &Path, repo: &LocalRepository) {
    let cases: &[&[&str]] = &[
        &["HEAD^..HEAD"],
        &["HEAD...side"],
        &["side...main"],
        &["HEAD~1...HEAD^2"],
        &["^HEAD^"],
        &["HEAD^@"],
        &["HEAD^!"],
        &["annotmerge^@"],
        &["annotmerge^!"],
        &["..HEAD"],
        &["HEAD^.."],
        &["annot..HEAD"],
        &["HEAD...annot"],
        &["HEAD", "^HEAD^", "side", "main..HEAD"],
    ];
    for args in cases {
        let expected = expected_set(dir, args);
        let actual = set_hex(&resolve_revision_set(repo, args).unwrap());
        assert_eq!(actual, expected, "revision set {args:?}");
    }
}

fn assert_refusals(dir: &Path, repo: &LocalRepository) {
    for bad in [
        "",
        "does-not-exist",
        "HEAD~99999",
        "main..side",
        "HEAD:missing-file",
        ":1:base file.txt",
        "light^{tag}",
        "HEAD@{999}",
        "HEAD^{/no such message}",
    ] {
        assert!(rev_parse_fails(dir, bad), "{bad:?} unexpectedly resolves");
        assert!(
            resolve_revision_oid(repo, bad, false).is_err(),
            "{bad:?} unexpectedly resolves"
        );
        if bad != "main..side" {
            assert!(
                resolve_revision_set(repo, &[bad]).is_err(),
                "{bad:?} unexpectedly resolves in a revision set"
            );
        }
    }

    let unknown = resolve_revision_oid(repo, "does-not-exist", false).unwrap_err();
    assert!(
        unknown.to_string().contains("unknown revision"),
        "{unknown}"
    );

    let range = resolve_revision_oid(repo, "main..side", false).unwrap_err();
    assert!(range.to_string().contains("range"), "{range}");

    let tree = resolve_revision_oid(repo, "HEAD^{tree}", true).unwrap_err();
    assert!(tree.to_string().contains("expected commit"), "{tree}");

    let ambiguous = resolve_revision_oid(repo, "dup", false).unwrap_err();
    assert!(
        ambiguous
            .to_string()
            .contains("matches both a branch and a tag"),
        "{ambiguous}"
    );
    assert!(resolve_revision_oid(repo, "dup^", false).is_err());
    for bad in ["dup..HEAD", "HEAD..dup", "dup...HEAD"] {
        let error = resolve_revision_set(repo, &[bad]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("matches both a branch and a tag"),
            "{bad}: {error}"
        );
    }
    let branch = rev_parse(dir, "refs/heads/dup");
    assert_eq!(
        resolve_revision_oid(repo, "refs/heads/dup", false)
            .unwrap()
            .to_hex(),
        branch
    );
    assert_eq!(
        resolve_revision_oid(repo, "refs/tags/dup", false)
            .unwrap()
            .to_hex(),
        branch
    );

    let non_utf8 = OsStr::from_bytes(b"\xff");
    let error =
        git2_core::diff::resolve_diff_args(repo, dir, &[non_utf8.to_os_string()], &[], true)
            .unwrap_err();
    assert!(error.to_string().contains("not valid UTF-8"), "{error}");
}

#[test]
fn revision_grammar_matches_git_for_sha1() {
    let dir = fixture("sha1");
    let repo = repo(dir.path());
    assert_single_cases(dir.path(), &repo);
    assert_range_cases(dir.path(), &repo);
    assert_abbreviated_ranges(dir.path(), &repo);
    assert_refusals(dir.path(), &repo);
}

#[test]
fn revision_grammar_matches_git_for_sha256() {
    let dir = fixture("sha256");
    let repo = repo(dir.path());
    assert_single_cases(dir.path(), &repo);
    assert_range_cases(dir.path(), &repo);
    assert_abbreviated_ranges(dir.path(), &repo);
    assert_refusals(dir.path(), &repo);
}

fn assert_abbreviated_ranges(dir: &Path, repo: &LocalRepository) {
    let short = String::from_utf8(git(dir, &["rev-parse", "--short=8", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    for expression in [format!("{short}..HEAD"), format!("HEAD...{short}")] {
        let expected = expected_set(dir, &[expression.as_str()]);
        let actual = set_hex(&resolve_revision_set(repo, &[expression.as_str()]).unwrap());
        assert_eq!(actual, expected, "abbreviated range {expression}");
    }
}

#[test]
fn unborn_head_is_refused_with_an_actionable_message() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let error = resolve_revision_oid(&repo, "HEAD", true).unwrap_err();
    assert!(
        error.to_string().contains("does not have any commits yet"),
        "{error}"
    );
}
