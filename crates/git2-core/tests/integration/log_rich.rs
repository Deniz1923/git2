use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::process::{Command, Output};

use git2_core::diff::RewriteMode;
use git2_core::log::{self, DateMode, Decorate, LogFormat, LogQuery};
use git2_core::repository::LocalRepository;

fn git(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C");
    for &(key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("Git must be installed")
}

fn git_ok(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let output = git(directory, arguments, envs);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

const AUTHOR: (&str, &str) = ("A U Thor", "author@example.invalid");
const COMMITTER: (&str, &str) = ("C O Mitter", "committer@example.invalid");

struct Fixture {
    dir: tempfile::TempDir,
    now: i64,
}

impl Fixture {
    fn commit(&mut self, message: &str, seconds: i64, author: (&str, &str)) {
        self.now = seconds;
        let date = format!("{seconds} +0000");
        git_ok(
            self.dir.path(),
            &["add", "-A"],
            &[
                ("GIT_AUTHOR_NAME", author.0),
                ("GIT_AUTHOR_EMAIL", author.1),
                ("GIT_COMMITTER_NAME", COMMITTER.0),
                ("GIT_COMMITTER_EMAIL", COMMITTER.1),
                ("GIT_AUTHOR_DATE", &date),
                ("GIT_COMMITTER_DATE", &date),
            ],
        );
        git_ok(
            self.dir.path(),
            &["commit", "--quiet", "-m", message],
            &[
                ("GIT_AUTHOR_NAME", author.0),
                ("GIT_AUTHOR_EMAIL", author.1),
                ("GIT_COMMITTER_NAME", COMMITTER.0),
                ("GIT_COMMITTER_EMAIL", COMMITTER.1),
                ("GIT_AUTHOR_DATE", &date),
                ("GIT_COMMITTER_DATE", &date),
            ],
        );
    }

    fn write(&self, path: &[u8], contents: &[u8]) {
        fs::write(self.dir.path().join(OsStr::from_bytes(path)), contents).unwrap();
    }

    fn git(&self, arguments: &[&str]) -> Output {
        let date = format!("{} +0000", self.now);
        git_ok(
            self.dir.path(),
            arguments,
            &[
                ("GIT_AUTHOR_NAME", AUTHOR.0),
                ("GIT_AUTHOR_EMAIL", AUTHOR.1),
                ("GIT_COMMITTER_NAME", COMMITTER.0),
                ("GIT_COMMITTER_EMAIL", COMMITTER.1),
                ("GIT_AUTHOR_DATE", &date),
                ("GIT_COMMITTER_DATE", &date),
            ],
        )
    }
}

fn build_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    git_ok(dir.path(), &["init", "--quiet", "-b", "main"], &[]);
    git_ok(dir.path(), &["config", "user.name", "A U Thor"], &[]);
    git_ok(
        dir.path(),
        &["config", "user.email", "author@example.invalid"],
        &[],
    );
    let mut fixture = Fixture {
        dir,
        now: 1_700_000_000,
    };
    let tick = |fixture: &mut Fixture, message: &str| {
        fixture.now += 10;
        let seconds = fixture.now;
        fixture.commit(message, seconds, AUTHOR);
    };

    fixture.write(b"base.txt", b"base\n");
    tick(&mut fixture, "base");

    fixture.git(&["checkout", "--quiet", "-b", "b1"]);
    fixture.write(b"b1.txt", b"b1\n");
    tick(&mut fixture, "b1");

    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"m1.txt", b"m1\n");
    tick(&mut fixture, "m1");

    fixture.git(&["checkout", "--quiet", "-b", "b2"]);
    fixture.write(b"b2.txt", b"b2\n");
    tick(&mut fixture, "b2");

    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"m2.txt", b"m2\n");
    tick(&mut fixture, "m2");

    fixture.git(&["checkout", "--quiet", "-b", "b3"]);
    fixture.write(b"b3.txt", b"b3\n");
    tick(&mut fixture, "b3");

    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"m3.txt", b"m3\n");
    tick(&mut fixture, "m3");

    fixture.git(&["checkout", "--quiet", "b1"]);
    fixture.now += 10;
    fixture.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "b2",
        "-m",
        "merge b2 into b1",
    ]);
    fixture.git(&["checkout", "--quiet", "b2"]);
    fixture.now += 10;
    fixture.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "b1~1",
        "-m",
        "merge b1 into b2",
    ]);
    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.now += 10;
    fixture.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "b1",
        "b2",
        "b3",
        "-m",
        "octopus merge",
    ]);

    fixture.git(&["tag", "light"]);
    fixture.git(&["tag", "-a", "-m", "annotated tag", "ann"]);
    fixture.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fixture.git(&["update-ref", "refs/remotes/up/zz", "HEAD~1"]);

    fixture.write(b"raw_\xff", b"bytes\n");
    let seconds = fixture.now + 10;
    fixture.commit(
        "non utf8 path",
        seconds,
        ("Other Person", "other@example.invalid"),
    );

    fixture.git(&["mv", "base.txt", "renamed.txt"]);
    fixture.now += 10;
    fixture.commit("rename base", fixture.now, AUTHOR);
    fixture
}

