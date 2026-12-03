#![cfg(unix)]

//! CLI contracts for legacy and ordered mixed model candidates.
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use tempfile::TempDir;

#[test]
fn jcode_fallback_strings_pass_real_exec_validation() {
    let (temp, workflow) = workspace(
        "sdk: jcode\nmodel: [claude/claude-opus-4-5:high, openai/gpt-5:medium]\nplan_model: [openai/gpt-5, claude/claude-sonnet-5-5]\nsteps:\n  main:\n    prompt: inspect\n",
    );
    let output = execute(&temp, &workflow, &["--dry-run"], None);
    assert!(output.status.success(), "{}", terminal(&output));
}

#[test]
fn mixed_candidates_use_the_next_available_backend() {
    let (temp, workflow) = workspace(
        r#"
model:
  - {model: shared, sdk: jcode, disabled_during: ['00:00-24:00']}
  - {model: shared, command: [/bin/sh, -c, 'printf %s "$1" > model.txt; /bin/cat > prompt.txt', fixture, '{model}']}
steps:
  main:
    prompt: inspect
    allow_commit: true
"#,
    );
    let output = execute(&temp, &workflow, &[], Some("inspect this fixture"));
    assert!(output.status.success(), "{}", terminal(&output));
    assert_eq!(read_marker(&temp, "model.txt"), "shared");
    assert!(read_marker(&temp, "prompt.txt").contains("inspect"));
}

#[test]
fn disabled_command_candidate_cannot_bypass_explicit_denial() {
    let (temp, workflow) = workspace(
        r"
model:
  - {model: primary, command: [/bin/sh, -c, 'touch primary']}
  - {model: inactive, command: [/bin/sh, -c, 'touch inactive'], disabled_during: ['00:00-24:00']}
steps:
  main:
    prompt: inspect
    disallowed_tools: [web]
",
    );
    let output = execute(&temp, &workflow, &[], Some("inspect this fixture"));
    let text = terminal(&output);
    assert!(
        !output.status.success() && text.contains("disallowed_tools"),
        "{text}"
    );
    assert!(!temp.path().join("primary").exists());
    assert!(!temp.path().join("inactive").exists());
}

#[test]
fn candidate_exit_cannot_be_replayed_by_if_fail_retry() {
    for steps in [
        "    prompt: inspect\n    allow_commit: true\n",
        "    parallel:\n      child:\n        prompt: inspect\n",
    ] {
        let (temp, workflow) = workspace(&format!(
            "model:\n  - {{model: primary, command: [/bin/sh, -c, 'printf x >> attempts; echo HTTP 429 >&2; exit 1']}}\n  - {{model: fallback, command: [/bin/sh, -c, 'touch fallback']}}\nmax_retries: 1\nsteps:\n  main:\n{steps}    if: {{fail: {{retry: true}}}}\n",
        ));
        let output = execute(&temp, &workflow, &[], Some("inspect this fixture"));
        let text = terminal(&output);
        assert!(
            !output.status.success() && text.contains("HTTP 429"),
            "{text}"
        );
        assert_eq!(read_marker(&temp, "attempts"), "x");
        assert!(!temp.path().join("fallback").exists());
    }
}

#[test]
fn fallback_disabled_still_skips_unavailable_primary() {
    let (temp, workflow) = workspace(
        r#"
model:
  - {model: primary, sdk: jcode, disabled_during: ['00:00-24:00']}
  - {model: external, command: [/bin/sh, -c, 'test "$1" = external && touch started', fixture, '{model}']}
retry: {model_fallback: false}
steps:
  main:
    prompt: inspect
    allow_commit: true
"#,
    );
    let output = execute(&temp, &workflow, &[], Some("inspect this fixture"));
    assert!(output.status.success(), "{}", terminal(&output));
    assert!(temp.path().join("started").exists());
}

fn read_marker(temp: &TempDir, path: &str) -> String {
    std::fs::read_to_string(temp.path().join(path))
        .unwrap_or_else(|error| panic!("read {path}: {error}"))
}

fn workspace(yaml: &str) -> (TempDir, PathBuf) {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    for args in [
        &["init", "-q", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
            "--allow-empty",
        ],
    ] {
        let output = Command::new("git")
            .args(args)
            .current_dir(temp.path())
            .output()
            .unwrap_or_else(|error| panic!("initialize test repository: {error}"));
        assert!(output.status.success(), "{}", terminal(&output));
    }
    let workflow = temp.path().join("workflow.yaml");
    std::fs::write(&workflow, yaml).unwrap_or_else(|error| panic!("write workflow: {error}"));
    (temp, workflow)
}

fn execute(temp: &TempDir, workflow: &Path, flags: &[&str], input: Option<&str>) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cruise"))
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", temp.path().join("home"))
        .env("XDG_CONFIG_HOME", temp.path().join("config"))
        .env("XDG_DATA_HOME", temp.path().join("data"))
        .env("XDG_STATE_HOME", temp.path().join("state"))
        .env("GIT_CONFIG_COUNT", "0")
        .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
        .current_dir(temp.path())
        .arg("exec")
        .args(flags)
        .arg("--config")
        .arg(workflow)
        .args(input)
        .output()
        .unwrap_or_else(|error| panic!("run exec: {error}"))
}

fn terminal(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}
