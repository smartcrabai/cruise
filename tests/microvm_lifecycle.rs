//! Replays the launch lifecycle against the real driver and reconciler, with
//! the scripted fake controller and workload. A crash drops the driver future
//! at a chosen controller or workload call, before or after that call's effect.
//! The record on disk, the launch lock files, and the fake world survive; no
//! in-memory state does.
#![cfg(all(unix, feature = "microvm-experimental"))]

use cruise::microvm::controller::{
    Call, CrashPhase, FakeController, FakeWorld, GetOutcome, LaunchScript, TerminateScript,
};
use cruise::microvm::ledger::{
    CONFIRM_MARGIN_SECS, FailureReason, IntentError, Launch, LaunchState, Ledger, LedgerStore,
    Limits, NewIntent,
};
use cruise::microvm::lifecycle::{
    COLLECT_LIMIT, Clock, Env, FakeWorkload, HOOK_TIMEOUT, IDENTITY_PROOF_LIMIT_SECS, ManualClock,
    Settled, WorkloadEnd, begin, begin_and_drive, drive, step,
};
use cruise::microvm::reconcile::{ReconciledAction, Report, reconcile};
use std::sync::{Arc, Barrier};
use std::time::Duration;

/// Fixture steps must fail loudly with context; `expect` is denied by the lint policy.
trait Must<T> {
    fn must(self, context: &str) -> T;
}

impl<T, E: std::fmt::Debug> Must<T> for Result<T, E> {
    fn must(self, context: &str) -> T {
        self.unwrap_or_else(|error| panic!("{context}: {error:?}"))
    }
}

impl<T> Must<T> for Option<T> {
    fn must(self, context: &str) -> T {
        self.unwrap_or_else(|| panic!("{context}: missing"))
    }
}

const IMAGE: &str = "test-image";
const SESSION: &str = "session-a";
const LIFETIME: u64 = 3600;

struct Harness {
    _dir: tempfile::TempDir,
    store: LedgerStore,
    world: Arc<FakeWorld>,
    controller: FakeController,
    workload: FakeWorkload,
    clock: ManualClock,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().must("tempdir");
        let store = LedgerStore::open(dir.path()).must("open store");
        let world = FakeWorld::new();
        Self {
            _dir: dir,
            store,
            controller: FakeController::new(world.clone()),
            workload: FakeWorkload::new(world.clone()),
            world,
            clock: ManualClock::new(1_000_000),
        }
    }

    fn env(&self) -> Env<'_> {
        Env {
            store: &self.store,
            controller: &self.controller,
            workload: &self.workload,
            clock: &self.clock,
            cancel: None,
        }
    }

    fn intent(&self, session: &str) -> Launch {
        self.store
            .create_intent(&new_intent(session), Limits::default(), self.clock.now())
            .must("intent")
    }

    fn record_path(&self, launch_id: &str) -> std::path::PathBuf {
        self.store.dir().join(format!("{launch_id}.json"))
    }
}

fn new_intent(session: &str) -> NewIntent {
    NewIntent {
        session: session.into(),
        image: IMAGE.into(),
        base_commit: "base-commit".into(),
        base_tree: "base-tree".into(),
        max_lifetime_secs: LIFETIME,
    }
}

/// Run `work` until the scheduled crash drops it. `None` means the crash fired.
async fn until_crash<T>(world: &FakeWorld, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        result = work => Some(result),
        () = world.crashed() => None,
    }
}

fn count(world: &FakeWorld, predicate: impl Fn(&Call) -> bool) -> usize {
    world.calls().iter().filter(|call| predicate(call)).count()
}

fn launches(world: &FakeWorld) -> usize {
    count(world, |call| matches!(call, Call::Launch { .. }))
}

fn terminates(world: &FakeWorld) -> usize {
    count(world, |call| matches!(call, Call::Terminate { .. }))
}

fn hooks(world: &FakeWorld, name: &str) -> usize {
    count(
        world,
        |call| matches!(call, Call::Hook { name: n, .. } if *n == name),
    )
}

/// Run a launch to its close in this process, polling a running workload each
/// time it reports `Waiting`.
async fn run_to_close(
    env: &Env<'_>,
    launch: &mut Launch,
) -> Result<Settled, cruise::microvm::ledger::LedgerError> {
    begin(env, launch).await?;
    for _ in 0..1_000 {
        if let settled @ Settled::Closed(_) = drive(env, launch).await? {
            return Ok(settled);
        }
    }
    panic!("the workflow never finished");
}

/// Reconcile until no open record is waiting. Each pass moves the clock past
/// every deadline, so a launch that can never be confirmed becomes overdue.
async fn settle(harness: &Harness) -> Report {
    for _ in 0..4 {
        let report = reconcile(&harness.env()).await.must("reconcile");
        let waiting = report.actions.iter().any(|action| {
            matches!(
                action,
                ReconciledAction::Settled { state, .. } if state.is_open()
            ) || matches!(action, ReconciledAction::Busy { .. })
        });
        if !waiting {
            return report;
        }
        harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    }
    panic!("reconciliation did not settle");
}

/// Every record must be closed, with no VM left running, and at most one launch.
fn assert_converged(harness: &Harness, launch_id: &str, context: &str) {
    let ledger = harness.store.load(launch_id).must("load record");
    assert!(
        !ledger.state.is_open(),
        "{context}: still {:?}",
        ledger.state
    );
    assert!(
        !ledger.unconfirmed || ledger.state == LaunchState::Failed,
        "{context}: closed while flagged"
    );
    assert_eq!(launches(&harness.world), 1, "{context}: launch calls");
    assert_eq!(
        harness.world.running_count(IMAGE),
        0,
        "{context}: VM still running"
    );
    match ledger.state {
        LaunchState::Terminated => {
            assert!(ledger.failure.is_none(), "{context}");
            assert!(
                terminates(&harness.world) >= 1,
                "{context}: success without a terminate"
            );
            assert!(
                hooks(&harness.world, "collect") >= 1,
                "{context}: success without collect"
            );
        }
        LaunchState::Interrupted | LaunchState::Failed => {
            assert!(
                ledger.failure.is_some(),
                "{context}: failure without reason"
            );
        }
        LaunchState::ClosedUnconfirmed => {
            assert_eq!(
                ledger.failure,
                Some(FailureReason::Unconfirmed),
                "{context}"
            );
        }
        other => panic!("{context}: unexpected closed state {other:?}"),
    }
}