fn parse_format(raw: &str) -> LogFormat {
    if let Some(template) = raw.strip_prefix("format:") {
        return LogFormat::Pretty {
            template: template.to_owned(),
            separator: true,
        };
    }
    if let Some(template) = raw.strip_prefix("tformat:") {
        return LogFormat::Pretty {
            template: template.to_owned(),
            separator: false,
        };
    }
    match raw {
        "oneline" => LogFormat::OnelinePretty,
        "short" => LogFormat::Short,
        "medium" => LogFormat::Medium,
        "full" => LogFormat::Full,
        "fuller" => LogFormat::Fuller,
        "raw" => LogFormat::Raw,
        other => LogFormat::Pretty {
            template: other.to_owned(),
            separator: false,
        },
    }
}

fn parse_date(raw: &str) -> DateMode {
    match raw {
        "iso" => DateMode::Iso,
        "iso-strict" => DateMode::IsoStrict,
        "relative" => DateMode::Relative,
        "local" => DateMode::Local,
        "short" => DateMode::Short,
        "raw" => DateMode::Raw,
        "unix" => DateMode::Unix,
        _ => DateMode::Default,
    }
}

fn parse_rename_score(raw: &str) -> Option<f32> {
    raw.parse::<f32>().ok().map(|value| value / 100.0)
}

