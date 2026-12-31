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

use common::microvm_fakes::{DuplexTransport, FixedEndpoint, Must, git};
use cruise::application::{ApplicationEvent, ApplicationEventSink, CruiseApplication, RunRequest};
use cruise::microvm::config::{NetworkConfig, ResolvedMicrovm};
use cruise::microvm::controller::{FakeController, FakeWorld};
use cruise::microvm::ledger::LedgerStore;
use cruise::microvm::session::{LaunchParts, override_slot};
use cruise::session::{SessionManager, SessionPhase, SessionState, WorkspaceMode};
use cruise::session_config::SessionConfigRef;
use cruise::test_support::{lock_process, set_fake_home};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const RUNTIME: &str = env!("CARGO_BIN_EXE_cruise-runtime");
const IMAGE: &str = "arn:aws:lambda:us-east-1:000000000000:microvm-image:test";

/// The bin directory of the built `cruise-runtime`, so the fake guest's shell
/// finds the pack commands by name.
fn bin_dir() -> PathBuf {
    Path::new(RUNTIME)
        .parent()
        .must("runtime has a directory")
        .to_path_buf()
}

/// A sink that drops every event. The run's outcome is in the session record.
struct Quiet;

impl ApplicationEventSink for Quiet {
    fn send(&self, _: ApplicationEvent) -> cruise::error::Result<()> {
        Ok(())
    }
}

/// The app config that makes a run use the `MicroVM` runner. The region and
/// image are fixed strings: the fake controller never reads them.
fn write_microvm_config(home: &Path) {
    let dir = home.join(".config").join("cruise");
    std::fs::create_dir_all(&dir).must("config dir");
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "runner: microvm\nmicrovm:\n  region: us-east-1\n  imageArn: {IMAGE}\n  egressConnectorArn: arn:aws:lambda:us-east-1:000000000000:network-connector:none\n"
        ),
    )
    .must("write config");
}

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

fn resolved() -> ResolvedMicrovm {
    ResolvedMicrovm {
        profile: None,
        region: "us-east-1".into(),
        image_arn: IMAGE.into(),
        image_version: None,
        image: IMAGE.into(),
        egress_connector_arn: "arn:aws:lambda:us-east-1:000000000000:network-connector:none".into(),
        network: NetworkConfig::default(),
        max_duration_secs: 3600,
        max_concurrent: 2,
        monthly_budget_usd: None,
    }
}

/// Install fake ports for the next launch. The world is returned so the test
/// can check what the controller ended up holding.
fn install_fakes(store_root: &Path, world: Arc<FakeWorld>) -> override_slot::Guard {
    install_fakes_at(store_root, world, &store_root.join("guest-fs"))
}

fn install_fakes_at(
    store_root: &Path,
    world: Arc<FakeWorld>,
    guest_root: &Path,
) -> override_slot::Guard {
    let store = LedgerStore::open(&store_root.join("state")).must("ledger opens");
    // The guest's filesystem: its `/workspace` lands here, not on the host repo.
    std::fs::create_dir_all(guest_root).must("guest root");
    let guest_root = guest_root.to_path_buf();
    override_slot::install(move |_resolved| LaunchParts {
        store,
        controller: Arc::new(FakeController::new(world)),
        endpoints: Arc::new(FixedEndpoint),
        transport: Arc::new(DuplexTransport {
            bin_dir: bin_dir(),
            root: Some(guest_root),
        }),
        resolved: resolved(),
    })
}

/// The commit a ref names in the repository, or `None` when it does not exist.
fn ref_commit(repo: &Path, reference: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--verify", "--quiet", reference])
        .output()
        .must("git runs");
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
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
async fn a_cancelled_run_stops_the_vm_and_keeps_partial_results() {
    let _lock = lock_process();
    let temp = tempfile::TempDir::new().must("temp dir");
    let _home = set_fake_home(temp.path());
    write_microvm_config(temp.path());
    let guest_root = temp.path().join("guest-fs");
    let started = guest_root.join("started");
    let (app, manager, _repo, id) =
        session_fixture(temp.path(), "touch /workspace/started; sleep 60");
    let world = FakeWorld::new();
    let _fakes = install_fakes_at(temp.path(), world.clone(), &guest_root);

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
    // The interrupt keeps the partial results: the interrupted command's
    // `touch` is real work, and the import records it.
    assert!(
        state.microvm_imported_ref.is_some(),
        "the partial results were collected and recorded"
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