#[tokio::test]
async fn the_launching_state_is_on_disk_before_the_launch_call() {
    let harness = Harness::new();
    harness.world.crash_at(0, CrashPhase::Before);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    let crashed = until_crash(
        &harness.world,
        async move { begin(&env, &mut launch).await },
    )
    .await;
    assert!(crashed.is_none());
    let on_disk = harness.store.load(&launch_id).must("load");
    assert_eq!(on_disk.state, LaunchState::Launching);
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn a_crash_at_every_call_boundary_converges_on_reconcile() {
    let events = {
        let harness = Harness::new();
        harness.workload.running_polls(2);
        let mut launch = harness.intent(SESSION);
        let settled = run_to_close(&harness.env(), &mut launch)
            .await
            .must("healthy run");
        assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
        harness.world.event_count()
    };
    for index in 0..events {
        for phase in [CrashPhase::Before, CrashPhase::After] {
            let context = format!("crash {phase:?} event {index}");
            let harness = Harness::new();
            harness.workload.running_polls(2);
            harness.world.crash_at(index, phase);
            let mut launch = harness.intent(SESSION);
            let launch_id = launch.ledger().launch_id.clone();
            let env = harness.env();
            let crashed = until_crash(&harness.world, async move {
                run_to_close(&env, &mut launch).await
            })
            .await;
            assert!(crashed.is_none(), "{context}: no crash fired");
            harness.world.clear_crash();
            settle(&harness).await;
            assert_converged(&harness, &launch_id, &context);
        }
    }
}

#[tokio::test]
async fn a_crash_at_every_call_boundary_during_recovery_converges() {
    async fn unknown_launch_with_vm() -> (Harness, String) {
        let harness = Harness::new();
        harness
            .world
            .script_launch([LaunchScript::Unknown { vm_exists: true }]);
        let mut launch = harness.intent(SESSION);
        let env = harness.env();
        begin(&env, &mut launch).await.must("begin");
        assert_eq!(launch.ledger().state, LaunchState::Unknown);
        let launch_id = launch.ledger().launch_id.clone();
        (harness, launch_id)
    }

    let events = {
        let (harness, _) = unknown_launch_with_vm().await;
        let base = harness.world.event_count();
        settle(&harness).await;
        harness.world.event_count() - base
    };
    for offset in 0..events {
        for phase in [CrashPhase::Before, CrashPhase::After] {
            let context = format!("recovery crash {phase:?} at offset {offset}");
            let (harness, launch_id) = unknown_launch_with_vm().await;
            let base = harness.world.event_count();
            harness.world.crash_at(base + offset, phase);
            let crashed = until_crash(&harness.world, settle(&harness)).await;
            assert!(crashed.is_none(), "{context}: no crash fired");
            harness.world.clear_crash();
            settle(&harness).await;
            assert_converged(&harness, &launch_id, &context);
            let ledger = harness.store.load(&launch_id).must("load");
            assert_eq!(ledger.state, LaunchState::Failed, "{context}");
        }
    }
}

#[tokio::test]
async fn an_unknown_launch_whose_vm_exists_is_found_by_nonce_and_terminated() {
    let harness = Harness::new();
    harness
        .world
        .script_launch([LaunchScript::Unknown { vm_exists: true }]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    let ledger = harness.store.load(&launch.ledger().launch_id).must("load");
    assert_eq!(ledger.failure, Some(FailureReason::LaunchUnknownRecovered));
    assert_eq!(launches(&harness.world), 1);
    assert_eq!(terminates(&harness.world), 1);
    assert_eq!(
        hooks(&harness.world, "start"),
        0,
        "the recovered VM must not work"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn an_unknown_launch_without_a_vm_closes_unconfirmed_only_after_the_deadline() {
    let harness = Harness::new();
    harness
        .world
        .script_launch([LaunchScript::Unknown { vm_exists: false }]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Unknown));

    let deadline_secs = LIFETIME + CONFIRM_MARGIN_SECS;
    harness.clock.advance(deadline_secs - 1);
    let settled = drive(&harness.env(), &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Unknown));

    harness.clock.advance(1);
    let settled = drive(&harness.env(), &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::ClosedUnconfirmed));
    assert_eq!(
        launches(&harness.world),
        1,
        "an unknown launch is never re-sent"
    );
    assert_eq!(terminates(&harness.world), 0);
    assert_eq!(
        harness
            .store
            .load(&launch.ledger().launch_id)
            .must("load")
            .failure,
        Some(FailureReason::Unconfirmed)
    );
}

#[tokio::test]
async fn a_lost_terminate_response_is_not_success_until_an_independent_get_confirms() {
    let harness = Harness::new();
    harness
        .world
        .script_terminate([TerminateScript::HonorLostResponse]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));

    let calls = harness.world.calls();
    let terminate_at = calls
        .iter()
        .position(|call| matches!(call, Call::Terminate { .. }))
        .must("terminate");
    assert!(
        calls[terminate_at + 1..]
            .iter()
            .any(|call| matches!(call, Call::Get { .. })),
        "success must follow a get after the terminate"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn an_ignored_terminate_is_reissued_on_reconcile_and_not_reported_early() {
    let harness = Harness::new();
    harness.world.script_terminate([TerminateScript::Ignore]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert_eq!(terminates(&harness.world), 1);
    assert_eq!(
        harness.world.running_count(IMAGE),
        1,
        "the VM is still running"
    );
    let launch_id = launch.ledger().launch_id.clone();
    drop(launch);

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Settled {
            launch_id,
            state: LaunchState::Terminated,
        }]
    );
    assert_eq!(
        terminates(&harness.world),
        2,
        "the retry is the only extra terminate"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn a_not_found_get_is_not_termination_proof() {
    let harness = Harness::new();
    // The first get sees the running VM; the confirming get after terminate lags.
    harness
        .world
        .script_get([GetOutcome::Running, GetOutcome::NotFound]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert_eq!(
        hooks(&harness.world, "reap_transport"),
        0,
        "no reap before confirmation"
    );

    let settled = drive(&harness.env(), &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
}

/// Regression for finding 2. A launch with a known VM whose termination is
/// never confirmed must stay open, keep its slot, and keep the live VM under
/// management. The old code closed it as unconfirmed while the VM ran.
#[tokio::test]
async fn an_unconfirmed_termination_with_a_known_vm_stays_open_and_retries() {
    let harness = Harness::new();
    harness.world.set_terminate_default(TerminateScript::Ignore);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    drop(launch);

    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Settled {
            launch_id: launch_id.clone(),
            state: LaunchState::Terminating,
        }],
        "the launch must stay open past its deadline"
    );
    let ledger = harness.store.load(&launch_id).must("load");
    assert!(ledger.unconfirmed, "the overdue launch must be flagged");
    assert!(ledger.vm_id.is_some());
    assert!(
        harness
            .world
            .is_running(ledger.vm_id.as_deref().must("vm id")),
        "the fake VM is still alive, and the record must still own it"
    );
    assert_eq!(harness.world.running_count(IMAGE), 1);

    harness.world.set_terminate_default(TerminateScript::Honor);
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Settled {
            launch_id: launch_id.clone(),
            state: LaunchState::Failed,
        }]
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
    assert!(harness.store.load(&launch_id).must("load").unconfirmed);
}

#[tokio::test]
async fn a_restart_before_workflow_done_interrupts_and_never_resumes_the_workflow() {
    let harness = Harness::new();
    harness.workload.running_polls(5);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Executing));
    let launch_id = launch.ledger().launch_id.clone();
    // The daemon is gone. A new one knows only what is on disk.
    drop(launch);

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Settled {
            launch_id: launch_id.clone(),
            state: LaunchState::Interrupted,
        }]
    );
    assert_eq!(
        hooks(&harness.world, "start"),
        1,
        "the workflow was not started again"
    );
    assert_eq!(hooks(&harness.world, "stop"), 1);
    assert_eq!(
        hooks(&harness.world, "collect"),
        1,
        "partial results are collected once"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
    assert!(matches!(
        harness.store.load(&launch_id).must("load").failure,
        Some(FailureReason::Interrupted { .. })
    ));
}

