//! A `runner: microvm` session run through the real application execute path.
//!
//! The production AWS controller and endpoint are replaced with fakes through
//! `microvm::session::override_slot`, and the transport carries the tunnel to a
//! fake guest that runs its shell on this host. Everything else is the real
//! code: `CruiseApplication::run_with_log_sink`, the session's worktree, the
//! engine over `Workspace::Guest`, the driver, the lifecycle, the pack transfer
//! and the import into the session's repository.

#![cfg(all(unix, feature = "microvm-experimental"))]

mod common;

use common::microvm_fakes::{Must, git};
use common::microvm_run::{
    IMAGE, Quiet, install_fakes, install_fakes_at, ref_commit, write_microvm_config,
};
use cruise::application::{ApplicationEventSink, CruiseApplication, RunRequest};
use cruise::microvm::controller::FakeWorld;
use cruise::microvm::ledger::LedgerStore;
use cruise::session::{SessionManager, SessionPhase, SessionState, WorkspaceMode};
use cruise::session_config::SessionConfigRef;
use cruise::test_support::{lock_process, set_fake_home};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A repository with one commit and a command-only workflow session in
/// worktree mode, saved and ready to run.
fn session_fixture(
    root: &Path,
    command: &str,
) -> (CruiseApplication, SessionManager, PathBuf, String) {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).must("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").must("write base");
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    let workflow = root.join("workflow.yaml");
    std::fs::write(
        &workflow,
        format!("create_pr: false\nsteps:\n  build:\n    command: \"{command}\"\n"),
    )
    .must("write workflow");
    let manager = SessionManager::new(root.join("sessions"));
    let app = CruiseApplication::new(manager.clone());
    let id = "20261231000000001".to_string();
    let mut state = SessionState::new(
        id.clone(),
        repo.clone(),
        SessionConfigRef::File { path: workflow },
        "build in the VM".to_string(),
    );
    state.phase = SessionPhase::Planned;
    state.workspace_mode = WorkspaceMode::Worktree;
    manager.create(&state).must("create session");
    std::fs::write(state.plan_path(&manager.sessions_dir()), "# Plan\n").must("plan");
    (app, manager, repo, id)
}

#[tokio::test]
async fn a_command_only_run_executes_in_the_vm_and_imports_its_result() {
    let _lock = lock_process();
    let temp = tempfile::TempDir::new().must("temp dir");
    let _home = set_fake_home(temp.path());
    write_microvm_config(temp.path());
    let (app, manager, repo, id) =
        session_fixture(temp.path(), "cat README.md && printf built > build.txt");
    let world = FakeWorld::new();
    let _fakes = install_fakes(temp.path(), world.clone());

    let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
    let outcome = app
        .run_with_log_sink(&id, RunRequest::default(), sink, None)
        .await;
    if let Err(error) = &outcome {
        let records = LedgerStore::open(&temp.path().join("state"))
            .must("ledger opens")
            .list()
            .must("ledger lists");
        panic!(
            "the VM run settles: {error}; ledger: {:?}",
            records
                .iter()
                .map(|r| (r.state, r.failure.clone()))
                .collect::<Vec<_>>()
        );
    }

    let state = manager.load(&id).must("session loads");
    assert_eq!(state.phase, SessionPhase::Completed, "{:?}", state.phase);
    let reference = state.microvm_imported_ref.clone().unwrap_or_else(|| {
        let log = std::fs::read_to_string(manager.run_log_path(&id)).unwrap_or_default();
        panic!("the import is recorded on the session; run log:\n{log}")
    });
    assert!(
        reference.starts_with(&format!("refs/microvm/{id}/")),
        "one reference per launch: {reference}"
    );
    let commit = ref_commit(&repo, &reference).must("the imported ref exists in the repository");
    assert_eq!(
        git(&repo, &["show", &format!("{reference}:README.md")]),
        "base"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{reference}:build.txt")]),
        "built"
    );
    assert_ne!(commit, "", "the ref names a commit");
    assert_eq!(world.running_count(IMAGE), 0, "the VM was terminated");
}

