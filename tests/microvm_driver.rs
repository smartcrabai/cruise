//! The `MicroVM` launch path end to end, with a fake controller and a fake
//! transport.
//!
//! The launch runs through `run_launch`, the lifecycle, the workload hooks and
//! the real `cruise-runtime internal microvm-pack` binary. The transport carries
//! the tunnel's frame protocol to a fake guest, which runs each `bash` and
//! `write` call with `sh` on this host, in the guest workspace path. So the
//! base pack is really transferred, unpacked and checked in the guest, the
//! command really runs, and its workspace really comes back as an imported
//! ref. What is not proven: a real VM, the real exec-worker, and the network.

#![cfg(all(unix, feature = "microvm-experimental"))]

mod common;

use common::microvm_fakes::{DuplexTransport, FixedEndpoint, Must, git};
use cruise::microvm::config::{NetworkConfig, ResolvedMicrovm};
use cruise::microvm::controller::{FakeController, FakeWorld};
use cruise::microvm::driver::Execution;
use cruise::microvm::ledger::{LaunchState, LedgerStore};
use cruise::microvm::lifecycle::{Settled, SystemClock};
use cruise::microvm::pack::{self, ImportOutcome};
use cruise::microvm::run::{self, LaunchPlan};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RUNTIME: &str = env!("CARGO_BIN_EXE_cruise-runtime");

fn repo_with_one_commit(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).must("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").must("write base");
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    repo
}

fn resolved() -> ResolvedMicrovm {
    ResolvedMicrovm {
        profile: None,
        region: "us-east-1".into(),
        image_arn: "arn:aws:lambda:us-east-1:000000000000:microvm-image:test".into(),
        image_version: None,
        image: "arn:aws:lambda:us-east-1:000000000000:microvm-image:test".into(),
        egress_connector_arn: "arn:aws:lambda:us-east-1:000000000000:network-connector:none".into(),
        network: NetworkConfig::default(),
        max_duration_secs: 3600,
        max_concurrent: 2,
        monthly_budget_usd: None,
    }
}

fn bin_dir() -> PathBuf {
    Path::new(RUNTIME)
        .parent()
        .must("runtime has a directory")
        .to_path_buf()
}

#[tokio::test]
async fn a_command_step_runs_in_the_guest_and_its_workspace_comes_back_as_a_ref() {
    let temp = tempfile::TempDir::new().must("temp dir");
    let repo = repo_with_one_commit(temp.path());
    let base = pack::pin_base(&repo).must("base is pinned");
    let store = LedgerStore::open(&temp.path().join("state")).must("ledger opens");
    let world = FakeWorld::new();
    let controller = FakeController::new(world.clone());
    let guest_workdir = temp.path().join("guest");
    let reference = "refs/microvm/e2e";
    let plan = LaunchPlan {
        session: "session-e2e".into(),
        repo: repo.clone(),
        base: base.clone(),
        reference: reference.into(),
        guest_workdir: guest_workdir.to_string_lossy().into_owned(),
    };
    let executor: Execution = Box::new(|channel| {
        Box::pin(async move {
            let outcome = channel
                .run_bash(
                    "cat README.md && printf 'built\\n' > build.txt",
                    &HashMap::new(),
                    60_000,
                )
                .await
                .map_err(|error| error.to_string())?;
            if outcome.exit_code != 0 {
                return Err(format!("the command exited {}", outcome.exit_code));
            }
            if !outcome.stdout.contains("base") {
                return Err("the command did not see the base commit".into());
            }
            Ok(())
        })
    });

    let finished = run::run_launch(
        &store,
        &controller,
        run::Ports {
            endpoints: Arc::new(FixedEndpoint),
            transport: Arc::new(DuplexTransport {
                bin_dir: bin_dir(),
                root: None,
                frames: common::microvm_fakes::Frames::default(),
            }),
        },
        &resolved(),
        &plan,
        Some(executor),
        &SystemClock,
        None,
    )
    .await
    .must("launch settles");

    let recorded: Vec<_> = store
        .list()
        .must("ledger lists")
        .into_iter()
        .map(|ledger| (ledger.state, ledger.failure))
        .collect();
    assert_eq!(
        finished.settled,
        Settled::Closed(LaunchState::Terminated),
        "ledger records: {recorded:?}"
    );
    let Some(ImportOutcome::Imported {
        reference: imported_ref,
        commit,
    }) = finished.imported
    else {
        panic!("the workspace was not imported: {:?}", finished.imported);
    };
    assert_eq!(imported_ref, reference);
    assert_eq!(git(&repo, &["rev-parse", reference]), commit);
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{reference}^")]),
        base.commit
    );
    assert_eq!(
        git(&repo, &["show", &format!("{reference}:build.txt")]),
        "built"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{reference}:README.md")]),
        "base"
    );
    assert_eq!(
        world.running_count(&resolved().image),
        0,
        "the VM was terminated"
    );
    let ledgers = store.list().must("ledger lists");
    assert_eq!(ledgers.len(), 1);
    assert_eq!(ledgers[0].state, LaunchState::Terminated);
}