#[tokio::test]
async fn a_restart_after_workflow_done_collects_and_terminates_to_success() {
    let collect_index = {
        let harness = Harness::new();
        let mut launch = harness.intent(SESSION);
        run_to_close(&harness.env(), &mut launch)
            .await
            .must("healthy run");
        harness
            .world
            .calls()
            .iter()
            .position(|call| {
                matches!(
                    call,
                    Call::Hook {
                        name: "collect",
                        ..
                    }
                )
            })
            .must("collect call")
    };

    let harness = Harness::new();
    harness.world.crash_at(collect_index, CrashPhase::Before);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    let crashed = until_crash(&harness.world, async move {
        run_to_close(&env, &mut launch).await
    })
    .await;
    assert!(crashed.is_none());
    assert_eq!(
        harness.store.load(&launch_id).must("load").state,
        LaunchState::WorkflowDone
    );
    harness.world.clear_crash();

    settle(&harness).await;
    let ledger = harness.store.load(&launch_id).must("load");
    assert_eq!(ledger.state, LaunchState::Terminated);
    assert_eq!(hooks(&harness.world, "start"), 1, "the workflow ran once");
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

/// Regression for finding 11. Results lost after `workflow_done` must not close as success.
#[tokio::test]
async fn lost_results_close_as_a_failure_with_the_reason_recorded() {
    let harness = Harness::new();
    harness.workload.fail_collect();
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    let ledger = harness.store.load(&launch.ledger().launch_id).must("load");
    assert!(matches!(
        ledger.failure,
        Some(FailureReason::CollectFailed { .. })
    ));
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn a_failed_workload_interrupts_and_still_confirms_termination() {
    let harness = Harness::new();
    harness.workload.end_with(WorkloadEnd::Failed);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Interrupted));
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn the_cut_off_interrupts_a_workload_that_runs_past_the_maximum_lifetime() {
    let harness = Harness::new();
    harness.workload.running_polls(1_000);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Executing));

    harness.clock.advance(LIFETIME);
    let settled = drive(&harness.env(), &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Interrupted));
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn a_rejected_launch_has_no_vm_and_is_written_as_rejected() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::Reject]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Rejected));
    assert_eq!(terminates(&harness.world), 0);
    let raw = std::fs::read_to_string(harness.record_path(&launch.ledger().launch_id))
        .must("read record");
    assert!(raw.contains("\"state\": \"rejected\""), "{raw}");
}

#[tokio::test]
async fn reconcile_converges_and_issues_no_second_terminate() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    drop(launch);
    let before = harness.world.event_count();
    let first = reconcile(&harness.env()).await.must("first");
    let second = reconcile(&harness.env()).await.must("second");
    assert_eq!(first, Report::default());
    assert_eq!(second, Report::default());
    assert_eq!(
        harness.world.event_count(),
        before,
        "no controller call after closure"
    );
    assert_eq!(terminates(&harness.world), 1);
}