/// The controller refuses the launch. The run fails, its command never runs on
/// the host, no VM is left, and nothing is imported.
#[tokio::test]
async fn a_refused_launch_fails_the_run_and_runs_nothing_on_the_host() {
    let _lock = lock_process();
    let temp = tempfile::TempDir::new().must("temp dir");
    let _home = set_fake_home(temp.path());
    write_microvm_config(temp.path());
    let marker = "host-ran.txt";
    let (app, manager, repo, id) = session_fixture(temp.path(), &format!("printf ran > {marker}"));
    let world = FakeWorld::new();
    world.script_launch([cruise::microvm::controller::LaunchScript::Reject]);
    let _fakes = install_fakes(temp.path(), world.clone());

    let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
    let outcome = app
        .run_with_log_sink(&id, RunRequest::default(), sink, None)
        .await;

    assert!(outcome.is_err(), "a refused launch must fail the run");
    let state = manager.load(&id).must("session loads");
    assert!(
        matches!(state.phase, SessionPhase::Failed(_)),
        "phase: {:?}",
        state.phase
    );
    assert_eq!(state.microvm_imported_ref, None, "nothing was imported");
    assert!(!repo.join(marker).exists(), "nothing ran on the host");
    assert_eq!(world.running_count(IMAGE), 0, "no VM is left");
}

/// The run is cancelled while its command is running in the VM. The run ends
/// as cancelled, the VM is terminated, and nothing is imported.
#[tokio::test]
async fn a_cancelled_run_stops_the_vm_and_imports_nothing() {
    let _lock = lock_process();
    let temp = tempfile::TempDir::new().must("temp dir");
    let _home = set_fake_home(temp.path());
    write_microvm_config(temp.path());
    let guest_root = temp.path().join("guest-fs");
    let started = guest_root.join("started");
    let (app, manager, _repo, id) =
        session_fixture(temp.path(), "touch /workspace/started; sleep 60");
    let world = FakeWorld::new();
    let _fakes = install_fakes_at(
        temp.path(),
        world.clone(),
        &guest_root,
        common::microvm_fakes::Frames::default(),
    );

    let canceller = {
        let app = app.clone();
        let id = id.clone();
        tokio::spawn(async move {
            // Cancel once the command is really running inside the VM, not
            // while the launch is still starting.
            for _ in 0..600 {
                if started.exists() {
                    return app.cancel_session(&id);
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            false
        })
    };
    let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
    let outcome = app
        .run_with_log_sink(&id, RunRequest::default(), sink, None)
        .await;
    let requested = canceller.await.must("canceller joins");

    assert!(requested, "the session was cancelled while running");
    assert!(
        matches!(outcome, Err(cruise::error::CruiseError::Interrupted)),
        "a cancelled run ends interrupted, got {outcome:?}"
    );
    let state = manager.load(&id).must("session loads");
    assert_ne!(
        state.phase,
        SessionPhase::Completed,
        "a cancelled run is not complete"
    );
    // A cancelled run keeps no results: its VM is terminated without a collect,
    // so nothing is imported.
    assert_eq!(
        state.microvm_imported_ref, None,
        "a cancelled run imports nothing"
    );
    assert_eq!(world.running_count(IMAGE), 0, "the VM was terminated");
}

#[tokio::test]
async fn a_run_cancelled_as_its_vm_launches_returns_and_winds_the_vm_down() {
    let _lock = lock_process();
    let temp = tempfile::TempDir::new().must("temp dir");
    let _home = set_fake_home(temp.path());
    write_microvm_config(temp.path());
    let (app, _manager, _repo, id) = session_fixture(temp.path(), "sleep 60");
    let world = FakeWorld::new();
    let _fakes = install_fakes(temp.path(), world.clone());

    // Cancel the moment the run holds its claim: the launch is still in flight.
    let canceller = {
        let app = app.clone();
        let id = id.clone();
        tokio::spawn(async move {
            for _ in 0..60_000 {
                if app.cancel_session(&id) {
                    return true;
                }
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            false
        })
    };
    let sink: Arc<dyn ApplicationEventSink> = Arc::new(Quiet);
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        app.run_with_log_sink(&id, RunRequest::default(), sink, None),
    )
    .await
    .must("a cancelled run returns without hanging");
    assert!(canceller.await.must("canceller joins"));
    assert!(
        matches!(outcome, Err(cruise::error::CruiseError::Interrupted)),
        "a cancelled run ends interrupted, got {outcome:?}"
    );
    // The run returns only after the VM's termination was issued.
    assert_eq!(world.running_count(IMAGE), 0, "the VM was terminated");
}
