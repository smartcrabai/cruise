//! Contracts for how the experimental microVM checks run: CI runs them on
//! Linux, and the isolation suite fails when a prerequisite is missing.

use serde_yaml::Value;

const SPECS: &str = "scripts/check_microvm_specs.sh";
const ISOLATION: &str = "scripts/check_microvm_isolation.sh";

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
}

/// The steps of every job on `runner` that run `script`, each with its job.
fn steps_running<'a>(ci: &'a Value, runner: &str, script: &str) -> Vec<(&'a Value, &'a Value)> {
    let jobs = ci["jobs"].as_mapping().unwrap_or_else(|| panic!("no jobs"));
    jobs.values()
        .filter(|job| {
            job["runs-on"]
                .as_str()
                .is_some_and(|name| name.starts_with(runner))
        })
        .flat_map(|job| {
            let steps = job["steps"].as_sequence().into_iter().flatten();
            steps.map(move |step| (job, step))
        })
        .filter(|(_, step)| {
            // Only a line that starts the script, not a comment or an `echo`.
            step["run"].as_str().is_some_and(|run| {
                run.lines().any(|line| {
                    let mut words = line.split_whitespace().skip_while(|word| {
                        word.contains('=') || matches!(*word, "bash" | "python3" | "python")
                    });
                    words.next() == Some(script)
                })
            })
        })
        .collect()
}

fn ci() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/.github/workflows/ci.yml");
    ok(serde_yaml::from_str(&ok(std::fs::read_to_string(path))))
}

#[test]
fn ci_runs_both_microvm_suites_on_linux_and_reports_their_failure() {
    let ci = ci();
    for script in [SPECS, ISOLATION] {
        let running = steps_running(&ci, "ubuntu-", script);
        assert!(!running.is_empty(), "no Linux CI job runs {script}");
        for (job, step) in running {
            for (name, part) in [("job", job), ("step", step)] {
                assert!(
                    part["continue-on-error"].is_null(),
                    "a failure of {script} is ignored by its {name}"
                );
            }
            assert!(job["if"].is_null(), "the job for {script} is conditional");
            // Running after an earlier failure is fine. Being skipped is not.
            assert!(
                step["if"]
                    .as_str()
                    .is_none_or(|condition| condition.contains("cancelled()")
                        || condition.contains("always()")),
                "the step for {script} is conditional"
            );
        }
    }
}

#[test]
fn ci_still_tests_every_feature_on_linux_and_windows() {
    let ci = ci();
    for runner in ["ubuntu-", "windows-"] {
        let running = steps_running(&ci, runner, "scripts/ci_cargo_test.py");
        assert!(!running.is_empty(), "no {runner} job runs the cargo tests");
    }
}

/// The real suite with stand-ins for the slow tools, so that it reaches the
/// check of one prerequisite within seconds. The builds themselves are not
/// covered here.
#[cfg(unix)]
mod prerequisites {
    use super::{ISOLATION, ok};
    use cruise::test_support::write_executable_script;
    use std::process::Command;

    /// Returns the results by check name, after asserting that the suite failed.
    fn failed_run(stand_ins: &[(&str, &str)]) -> Vec<(String, String)> {
        let root = ok(tempfile::tempdir());
        let bin = root.path().join("bin");
        let archives = root.path().join("archives");
        ok(std::fs::create_dir(&bin));
        ok(std::fs::create_dir(&archives));
        for asset in [
            "jcode-linux-aarch64",
            "jcode-linux-x86_64",
            "jcode-macos-aarch64",
            "jcode-macos-x86_64",
        ] {
            // Present, but not the pinned release.
            ok(std::fs::write(
                archives.join(format!("{asset}.tar.gz")),
                "not the pinned release",
            ));
        }
        for (name, body) in stand_ins {
            write_executable_script(&bin.join(name), &format!("#!/bin/sh\n{body}\n"));
        }
        let output = ok(Command::new("/bin/bash")
            .arg(ISOLATION)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
            .env("MICROVM_JCODE_ARCHIVE_DIR", &archives)
            .env_remove("MICROVM_JCODE_HOST")
            .env_remove("MICROVM_JCODE_GUEST")
            .output());
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            !output.status.success(),
            "the suite passed without a prerequisite:\n{stdout}"
        );
        stdout
            .lines()
            .filter_map(|line| line.split_once(": "))
            .filter(|(_, result)| {
                // `shasum` prints a similar `<file>: FAILED` line.
                ["PASS", "FAIL (", "NOT RUN"]
                    .iter()
                    .any(|prefix| result.starts_with(prefix))
            })
            .map(|(name, result)| (name.to_owned(), result.to_owned()))
            .collect()
    }

    /// Everything before `check` passed, `check` failed, and nothing after it
    /// is reported as if it had run.
    fn assert_stopped_at(results: &[(String, String)], check: &str) {
        let position = results
            .iter()
            .position(|(name, _)| name == check)
            .unwrap_or_else(|| panic!("{check} is not reported: {results:?}"));
        assert!(position > 0, "{results:?}");
        for (index, (name, result)) in results.iter().enumerate() {
            let expected = match index.cmp(&position) {
                std::cmp::Ordering::Less => "PASS",
                std::cmp::Ordering::Equal => "FAIL",
                std::cmp::Ordering::Greater => "NOT RUN",
            };
            assert!(result.starts_with(expected), "{name}: {result}");
        }
        assert!(position + 1 < results.len(), "{results:?}");
    }

    #[test]
    fn an_unverified_jcode_release_fails_the_suite() {
        // `shasum` is the real one and rejects the archive.
        let results = failed_run(&[
            ("rustup", "exit 0"),
            ("bats", "exit 0"),
            ("python3", "exit 0"),
        ]);
        assert_stopped_at(&results, "host-fixture");
    }

    #[test]
    fn an_unavailable_docker_daemon_fails_the_suite() {
        let results = failed_run(&[
            ("rustup", "exit 0"),
            ("bats", "exit 0"),
            ("python3", "exit 0"),
            ("shasum", "exit 0"),
            ("tar", "exit 0"),
            // Nested suites, such as the formal model.
            ("bash", "exit 0"),
            (
                "docker",
                "echo 'Cannot connect to the Docker daemon' >&2; exit 1",
            ),
        ]);
        assert_stopped_at(&results, "docker-fixture");
    }
}