/// Regression for finding 6. The VM returned by launch does not prove our
/// nonce, and our own VM is elsewhere. The old code terminated only the
/// returned VM and closed as failed, leaving ours running.
#[tokio::test]
async fn an_identity_mismatch_hunts_our_own_vm_by_nonce_before_closing() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::AcceptWithDecoy]);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    // The hunt terminates our own VM at once. The record stays open until the deadline.
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert_eq!(
        harness.world.running_count(IMAGE),
        0,
        "our VM must not be left running"
    );
    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let settled = drive(&harness.env(), &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    assert_eq!(
        harness
            .store
            .load(&launch.ledger().launch_id)
            .must("load")
            .failure,
        Some(FailureReason::IdentityMismatch)
    );
    assert_eq!(hooks(&harness.world, "start"), 0);
}

#[tokio::test]
async fn an_identity_mismatch_without_another_vm_fails_once_the_returned_vm_is_gone() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    assert_eq!(launch.ledger().state, LaunchState::Accepted);
    let vm_id = launch.ledger().vm_id.clone().must("vm id");
    harness.world.tamper_nonce(&vm_id, "a-different-nonce");

    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert_eq!(harness.world.running_count(IMAGE), 0);
    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    assert_eq!(
        harness
            .store
            .load(&launch.ledger().launch_id)
            .must("load")
            .failure,
        Some(FailureReason::IdentityMismatch)
    );
    assert_eq!(hooks(&harness.world, "start"), 0);
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn a_vm_appearing_after_an_unconfirmed_close_is_terminated_only_by_its_nonce() {
    let harness = Harness::new();
    harness
        .world
        .script_launch([LaunchScript::Unknown { vm_exists: false }]);
    let mut launch = harness.intent(SESSION);
    begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS);
    let settled = drive(&harness.env(), &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::ClosedUnconfirmed));
    let nonce = launch.ledger().nonce.clone();
    let launch_id = launch.ledger().launch_id.clone();
    drop(launch);

    let ours = harness.world.inject_vm(IMAGE, &nonce);
    let foreign = harness.world.inject_vm(IMAGE, "someone-else");
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![
            ReconciledAction::OrphanTerminated {
                launch_id: launch_id.clone(),
                vm_id: ours.clone(),
            },
            ReconciledAction::Unclaimed {
                vm_id: foreign.clone(),
            },
        ]
    );
    assert!(!harness.world.is_running(&ours));
    assert!(
        harness.world.is_running(&foreign),
        "a VM without our nonce is left alone"
    );
}

/// Regression for finding 1. A launch held by a live driver is left alone by
/// reconcile. The old code had no lock and interrupted the workflow.
#[tokio::test]
async fn a_launch_held_by_a_live_driver_is_reported_busy_and_left_alone() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    assert_eq!(launch.ledger().state, LaunchState::Accepted);

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Busy {
            launch_id: launch_id.clone()
        }]
    );
    assert_eq!(
        hooks(&harness.world, "stop"),
        0,
        "a live workflow must not be stopped"
    );
    assert_eq!(harness.world.running_count(IMAGE), 1);
    assert_eq!(
        harness.store.load(&launch_id).must("load").state,
        LaunchState::Accepted
    );

    // The live driver finishes normally.
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
}

/// Regression for finding 1. An intent held by its creator must not be turned
/// into `unknown` by reconcile, and the creator's launch must send exactly once.
#[tokio::test]
async fn an_intent_held_by_its_creator_is_not_moved_to_unknown_and_launches_once() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Busy {
            launch_id: launch_id.clone()
        }]
    );
    assert_eq!(
        harness.store.load(&launch_id).must("load").state,
        LaunchState::Intent
    );

    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
    assert_eq!(launches(&harness.world), 1);
}

/// Regression for finding 1. A stale copy of a record can neither reopen a
/// closed launch nor overwrite a newer revision.
#[tokio::test]
async fn a_stale_copy_cannot_reopen_a_closed_launch_or_overwrite_a_newer_revision() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let stale_intent = launch.ledger().clone();
    begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    let closed = harness.store.load(&stale_intent.launch_id).must("load");
    assert_eq!(closed.state, LaunchState::Terminated);

    let reopen = Ledger {
        revision: closed.revision,
        ..stale_intent.clone()
    };
    assert!(
        matches!(
            harness.store.persist(reopen),
            Err(cruise::microvm::ledger::LedgerError::Closed { .. })
        ),
        "a closed record must refuse every write"
    );

    let other = harness.intent("session-b");
    let other_id = other.ledger().launch_id.clone();
    let rewind = Ledger {
        revision: 0,
        ..other.ledger().clone()
    };
    assert!(
        matches!(
            harness.store.persist(rewind),
            Err(cruise::microvm::ledger::LedgerError::Conflict { .. })
        ),
        "a write naming a stale revision must be refused"
    );
    assert_eq!(harness.store.load(&other_id).must("load").revision, 1);
    drop(other);
}

/// Regression for finding 1. The lock is taken before the record is visible,
/// and it is released only when the holder drops it.
#[tokio::test]
async fn a_claim_fails_while_the_driver_holds_the_launch_and_succeeds_after() {
    let harness = Harness::new();
    let launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    assert!(harness.store.claim(&launch_id).must("claim").is_none());
    drop(launch);
    assert!(harness.store.claim(&launch_id).must("claim").is_some());
}

/// Regression for finding 3. A damaged record is reported, and the healthy
/// launches are still cleaned up. Strict intent creation still refuses.
#[tokio::test]
async fn one_damaged_record_does_not_stop_the_others_from_being_cleaned_up() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    assert_eq!(launch.ledger().state, LaunchState::Accepted);
    drop(launch);

    std::fs::write(harness.store.dir().join("damaged.json"), b"{ not json").must("write");
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(report.errors.len(), 1, "{report:?}");
    // The launch's probe never ran, so its identity is unproven. It stays open
    // flagged until the deadline, but its VM is terminated and it is not left running.
    assert!(
        matches!(
            report.actions.as_slice(),
            [ReconciledAction::Settled {
                state: LaunchState::Terminating,
                ..
            }]
        ),
        "{report:?}"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
    assert!(matches!(
        harness
            .store
            .create_intent(&new_intent("session-b"), Limits::default(), 0),
        Err(IntentError::Ledger(_))
    ));
}

