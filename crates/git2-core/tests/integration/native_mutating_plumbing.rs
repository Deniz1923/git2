//! Integration tests for M31 native mutating plumbing (starting with `config` writes).

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::process::Command;

use git2_core::plumbing::{self, PlumbingCommand};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_config_writes_add_replace_unset_and_sections_preserve_comments() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("repo");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    fs::write(
        work.join(".git/config"),
        b"# top comment\n[core]\n\tbare = false\n",
    )
    .unwrap();

    // Set single value & validate via Git itself.
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--local", "user.name", "Alice"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        git(&work, &["config", "--get", "user.name"]).trim(),
        "Alice"
    );

    // --add multi-value, single --set refuses (exit 5), --replace-all replaces both.
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--add", "m31.item", "one"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--add", "m31.item", "two"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        plumbing::run_in(&work, PlumbingCommand::Config, &os(&["m31.item", "three"])).unwrap(),
        5
    );
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--replace-all", "m31.item", "merged"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        git(&work, &["config", "--get-all", "m31.item"]).trim(),
        "merged"
    );

    // --unset and --unset-all
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--unset", "m31.item"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--unset", "m31.item"])
        )
        .unwrap(),
        5
    );

    // --rename-section and --remove-section
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--rename-section", "user", "author"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        git(&work, &["config", "--get", "author.name"]).trim(),
        "Alice"
    );
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--remove-section", "author"])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        plumbing::run_in(
            &work,
            PlumbingCommand::Config,
            &os(&["--remove-section", "author"])
        )
        .unwrap(),
        128
    );

    // Original comment survived lossless roundtrip.
    let raw = fs::read_to_string(work.join(".git/config")).unwrap();
    assert!(raw.contains("# top comment"), "{raw}");

    // Foreign .lock file refuses cleanly without corrupting config.
    let lock_path = work.join(".git/config.lock");
    fs::write(&lock_path, b"foreign").unwrap();
    let err = plumbing::run_in(
        &work,
        PlumbingCommand::Config,
        &os(&["--local", "user.email", "a@b.c"]),
    )
    .unwrap_err();
    assert!(err.to_string().contains("File exists"), "{err}");
    fs::remove_file(&lock_path).unwrap();

    // --file works outside a repository too.
    let standalone = root.path().join("custom.ini");
    assert_eq!(
        plumbing::run_in(
            root.path(),
            PlumbingCommand::Config,
            &os(&[
                "-f",
                standalone.to_str().unwrap(),
                "--bool",
                "a.flag",
                "yes"
            ])
        )
        .unwrap(),
        0
    );
    assert_eq!(
        git(
            root.path(),
            &[
                "config",
                "-f",
                standalone.to_str().unwrap(),
                "--get",
                "a.flag"
            ]
        )
        .trim(),
        "true"
    );
    assert!(!work.join(".git/git2").exists());
}
