//! Tests for the bounded runner and object reader used on guest-supplied data.

use super::*;
use std::process::Command as Process;
use tempfile::TempDir;

fn repo_with_blob(content: &[u8]) -> (TempDir, String) {
    let dir = TempDir::new().unwrap();
    git_output(dir.path(), &["init", "--quiet", "--template="]).unwrap();
    let blob = {
        let output =
            git_output_with_input(dir.path(), &["hash-object", "-w", "--stdin"], content).unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    (dir, blob)
}

#[test]
fn watchdog_kills_a_child_that_outlives_its_deadline() {
    let mut command = Process::new("sleep");
    command.arg("30");
    let child = command.spawn().unwrap();
    let process = Supervised::start(child, Duration::from_millis(100));
    let status = process.wait().unwrap();
    assert!(process.timed_out(), "deadline did not fire");
    assert!(!status.success());
}

#[test]
fn limited_output_refuses_stdout_above_its_cap() {
    let (dir, blob) = repo_with_blob(&[b'x'; 4096]);
    let error = limited_output(
        dir.path(),
        &["cat-file", "blob", &blob],
        b"",
        16,
        GUEST_LIMITS,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("exceeded its output limit"),
        "{error}"
    );
}

#[test]
fn object_reader_refuses_content_above_the_requested_size() {
    let (dir, blob) = repo_with_blob(&[b'y'; 1024]);
    let mut reader = ObjectReader::open(dir.path(), ObjectMode::Content, GUEST_LIMITS).unwrap();
    let error = reader.object(&blob, 16).unwrap_err();
    assert!(
        error.to_string().contains("exceeds the size limit"),
        "{error}"
    );
}

#[test]
fn object_reader_reports_missing_objects_by_name() {
    let (dir, _) = repo_with_blob(b"z");
    let mut reader = ObjectReader::open(dir.path(), ObjectMode::Header, GUEST_LIMITS).unwrap();
    let missing = "0".repeat(40);
    let error = reader.header(&missing).unwrap_err();
    assert!(error.to_string().contains("is missing"), "{error}");
}

#[test]
fn trusted_command_clears_an_ambient_default_hash() {
    let dir = TempDir::new().unwrap();
    let command = trusted_command(dir.path(), &["status"], None);
    let cleared = command
        .get_envs()
        .any(|(key, value)| key == "GIT_DEFAULT_HASH" && value.is_none());
    assert!(cleared, "GIT_DEFAULT_HASH is not removed from trusted Git");
}

#[test]
fn repository_hook_config_is_refused() {
    let (dir, _) = repo_with_blob(b"w");
    git_output(
        dir.path(),
        &["config", "hook.reference-transaction.command", "true"],
    )
    .unwrap();
    let error = ensure_no_repository_hook_config(dir.path()).unwrap_err();
    assert!(error.to_string().contains("hook configuration"), "{error}");
}