/// Regression for finding 9. A record with fields this version does not know is
/// refused, and is left as it is.
#[tokio::test]
async fn a_record_with_unknown_fields_is_refused_and_not_driven() {
    let harness = Harness::new();
    let launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    drop(launch);

    let path = harness.record_path(&launch_id);
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).must("read")).must("parse");
    json["ttl_secs"] = serde_json::json!(900);
    std::fs::write(&path, serde_json::to_vec_pretty(&json).must("encode")).must("write");

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert!(report.actions.is_empty(), "{report:?}");
    assert_eq!(report.errors.len(), 1, "{report:?}");
    assert!(
        report.errors[0].message.contains("ttl_secs"),
        "{:?}",
        report.errors
    );
    assert_eq!(
        harness.world.event_count(),
        0,
        "a refused record is never driven"
    );
}

/// Regression for finding 7. The controller is asked to enforce the maximum
/// lifetime. There is no separate TTL.
#[tokio::test]
async fn the_controller_is_asked_for_the_hard_lifetime_and_no_ttl_exists() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    let vm_id = launch.ledger().vm_id.clone().must("vm id");
    assert_eq!(harness.world.max_lifetime_of(&vm_id), Some(LIFETIME));
    let raw = std::fs::read_to_string(harness.record_path(&launch.ledger().launch_id)).must("read");
    assert!(!raw.contains("ttl"), "{raw}");
}

/// Regression for finding 8. A failed listing and an unreachable VM are
/// reported, not passed over as a clean sweep.
#[tokio::test]
async fn an_unavailable_listing_and_an_unreachable_vm_are_reported() {
    let harness = Harness::new();
    harness
        .world
        .script_launch([LaunchScript::Unknown { vm_exists: false }]);
    let mut launch = harness.intent(SESSION);
    begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    drop(launch);
    let stranger = harness.world.inject_vm(IMAGE, "stranger");
    harness.world.set_reachable(&stranger, false);

    harness.world.set_list_unavailable(true);
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert!(
        report
            .actions
            .contains(&ReconciledAction::SweepUnavailable {
                image: IMAGE.into()
            }),
        "{report:?}"
    );

    harness.world.set_list_unavailable(false);
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert!(
        report.actions.contains(&ReconciledAction::Unidentified {
            vm_id: stranger.clone()
        }),
        "{report:?}"
    );
    assert!(harness.world.is_running(&stranger));
}

/// Regression for finding 4. A hung guest hook is bounded, and termination
/// still happens. The old code waited on the hook forever. Paused time makes
/// the 60-second bound fire without any wall-clock wait.
#[tokio::test(start_paused = true)]
async fn a_hung_stop_hook_is_bounded_and_the_vm_is_still_terminated() {
    let harness = Harness::new();
    harness.workload.running_polls(100);
    let mut launch = harness.intent(SESSION);
    let settled = begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Executing));
    drop(launch);
    harness.workload.hang("stop");

    let report = tokio::time::timeout(Duration::from_secs(3600), reconcile(&harness.env()))
        .await
        .must("reconcile must not hang on the guest")
        .must("reconcile");
    assert!(
        matches!(
            report.actions.as_slice(),
            [ReconciledAction::Settled {
                state: LaunchState::Interrupted,
                ..
            }]
        ),
        "{report:?}"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

/// A collect longer than the default hook limit completes when its own budget
/// covers the export. Paused time makes both limits fire without a wait.
#[tokio::test(start_paused = true)]
async fn a_collect_longer_than_the_hook_limit_completes_within_its_budget() {
    let harness = Harness::new();
    harness
        .workload
        .slow_collect(HOOK_TIMEOUT + Duration::from_secs(30), HOOK_TIMEOUT * 3);
    let mut launch = harness.intent(SESSION);
    let settled = run_to_close(&harness.env(), &mut launch)
        .await
        .must("healthy run");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

/// A collect that outlasts its budget is cut off, and the lost results are
/// recorded as a collect failure rather than success.
#[tokio::test(start_paused = true)]
async fn a_collect_past_its_budget_is_cut_off_and_recorded_as_lost() {
    let harness = Harness::new();
    harness
        .workload
        .slow_collect(HOOK_TIMEOUT + Duration::from_secs(30), HOOK_TIMEOUT);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let settled = run_to_close(&harness.env(), &mut launch)
        .await
        .must("the run still settles");
    assert_ne!(settled, Settled::Closed(LaunchState::Terminated));
    assert!(
        matches!(
            harness.store.load(&launch_id).must("load").failure,
            Some(cruise::microvm::ledger::FailureReason::CollectFailed { .. })
        ),
        "the lost results must be recorded"
    );
}

/// Regression for finding 4. A recovered unknown VM never touches the agent or tunnel hooks.
#[tokio::test(start_paused = true)]
async fn a_recovered_unknown_vm_never_waits_on_the_agent() {
    let harness = Harness::new();
    harness
        .world
        .script_launch([LaunchScript::Unknown { vm_exists: true }]);
    harness.workload.hang("wait_for_agent");
    harness.workload.hang("close_tunnel");
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    let settled = tokio::time::timeout(Duration::from_secs(3600), drive(&env, &mut launch))
        .await
        .must("drive must not hang on an agent that never started")
        .must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    assert_eq!(hooks(&harness.world, "wait_for_agent"), 0);
    assert_eq!(hooks(&harness.world, "close_tunnel"), 0);
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

/// Regression for finding 5. A write that fails leaves the in-memory record at
/// the last persisted state, so the driver never reports success it did not record.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_write_leaves_the_in_memory_record_at_the_last_persisted_state() {
    use std::os::unix::fs::PermissionsExt as _;
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    let dir = harness.store.dir().to_path_buf();

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).must("lock dir");
    let result = drive(&env, &mut launch).await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).must("unlock dir");
    assert!(result.is_err());
    assert_eq!(launch.ledger().state, LaunchState::Accepted);
    assert_eq!(
        harness.store.load(&launch_id).must("load").state,
        LaunchState::Accepted
    );

    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
}