fn query_from_args(fixture: &Fixture, args: &[&str]) -> LogQuery {
    let mut query = LogQuery {
        decorate: Decorate::None,
        ..LogQuery::default()
    };
    let mut positional = Vec::new();
    let mut after = Vec::new();
    let mut separator = false;
    let mut index = usize::from(args.first() == Some(&"log"));
    while index < args.len() {
        let arg = args[index];
        index += 1;
        if arg == "--" {
            separator = true;
            continue;
        }
        let target = if separator {
            &mut after
        } else {
            &mut positional
        };
        match arg {
            "-n" | "--max-count" => {
                query.max_count = Some(args[index].parse().unwrap());
                index += 1;
            }
            "--skip" => {
                query.skip = args[index].parse().unwrap();
                index += 1;
            }
            "--all" => query.all = true,
            "--branches" => query.branches = true,
            "--tags" => query.tags = true,
            "--remotes" => query.remotes = true,
            "--oneline" => query.format = LogFormat::Oneline,
            "--graph" => query.graph = true,
            "--stat" => query.stat = true,
            "-p" | "--patch" => query.patch = true,
            "--name-only" => query.name_only = true,
            "--name-status" => query.name_status = true,
            "--no-renames" => query.renames = RewriteMode::Off,
            "--first-parent" => query.first_parent = true,
            "--merges" => query.merges = true,
            "--no-merges" => query.no_merges = true,
            "--reverse" => query.reverse = true,
            "--topo-order" => query.topo_order = true,
            "--date-order" => query.date_order = true,
            "--full-history" => query.full_history = true,
            "--abbrev-commit" => query.abbrev_header = true,
            "--no-abbrev-commit" => query.oneline_full = true,
            "--all-match" => query.all_match = true,
            "-i" | "--regexp-ignore-case" => query.ignore_case = true,
            _ if arg.starts_with("--decorate=") => {
                query.decorate = match &arg[11..] {
                    "full" => Decorate::Full,
                    "no" => Decorate::None,
                    _ => Decorate::Short,
                };
            }
            _ if arg.starts_with("--format=") => {
                query.format = parse_format(&arg[9..]);
            }
            _ if arg.starts_with("--pretty=") => {
                query.format = parse_format(&arg[9..]);
            }
            _ if arg.starts_with("--date=") => query.date = parse_date(&arg[7..]),
            _ if arg.starts_with("--abbrev=") => query.abbrev = arg[9..].parse().unwrap(),
            _ if arg.starts_with("--author=") => query.author.push(arg[9..].to_owned()),
            _ if arg.starts_with("--committer=") => {
                query.committer.push(arg[12..].to_owned());
            }
            _ if arg.starts_with("--grep=") => query.grep.push(arg[7..].to_owned()),
            _ if arg.starts_with("--since=") => query.since = Some(arg[8..].to_owned()),
            _ if arg.starts_with("--until=") => query.until = Some(arg[8..].to_owned()),
            _ if arg == "-M" => {
                query.renames = RewriteMode::Renames;
                query.rename_threshold = Some(0.5);
            }
            _ if arg.starts_with("-M") => {
                query.renames = RewriteMode::Renames;
                query.rename_threshold = parse_rename_score(&arg[2..]);
            }
            _ if arg.starts_with("--find-renames=") => {
                query.renames = RewriteMode::Renames;
                query.rename_threshold = parse_rename_score(&arg[15..]);
            }
            _ => target.push(OsString::from(arg)),
        }
    }
    let repo = LocalRepository::discover(fixture.dir.path()).unwrap();
    let (revisions, paths) =
        log::resolve_log_args(&repo, fixture.dir.path(), &positional, &after, separator).unwrap();
    query.revisions = revisions;
    query.paths = paths;
    query
}

fn compare(fixture: &Fixture, args: &[&str]) {
    let repo = LocalRepository::discover(fixture.dir.path()).unwrap();
    let query = query_from_args(fixture, args);
    let actual = log::run_to_vec(&repo, fixture.dir.path(), &query).unwrap();
    let expected = git_ok(fixture.dir.path(), args, &[]).stdout;
    assert_eq!(
        String::from_utf8_lossy(&actual),
        String::from_utf8_lossy(&expected),
        "git2 log {args:?} differed"
    );
    assert_eq!(actual, expected, "git2 log {args:?} bytes differed");
}

#[test]
fn linear_branching_and_topo_order_match_git() {
    let fixture = build_fixture();
    for args in [
        vec!["log"],
        vec!["log", "--oneline"],
        vec!["log", "--oneline", "--all"],
        vec!["log", "--oneline", "--branches"],
        vec!["log", "--oneline", "--tags"],
        vec!["log", "--oneline", "--remotes"],
        vec!["log", "--date-order", "--oneline", "--all"],
        vec!["log", "--topo-order", "--oneline", "--all"],
        vec!["log", "--first-parent", "--oneline"],
        vec!["log", "--no-merges", "--oneline"],
        vec!["log", "--merges", "--oneline"],
        vec!["log", "-n", "3", "--oneline"],
        vec!["log", "--skip", "2", "--oneline"],
        vec!["log", "--reverse", "-n", "5", "--oneline"],
        vec!["log", "main..b1", "--oneline"],
        vec!["log", "HEAD~3..HEAD", "--oneline"],
        vec!["log", "b1...b2", "--oneline"],
    ] {
        compare(&fixture, &args);
    }
}