/// Run one launch with `executor` in a fresh repository under `temp`.
async fn launch_in_guest(
    temp: &tempfile::TempDir,
    session: &str,
    executor: Execution,
) -> run::Finished {
    let repo = repo_with_one_commit(temp.path());
    let base = pack::pin_base(&repo).must("base is pinned");
    let store = LedgerStore::open(&temp.path().join("state")).must("ledger opens");
    let world = FakeWorld::new();
    let controller = FakeController::new(world.clone());
    let guest_workdir = temp.path().join("guest");
    let plan = LaunchPlan {
        session: session.into(),
        repo,
        base,
        reference: format!("refs/microvm/{session}"),
        guest_workdir: guest_workdir.to_string_lossy().into_owned(),
    };
    run::run_launch(
        &store,
        &controller,
        run::Ports {
            endpoints: Arc::new(FixedEndpoint),
            transport: Arc::new(DuplexTransport {
                bin_dir: bin_dir(),
                root: None,
                frames: common::microvm_fakes::Frames::default(),
            }),
        },
        &resolved(),
        &plan,
        Some(executor),
        &SystemClock,
        None,
    )
    .await
    .must("launch settles")
}

/// Output, stderr and exit code of one command.
type Outcomes = Vec<(i32, String, String)>;

/// A detached command runs past every bash call's limit. The worker only ever
/// runs the short starter, poll and stop calls, so its promotion ceiling never
/// applies to the command, and the exit code the host learns is the command's
/// own, written to the status file by the harness.
#[tokio::test]
async fn a_command_reports_its_true_exit_past_every_call_limit() {
    use cruise::cancellation::CancellationToken;
    use std::time::Duration;

    let temp = tempfile::TempDir::new().must("temp dir");
    let outcomes = Arc::new(std::sync::Mutex::new(Outcomes::new()));
    let recorded = outcomes.clone();
    let executor: Execution = Box::new(move |channel| {
        Box::pin(async move {
            let mut rows = Vec::new();
            let completed = channel
                .run_detached(
                    "sleep 3; echo done; echo oops >&2; exit 7",
                    &HashMap::new(),
                    None,
                    None,
                    None,
                )
                .await
                .map_err(|error| error.to_string())?;
            rows.push((completed.exit_code, completed.stdout, completed.stderr));
            let timed = channel
                .run_detached(
                    "sleep 30; echo survived",
                    &HashMap::new(),
                    Some(Duration::from_secs(2)),
                    None,
                    None,
                )
                .await
                .map_err(|error| error.to_string())?;
            rows.push((timed.exit_code, timed.stdout, timed.stderr));
            let token = CancellationToken::new();
            let canceller = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                canceller.cancel();
            });
            let stopped = channel
                .run_detached("sleep 30", &HashMap::new(), None, None, Some(&token))
                .await
                .map_err(|error| error.to_string())?;
            rows.push((stopped.exit_code, stopped.stdout, stopped.stderr));
            recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(rows);
            Ok(())
        })
    });
    let finished = launch_in_guest(&temp, "session-detached", executor).await;
    assert_eq!(finished.settled, Settled::Closed(LaunchState::Terminated));
    let rows = outcomes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let [completed, timed, cancelled] = rows.as_slice() else {
        panic!("expected three outcomes, got {rows:?}");
    };
    assert_eq!(completed.0, 7, "the command's own exit code, not a call's");
    assert!(completed.1.contains("done"), "stdout: {:?}", completed.1);
    assert!(completed.2.contains("oops"), "stderr: {:?}", completed.2);
    assert_eq!(timed.0, -1);
    assert!(timed.2.contains("timed out"), "stderr: {:?}", timed.2);
    assert!(!timed.1.contains("survived"), "stdout: {:?}", timed.1);
    assert_eq!(cancelled.0, -1);
    assert!(
        cancelled.2.contains("cancelled"),
        "stderr: {:?}",
        cancelled.2
    );
}

/// A detached command whose wrapper dies without writing a status is reported
/// as lost, not polled forever. The control directory lives outside the
/// workspace, so a workspace-wide `git clean` cannot remove it either.
#[tokio::test]
async fn a_command_whose_wrapper_dies_without_a_status_fails_instead_of_polling_forever() {
    let temp = tempfile::TempDir::new().must("temp dir");
    let outcome = Arc::new(std::sync::Mutex::new(None));
    let recorded = outcome.clone();
    let executor: Execution = Box::new(move |channel| {
        Box::pin(async move {
            // The command kills its own process group, which is the wrapper's:
            // the wrapper dies before it can write a status.
            let result = channel
                .run_detached("kill -KILL 0", &HashMap::new(), None, None, None)
                .await;
            let text = match result {
                Ok(outcome) => format!("ok {}", outcome.exit_code),
                Err(error) => error.to_string(),
            };
            *recorded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(text);
            Ok(())
        })
    });
    let finished = launch_in_guest(&temp, "session-lost", executor).await;
    assert_eq!(finished.settled, Settled::Closed(LaunchState::Terminated));
    let text = outcome
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .must("the command reported");
    assert!(text.contains("outcome is unknown"), "reported: {text}");
}