#[test]
fn concurrent_intents_for_one_session_have_exactly_one_winner() {
    let dir = tempfile::tempdir().must("tempdir");
    let store = LedgerStore::open(dir.path()).must("open");
    let racers = 8;
    let barrier = Barrier::new(racers);
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..racers)
            .map(|_| {
                let store = store.clone();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    store.create_intent(
                        &new_intent(SESSION),
                        Limits {
                            max_concurrent: racers,
                        },
                        0,
                    )
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().must("racer"))
            .collect()
    });
    let winners = results.iter().filter(|result| result.is_ok()).count();
    assert_eq!(winners, 1);
    assert!(
        results
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|error| { matches!(error, IntentError::SessionBusy { .. }) })
    );
    assert_eq!(store.list().must("list").len(), 1);
}

#[tokio::test]
async fn max_concurrent_refuses_new_intents_until_an_open_launch_closes() {
    let harness = Harness::new();
    let limits = Limits { max_concurrent: 1 };
    let mut first = harness
        .store
        .create_intent(&new_intent("a"), limits, 0)
        .must("first intent");
    assert!(matches!(
        harness.store.create_intent(&new_intent("a"), limits, 0),
        Err(IntentError::SessionBusy { .. })
    ));
    assert!(matches!(
        harness.store.create_intent(&new_intent("b"), limits, 0),
        Err(IntentError::AtLimit { open: 1, limit: 1 })
    ));

    begin_and_drive(&harness.env(), &mut first)
        .await
        .must("drive first");
    drop(first);
    harness
        .store
        .create_intent(&new_intent("b"), limits, 0)
        .must("a closed launch frees its slot");
}

#[test]
fn intents_outside_the_allowed_lifetime_are_refused() {
    let dir = tempfile::tempdir().must("tempdir");
    let store = LedgerStore::open(dir.path()).must("open");
    let too_long = NewIntent {
        max_lifetime_secs: 28_801,
        ..new_intent("a")
    };
    assert!(matches!(
        store.create_intent(&too_long, Limits::default(), 0),
        Err(IntentError::Invalid(_))
    ));
    let too_short = NewIntent {
        max_lifetime_secs: 600,
        ..new_intent("a")
    };
    assert!(matches!(
        store.create_intent(&too_short, Limits::default(), 0),
        Err(IntentError::Invalid(_))
    ));
    assert_eq!(store.list().must("list").len(), 0);
}

fn gets(world: &FakeWorld) -> usize {
    count(world, |call| matches!(call, Call::Get { .. }))
}

/// Regression for review 2, finding 1. The wrong VM is terminated, and our own
/// VM runs but does not answer probes. The hunt must not count that as clear:
/// the record stays open and flagged, and once our VM answers, the sweep still
/// finds it by nonce and terminates it.
#[tokio::test]
async fn an_unreachable_vm_of_ours_keeps_the_mismatch_record_open_and_in_the_sweep() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::AcceptWithDecoy]);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    let decoy = launch.ledger().vm_id.clone().must("decoy");
    let ours = harness
        .world
        .running_vms(IMAGE)
        .into_iter()
        .find(|id| *id != decoy)
        .must("our VM");
    harness.world.set_reachable(&ours, false);

    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert!(
        harness.world.is_running(&ours),
        "an unreachable VM is not clear"
    );
    assert!(harness.store.load(&launch_id).must("load").unconfirmed);

    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    assert!(
        harness.world.is_running(&ours),
        "closing does not touch our VM"
    );
    // Our VM was never proven gone, so the close must stay flagged, not look clean.
    assert!(harness.store.load(&launch_id).must("load").unconfirmed);
    drop(launch);

    harness.world.set_reachable(&ours, true);
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::OrphanTerminated {
            launch_id,
            vm_id: ours.clone(),
        }]
    );
    assert!(!harness.world.is_running(&ours));
}

/// Regression for review 2, finding 2. The driver dies before its probe, and
/// the returned VM is the decoy. The unproven launch must hunt our own VM even
/// though it was interrupted, and it must not run the workload's stop or
/// collect hooks against a VM that never proved its identity.
#[tokio::test]
async fn an_unproven_launch_is_hunted_and_gets_no_workload_hooks_when_interrupted() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::AcceptWithDecoy]);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    begin(&harness.env(), &mut launch).await.must("begin");
    drop(launch);

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Settled {
            launch_id: launch_id.clone(),
            state: LaunchState::Terminating,
        }]
    );
    assert_eq!(
        hooks(&harness.world, "stop"),
        0,
        "no stop for an unproven VM"
    );
    assert_eq!(
        hooks(&harness.world, "collect"),
        0,
        "no collect for an unproven VM"
    );
    assert_eq!(
        harness.world.running_count(IMAGE),
        0,
        "the hunt must terminate our own VM"
    );
    let ledger = harness.store.load(&launch_id).must("load");
    assert!(!ledger.identity_proven);
    assert!(ledger.unconfirmed);

    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let report = reconcile(&harness.env()).await.must("reconcile");
    assert_eq!(
        report.actions,
        vec![ReconciledAction::Settled {
            launch_id: launch_id.clone(),
            state: LaunchState::Failed,
        }]
    );
    assert_eq!(hooks(&harness.world, "stop"), 0);
    assert_eq!(
        harness.store.load(&launch_id).must("load").state,
        LaunchState::Failed
    );
}