#[test]
fn graph_criss_cross_octopus_and_parallel_branches_match_git() {
    let fixture = build_fixture();
    for args in [
        vec!["log", "--graph", "--oneline", "--all"],
        vec!["log", "--graph", "--oneline"],
        vec!["log", "--graph", "--oneline", "-n", "8"],
        vec!["log", "--graph", "--stat", "-n", "3"],
        vec!["log", "--graph", "-p", "-n", "3"],
        vec!["log", "--graph", "--name-status", "-n", "3"],
        vec!["log", "--graph", "--oneline", "--date-order", "--all"],
        vec!["log", "--graph", "--oneline", "--first-parent"],
    ] {
        compare(&fixture, &args);
    }
}

#[test]
fn pathspec_simplification_and_bytes_match_git() {
    let fixture = build_fixture();
    for args in [
        vec!["log", "--oneline", "--", "b1.txt"],
        vec!["log", "--oneline", "--", "m1.txt"],
        vec!["log", "--oneline", "--full-history", "--", "b1.txt"],
        vec!["log", "--oneline", "--first-parent", "--", "b1.txt"],
        vec!["log", "--graph", "--oneline", "--", "b1.txt"],
        vec!["log", "--stat", "--", "m1.txt"],
        vec!["log", "--name-status", "--", "m1.txt"],
        vec!["log", "--oneline", "--", "raw_*"],
        vec!["log", "--oneline", "--name-status", "--", "raw_*"],
    ] {
        compare(&fixture, &args);
    }

    let repo = LocalRepository::discover(fixture.dir.path()).unwrap();
    let mut query = query_from_args(
        &fixture,
        &["log", "--oneline", "--name-only", "--", "raw_*"],
    );
    query.paths = vec![OsString::from_vec(b"raw_\xff".to_vec())];
    let actual = log::run_to_vec(&repo, fixture.dir.path(), &query).unwrap();
    assert!(actual.windows(8).any(|window| window == b"raw_\\377"));
}

#[test]
fn graph_paths_rewrite_through_hidden_commits_match_git() {
    let dir = tempfile::tempdir().unwrap();
    git_ok(dir.path(), &["init", "--quiet", "-b", "main"], &[]);
    git_ok(dir.path(), &["config", "user.name", "A U Thor"], &[]);
    git_ok(
        dir.path(),
        &["config", "user.email", "author@example.invalid"],
        &[],
    );
    let mut fixture = Fixture {
        dir,
        now: 1_700_000_000,
    };
    fs::create_dir_all(fixture.dir.path().join("docs")).unwrap();
    fixture.write(b"docs/base.txt", b"base\n");
    fixture.now += 10;
    fixture.commit("base", fixture.now, AUTHOR);
    fixture.git(&["checkout", "--quiet", "-b", "side"]);
    fixture.write(b"docs/side.txt", b"side\n");
    fixture.now += 10;
    fixture.commit("side docs", fixture.now, AUTHOR);

    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"docs/main.txt", b"main\n");
    fixture.now += 10;
    fixture.commit("main docs", fixture.now, AUTHOR);
    fixture.write(b"other.txt", b"other\n");
    fixture.now += 10;
    fixture.commit("hidden main tip", fixture.now, AUTHOR);
    fixture.now += 10;
    fixture.git(&["merge", "--quiet", "--no-ff", "side", "-m", "merge side"]);

    for args in [
        vec!["log", "--graph", "--oneline", "--", "docs"],
        vec!["log", "--graph", "--oneline", "--all", "--", "docs"],
        vec!["log", "--graph", "--oneline", "--all"],
    ] {
        compare(&fixture, &args);
    }
}

