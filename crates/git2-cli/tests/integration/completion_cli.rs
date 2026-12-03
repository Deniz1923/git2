//! Coverage for generated shell completions and manpages.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git2")
}

#[test]
fn completion_scripts_cover_checkout_and_global_options_outside_a_repository() {
    let directory = tempfile::tempdir().unwrap();
    for shell in ["bash", "zsh", "fish", "elvish", "powershell"] {
        let output = git2(directory.path(), &["completion", shell]);
        assert!(
            output.status.success(),
            "completion {shell}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stdout.is_empty(), "completion {shell} was empty");
        let script = String::from_utf8_lossy(&output.stdout);
        assert!(
            script.contains("checkout"),
            "completion {shell} does not mention checkout"
        );
        assert!(
            script.contains("-C"),
            "completion {shell} does not mention the global -C option"
        );
    }
}

#[test]
fn bash_completion_script_passes_bash_syntax_check() {
    let directory = tempfile::tempdir().unwrap();
    let output = git2(directory.path(), &["completion", "bash"]);
    assert!(output.status.success());
    let script = directory.path().join("git2.bash");
    fs::write(&script, output.stdout).unwrap();
    let checked = Command::new("bash")
        .args(["-n", script.to_str().unwrap()])
        .output()
        .expect("bash must be installed");
    assert!(
        checked.status.success(),
        "bash -n rejected the generated script:\n{}",
        String::from_utf8_lossy(&checked.stderr)
    );
}

#[test]
fn manpages_are_written_outside_a_repository() {
    let directory = tempfile::tempdir().unwrap();
    let manpages = directory.path().join("man");
    let output = git2(directory.path(), &["manpage", manpages.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "manpage: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!directory.path().join(".git").exists());
    for name in ["git2.1", "git2-status.1", "git2-checkout.1"] {
        let path = manpages.join(name);
        let bytes = fs::read(&path).unwrap_or_else(|error| {
            panic!("missing {}: {error}", path.display());
        });
        assert!(!bytes.is_empty(), "{} was empty", path.display());
    }
}