/// Regression for review 2, finding 3. Once the termination is confirmed it is
/// persisted, so a later pass does not depend on the controller still knowing
/// the VM. Without that, a forgotten VM would hold the record open forever.
#[tokio::test]
async fn a_confirmed_termination_survives_failed_cleanup_and_a_forgotten_vm() {
    let harness = Harness::new();
    harness.workload.fail("delete_home");
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    let settled = begin_and_drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    let ledger = harness.store.load(&launch.ledger().launch_id).must("load");
    assert!(
        ledger.vm_terminated,
        "the confirmation must be on disk before cleanup"
    );

    harness
        .world
        .forget_vm(&launch.ledger().vm_id.clone().must("vm"));
    let gets_before = gets(&harness.world);
    harness.workload.clear_failures();
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
    assert_eq!(
        gets(&harness.world),
        gets_before,
        "no get once termination is persisted"
    );
}

/// Regression for review 2, finding 3. A VM the controller forgets before
/// confirmation can never be confirmed. The record stays open and flagged, and
/// it does not close after the deadline either.
#[tokio::test]
async fn a_vm_forgotten_before_confirmation_stays_open_and_flagged() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    harness
        .world
        .forget_vm(&launch.ledger().vm_id.clone().must("vm"));

    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert!(harness.store.load(&launch_id).must("load").unconfirmed);

    harness.clock.advance(LIFETIME);
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
}

/// Regression for review 2, finding 4. A cleanup failure is reported with its
/// cause, not silently left as a waiting record.
#[tokio::test]
async fn a_failed_cleanup_is_reported_with_its_cause() {
    let harness = Harness::new();
    harness.workload.fail("reap_transport");
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    drop(launch);

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert!(
        report.actions.contains(&ReconciledAction::CleanupFailed {
            launch_id: launch_id.clone(),
            detail: "reap_transport: scripted reap_transport failure".into(),
        }),
        "{report:?}"
    );
    assert!(report.actions.contains(&ReconciledAction::Settled {
        launch_id,
        state: LaunchState::Terminating,
    }));
}

/// Regression for review 2, finding 5. A probe that never answers is
/// unreachable, so a live driver is never stuck holding the lock, and other
/// records still settle. Paused time fires the 30-second bound without waiting.
#[tokio::test(start_paused = true)]
async fn a_hung_probe_is_unreachable_and_does_not_hold_up_other_records() {
    let harness = Harness::new();
    harness.world.script_launch([
        LaunchScript::Accept,
        LaunchScript::Unknown { vm_exists: false },
    ]);
    harness.world.hang_controller("probe");
    let mut accepted = harness.intent(SESSION);
    let accepted_id = accepted.ledger().launch_id.clone();
    begin(&harness.env(), &mut accepted)
        .await
        .must("begin accepted");
    drop(accepted);
    let mut unknown = harness.intent("session-b");
    let unknown_id = unknown.ledger().launch_id.clone();
    begin(&harness.env(), &mut unknown)
        .await
        .must("begin unknown");
    drop(unknown);
    harness.world.inject_vm(IMAGE, "stranger");
    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);

    let report = tokio::time::timeout(Duration::from_secs(3600), reconcile(&harness.env()))
        .await
        .must("reconcile must not hang on a probe")
        .must("reconcile");
    assert!(
        report.actions.contains(&ReconciledAction::Settled {
            launch_id: unknown_id,
            state: LaunchState::ClosedUnconfirmed,
        }),
        "{report:?}"
    );
    // Past the deadline a dirty hunt closes the record, flagged as a failure.
    assert!(
        report.actions.contains(&ReconciledAction::Settled {
            launch_id: accepted_id,
            state: LaunchState::Failed,
        }),
        "{report:?}"
    );
    assert!(
        report
            .actions
            .iter()
            .any(|action| matches!(action, ReconciledAction::Unidentified { .. })),
        "{report:?}"
    );
}

/// Regression for review 2, finding 6. The rename lands, the directory sync
/// fails, and the record on disk is already the new state. Memory must match
/// that state, so the next pass continues instead of retrying a stale revision.
#[tokio::test]
async fn a_failed_directory_sync_after_the_rename_does_not_wedge_the_driver() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    harness.store.fail_next_directory_sync();

    assert!(drive(&env, &mut launch).await.is_err());
    assert_eq!(launch.ledger().state, LaunchState::Verified);
    assert_eq!(
        harness.store.load(&launch_id).must("load").state,
        LaunchState::Verified
    );
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Terminated));
}

/// Regression for review 2, finding 7. A damaged record may own a VM in any
/// image, so with a fault present every readable image is listed, and a stray
/// VM is reported even when no unproven record names its image.
#[tokio::test]
async fn a_damaged_record_lists_every_readable_image_so_a_stray_vm_is_reported() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    begin_and_drive(&harness.env(), &mut launch)
        .await
        .must("drive");
    drop(launch);
    std::fs::write(harness.store.dir().join("damaged.json"), b"{ not json").must("write");
    let stray = harness.world.inject_vm(IMAGE, "stray-nonce");

    let report = reconcile(&harness.env()).await.must("reconcile");
    assert!(
        report
            .actions
            .contains(&ReconciledAction::Unidentified { vm_id: stray }),
        "{report:?}"
    );
}

/// Regression for review 3, finding 1. The wrong VM X never confirms its
/// termination, and the driver dies or stalls before the probe. The hunt must
/// still run on every pass, so our VM Y, which proves our nonce, is terminated
/// even though X is unconfirmed. The old code returned before the hunt.
#[tokio::test]
async fn a_wrong_vm_that_will_not_terminate_does_not_stop_the_hunt_for_ours() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::AcceptWithDecoy]);
    // Every terminate is ignored, so the wrong VM stays unconfirmed.
    harness.world.set_terminate_default(TerminateScript::Ignore);
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    let wrong = launch.ledger().vm_id.clone().must("wrong VM");
    let ours = harness
        .world
        .running_vms(IMAGE)
        .into_iter()
        .find(|id| *id != wrong)
        .must("our VM");

    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert!(
        harness.world.calls().contains(&Call::Terminate {
            vm_id: ours.clone(),
        }),
        "the hunt must try to terminate our VM even though the wrong VM is unconfirmed: {:?}",
        harness.world.calls()
    );
    assert!(harness.world.is_running(&wrong));
    assert!(
        !harness
            .store
            .load(&launch.ledger().launch_id)
            .must("load")
            .vm_terminated
    );
}