#[test]
fn pretty_formats_filters_and_dates_match_git() {
    let fixture = build_fixture();
    for args in [
        vec!["log", "-n", "2"],
        vec!["log", "--format=short", "-n", "2"],
        vec!["log", "--format=full", "-n", "2"],
        vec!["log", "--format=fuller", "-n", "2"],
        vec!["log", "--format=raw", "-n", "2"],
        vec!["log", "--format=%H-%h-%T-%t-%P-%p-%s", "-n", "2"],
        vec![
            "log",
            "--format=%an|%ae|%ad|%ar|%at|%ai|%aI|%cn|%ce|%cd|%cr|%ct|%ci|%cI|%b|%B|%d|%D|%n|%%",
            "-n",
            "2",
        ],
        vec!["log", "--format=format:%s", "-p", "-n", "2"],
        vec!["log", "--format=tformat:%s", "--name-only", "-n", "2"],
        vec!["log", "--date=iso", "-n", "1"],
        vec!["log", "--date=iso-strict", "-n", "1"],
        vec!["log", "--date=relative", "-n", "1"],
        vec!["log", "--date=local", "-n", "2"],
        vec!["log", "--format=%h%x09%an%x09%ar%d", "-n", "2"],
        vec!["log", "--date=short", "-n", "1"],
        vec!["log", "--date=raw", "-n", "1"],
        vec!["log", "--date=unix", "-n", "1"],
        vec!["log", "--author=Other", "--oneline"],
        vec!["log", "--committer=Mitter", "--oneline"],
        vec!["log", "--grep=b1", "--oneline"],
        vec!["log", "--grep=b1", "--grep=octopus", "--oneline"],
        vec![
            "log",
            "--grep=b1",
            "--grep=octopus",
            "--all-match",
            "--oneline",
        ],
        vec!["log", "--author=other", "-i", "--oneline"],
        vec!["log", "--since=2023-11-14T22:14:00Z", "--oneline"],
        vec!["log", "--until=2023-11-14T22:13:00Z", "--oneline"],
        vec!["log", "--since=2.days.ago", "--oneline"],
    ] {
        compare(&fixture, &args);
    }
}

#[test]
fn rename_detection_matches_git_and_honors_flags() {
    let fixture = build_fixture();
    for args in [
        vec!["log", "--name-status", "-n", "3"],
        vec!["log", "--name-only", "-n", "3"],
        vec!["log", "-p", "-n", "3"],
        vec!["log", "--stat", "-n", "3"],
        vec!["log", "--stat", "-p", "-n", "3"],
        vec!["log", "--name-status", "--no-renames", "-n", "3"],
        vec!["log", "-p", "--no-renames", "-n", "3"],
        vec!["log", "--name-status", "-M90", "-n", "3"],
        vec!["log", "--name-status", "--find-renames=50", "-n", "3"],
    ] {
        compare(&fixture, &args);
    }
}

#[test]
fn decorations_are_exact_and_do_not_leak_into_plain_output() {
    let fixture = build_fixture();
    for args in [
        vec!["log", "--decorate=short", "-n", "2"],
        vec!["log", "--decorate=full", "-n", "2"],
        vec!["log", "--format=%D", "-n", "2"],
        vec!["log", "--format=%d", "-n", "2"],
        vec!["log", "--oneline", "--decorate=short", "--all"],
    ] {
        compare(&fixture, &args);
    }
    let repo = LocalRepository::discover(fixture.dir.path()).unwrap();
    let plain = log::run_to_vec(
        &repo,
        fixture.dir.path(),
        &query_from_args(&fixture, &["log", "-n", "1"]),
    )
    .unwrap();
    assert!(
        !plain.contains(&b'('),
        "non-TTY log must not decorate by default"
    );
}

#[test]
fn malformed_arguments_and_unsupported_combinations_are_refused() {
    let fixture = build_fixture();
    let repo = LocalRepository::discover(fixture.dir.path()).unwrap();
    let graph_reverse = LogQuery {
        graph: true,
        reverse: true,
        ..LogQuery::default()
    };
    let error = log::run_to_vec(&repo, fixture.dir.path(), &graph_reverse).unwrap_err();
    assert!(error.to_string().contains("--graph"));

    let mut invalid_regex = query_from_args(&fixture, &["log", "--grep=("]);
    invalid_regex.grep = vec!["(".to_owned()];
    assert!(log::run_to_vec(&repo, fixture.dir.path(), &invalid_regex).is_err());

    let unknown = log::resolve_log_args(
        &repo,
        fixture.dir.path(),
        &[OsString::from("no-such-revision-or-path")],
        &[],
        false,
    );
    assert!(unknown.is_err());
}

#[test]
fn random_merge_graphs_match_git() {
    const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let mut rng = crate::Rng::new(0x9e37_79b9_7f4a_7c15);
    for history in 0..120_u64 {
        let dir = tempfile::tempdir().unwrap();
        git_ok(dir.path(), &["init", "--quiet", "-b", "main"], &[]);
        git_ok(dir.path(), &["config", "user.name", "A U Thor"], &[]);
        git_ok(
            dir.path(),
            &["config", "user.email", "author@example.invalid"],
            &[],
        );
        let mut commits: Vec<String> = Vec::new();
        let mut parents_seen: Vec<Vec<usize>> = Vec::new();
        let count = 3 + rng.below(12);
        for index in 0..count {
            let mut parents: Vec<usize> = Vec::new();
            if index > 0 {
                let wanted = match rng.below(10) {
                    0..=4 => 1,
                    5..=7 => 2,
                    _ => 3,
                };
                for _ in 0..wanted {
                    let candidate = usize::try_from(rng.below(index)).unwrap();
                    if !parents.contains(&candidate) {
                        parents.push(candidate);
                    }
                }
                if parents.is_empty() {
                    parents.push(usize::try_from(rng.below(index)).unwrap());
                }
            }
            parents_seen.push(parents.clone());
            let seconds = 1_700_000_000_u64 + index * 10;
            let date = format!("{seconds} +0000");
            let mut arguments = vec!["commit-tree".to_owned(), EMPTY_TREE.to_owned()];
            for parent in &parents {
                arguments.push("-p".to_owned());
                arguments.push(commits[*parent].clone());
            }
            arguments.push("-m".to_owned());
            arguments.push(format!("c{index}"));
            let borrowed: Vec<&str> = arguments.iter().map(String::as_str).collect();
            let output = git_ok(
                dir.path(),
                &borrowed,
                &[
                    ("GIT_AUTHOR_NAME", "A U Thor"),
                    ("GIT_AUTHOR_EMAIL", "author@example.invalid"),
                    ("GIT_COMMITTER_NAME", "C O Mitter"),
                    ("GIT_COMMITTER_EMAIL", "committer@example.invalid"),
                    ("GIT_AUTHOR_DATE", &date),
                    ("GIT_COMMITTER_DATE", &date),
                ],
            );
            let oid = String::from_utf8(output.stdout).unwrap().trim().to_owned();
            git_ok(
                dir.path(),
                &["update-ref", &format!("refs/heads/b{index}"), &oid],
                &[],
            );
            commits.push(oid);
        }
        let fixture = Fixture {
            dir,
            now: 1_700_000_000,
        };
        let repo = LocalRepository::discover(fixture.dir.path()).unwrap();
        let args = ["log", "--graph", "--oneline", "--all"];
        let query = query_from_args(&fixture, &args);
        let actual = log::run_to_vec(&repo, fixture.dir.path(), &query).unwrap();
        let expected = git_ok(fixture.dir.path(), &args, &[]).stdout;
        assert_eq!(
            String::from_utf8_lossy(&actual),
            String::from_utf8_lossy(&expected),
            "history {history} parents {parents_seen:?} differed"
        );
    }
}