/// Regression for review 3, finding 4. A VM that proved our nonce keeps the
/// record open until that VM is confirmed gone, even past the deadline. The old
/// code closed the record flagged as failed while the matched VM still ran.
#[tokio::test]
async fn a_match_that_will_not_terminate_keeps_the_record_open_past_the_deadline() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::AcceptWithDecoy]);
    // The wrong VM terminates, and our VM ignores its terminate.
    harness.world.script_terminate([TerminateScript::Honor]);
    harness.world.set_terminate_default(TerminateScript::Ignore);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    assert_eq!(
        harness.world.running_count(IMAGE),
        1,
        "our VM ignored its terminate"
    );

    harness.clock.advance(LIFETIME + CONFIRM_MARGIN_SECS + 1);
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(
        settled,
        Settled::Waiting(LaunchState::Terminating),
        "a matched VM that is not confirmed gone keeps the record open"
    );
    assert_eq!(harness.world.running_count(IMAGE), 1);
    assert!(harness.store.load(&launch_id).must("load").unconfirmed);

    // The matched VM is terminated on this pass, and the record closes on the next.
    harness.world.set_terminate_default(TerminateScript::Honor);
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Waiting(LaunchState::Terminating));
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Failed));
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

/// Regression for review 3, finding 2. The `executing` commit reaches the disk
/// and then the directory sync fails. Memory says executing, but start never
/// ran, so the driver must interrupt rather than poll the workflow. The old
/// code returned the error, and a retry polled a workflow that never started.
#[tokio::test]
async fn a_failed_executing_commit_interrupts_instead_of_polling_an_unstarted_workflow() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    step(&env, &mut launch).await.must("verify");
    step(&env, &mut launch).await.must("deliver input");
    assert_eq!(launch.ledger().state, LaunchState::InputOk);

    harness.store.fail_next_directory_sync();
    let settled = drive(&env, &mut launch).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Interrupted));
    assert_eq!(hooks(&harness.world, "start"), 0, "start never ran");
    assert_eq!(
        hooks(&harness.world, "poll"),
        0,
        "an unstarted workflow is never polled"
    );
    assert_eq!(harness.world.running_count(IMAGE), 0);
}

#[tokio::test]
async fn an_executing_record_without_a_start_here_is_interrupted_not_polled() {
    let harness = Harness::new();
    let mut launch = harness.intent(SESSION);
    let env = harness.env();
    begin(&env, &mut launch).await.must("begin");
    for stage in ["verify", "deliver input", "start"] {
        step(&env, &mut launch).await.must(stage);
    }
    assert_eq!(launch.ledger().state, LaunchState::Executing);
    let id = launch.ledger().launch_id.clone();
    drop(launch);

    let mut taken_over = harness
        .store
        .claim(&id)
        .must("claim")
        .must("the record is free");
    let polls = hooks(&harness.world, "poll");
    let settled = drive(&env, &mut taken_over).await.must("drive");
    assert_eq!(settled, Settled::Closed(LaunchState::Interrupted));
    assert_eq!(hooks(&harness.world, "poll"), polls);
}

/// A run cancelled as its workflow ends keeps no collected results, and its
/// VM is still terminated.
#[tokio::test(start_paused = true)]
async fn a_cancelled_run_collects_nothing_and_still_terminates_its_vm() {
    let harness = Harness::new();
    let token = cruise::cancellation::CancellationToken::new();
    token.cancel();
    let env = Env {
        store: &harness.store,
        controller: &harness.controller,
        workload: &harness.workload,
        clock: &harness.clock,
        cancel: Some(token),
    };
    let mut launch = harness.intent(SESSION);
    let settled = run_to_close(&env, &mut launch)
        .await
        .must("the cancelled run settles");
    assert_eq!(hooks(&harness.world, "collect"), 0, "no collection ran");
    assert!(terminates(&harness.world) >= 1, "the VM was terminated");
    assert_ne!(settled, Settled::Closed(LaunchState::Terminated));
}

/// A collection is cut off at the fixed limit even when the workload's own
/// budget would allow it to run for an hour.
#[tokio::test(start_paused = true)]
async fn a_collect_is_capped_at_the_fixed_limit_even_when_the_workload_allows_more() {
    let harness = Harness::new();
    harness
        .workload
        .slow_collect(COLLECT_LIMIT * 3, COLLECT_LIMIT * 4);
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    let started = tokio::time::Instant::now();
    run_to_close(&harness.env(), &mut launch)
        .await
        .must("the run still settles");
    assert!(
        started.elapsed() < COLLECT_LIMIT * 2,
        "collection ran {:?}, past the fixed limit",
        started.elapsed()
    );
    assert!(
        matches!(
            harness.store.load(&launch_id).must("load").failure,
            Some(FailureReason::CollectFailed { .. })
        ),
        "the cut-off collection is recorded"
    );
}

/// An accepted VM that never proves its identity is terminated at the proof
/// deadline, rather than billed until its cutoff.
#[tokio::test(start_paused = true)]
async fn an_accepted_vm_that_never_proves_identity_is_terminated_at_the_proof_deadline() {
    let harness = Harness::new();
    harness.world.script_launch([LaunchScript::Accept]);
    harness.world.hang_controller("probe");
    let mut launch = harness.intent(SESSION);
    let launch_id = launch.ledger().launch_id.clone();
    begin(&harness.env(), &mut launch).await.must("begin");
    harness.clock.advance(IDENTITY_PROOF_LIMIT_SECS + 1);
    for _ in 0..10 {
        drive(&harness.env(), &mut launch).await.must("drive");
    }
    assert!(
        harness.store.load(&launch_id).must("load").vm_terminated,
        "the unproven VM was terminated at the deadline"
    );
    assert!(terminates(&harness.world) >= 1);
}
