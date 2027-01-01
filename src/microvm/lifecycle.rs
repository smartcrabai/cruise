//! Drives one launch through the ledger states.
//!
//! A [`Launch`] is the driver's exclusive ownership of a record. Each
//! transition is built on a copy and committed before the controller or
//! workload call it authorizes, and the in-memory record changes only after the
//! commit succeeds. A step makes at most one persisted transition and one
//! controller or workload call, so a crash between two effects leaves a record
//! that [`recover`] resolves from disk alone. A killed driver is never resumed
//! in memory: dropping the `Launch` releases the lock, and reconcile claims it.
//!
//! Identity is the rule that decides what may be touched. A VM is ours only
//! once it has answered our nonce, and that proof is persisted. Until then the
//! workload hooks never run against it, and the record keeps searching by nonce
//! until its deadline.

use super::controller::{
    Call, Controller, FakeWorld, GetOutcome, LaunchOutcome, LaunchRequest, ProbeOutcome,
    TerminateOutcome, Unavailable, VmId,
};
use super::ledger::{FailureReason, Launch, LaunchState, Ledger, LedgerError, LedgerStore};
use futures::future::BoxFuture;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Longest any single workload hook may run before the driver gives up on it.
/// A hung guest must never keep the VM from being terminated.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest any single controller call may run before the driver treats it as
/// unanswered. A launch that times out is `unknown`, a probe is `unreachable`,
/// a get or terminate is `unknown`, and a list is unavailable.
pub const CONTROLLER_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest an interrupted launch collects partial results before it is
/// terminated regardless.
pub const INTERRUPT_COLLECT_LIMIT: Duration = Duration::from_secs(90);
/// The longest any collection runs, whatever the workload's own budget says.
/// It stays below the settle limit a run waits for, so a collection that
/// stalls can never hold the process past its wind-down.
pub const COLLECT_LIMIT: Duration = Duration::from_secs(300);
/// Seconds after launch within which an accepted VM must prove its identity.
/// Past it the VM is unproven and is terminated instead of billed to cutoff.
pub const IDENTITY_PROOF_LIMIT_SECS: u64 = 300;

/// Everything a launch needs from its environment.
pub struct Env<'a> {
    pub store: &'a LedgerStore,
    pub controller: &'a dyn Controller,
    pub workload: &'a dyn Workload,
    pub clock: &'a dyn Clock,
    /// Fired when the run is cancelled or the daemon shuts down. A cancelled
    /// run keeps no results and terminates its VM.
    pub cancel: Option<crate::cancellation::CancellationToken>,
}

impl Env<'_> {
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(crate::cancellation::CancellationToken::is_cancelled)
    }
}

/// Unix seconds. Tests inject [`ManualClock`]; production uses [`SystemClock`].
pub trait Clock: Send + Sync {
    fn now(&self) -> u64;
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs())
    }
}

/// A clock that only moves when told to.
#[derive(Debug)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    #[must_use]
    pub fn new(start: u64) -> Self {
        Self(AtomicU64::new(start))
    }

    pub fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookError(pub String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkloadPoll {
    Running,
    Done,
    Failed(String),
}

/// Host-side hooks around the VM's workload. The transport and tunnel
/// implementations come in a later change. Every hook must be idempotent,
/// because a restarted driver may call it again, and the driver may abandon a
/// hook that exceeds [`HOOK_TIMEOUT`].
pub trait Workload: Send + Sync {
    /// Send the task input to the VM and check the guest accepted it.
    fn deliver_input<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    /// Start the workflow on the VM. Called only after `executing` is persisted.
    fn start<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    /// Ask the guest whether its workflow has finished.
    fn poll<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<WorkloadPoll, HookError>>;
    /// Stop the VM's processes. Used on interruption only.
    fn stop<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    /// Collect partial or complete results. An error means they are lost.
    fn collect<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    /// Longest `collect` may run before the driver gives up on it. A chunked
    /// transfer sizes this from its largest possible export, so a large
    /// workspace is not cut off by [`HOOK_TIMEOUT`] alone.
    fn collect_budget(&self) -> Duration {
        HOOK_TIMEOUT
    }
    fn close_tunnel<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    fn wait_for_agent<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    fn reap_transport<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
    fn delete_home<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>>;
}

/// What the workload fake does. Counters are consumed as the workload is polled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkloadEnd {
    Done,
    Failed,
}

#[derive(Debug, Clone, Default)]
struct WorkloadScript {
    running_polls: usize,
    end: Option<WorkloadEnd>,
    /// How long `collect` takes, and the budget it is given.
    slow_collect: Option<(Duration, Duration)>,
    /// Hooks that return an error.
    failing: Vec<&'static str>,
    /// Hooks that record their call and then never return.
    hung: Vec<&'static str>,
}

/// A scripted [`Workload`] that records its hook calls in the shared [`FakeWorld`] trace.
#[derive(Debug)]
pub struct FakeWorkload {
    world: Arc<FakeWorld>,
    script: Mutex<WorkloadScript>,
}

impl FakeWorkload {
    #[must_use]
    pub fn new(world: Arc<FakeWorld>) -> Self {
        Self {
            world,
            script: Mutex::new(WorkloadScript::default()),
        }
    }

    /// The number of `Running` polls before the workload ends.
    pub fn running_polls(&self, polls: usize) {
        self.lock().running_polls = polls;
    }

    /// How the workload ends once its running polls are used up. The default is `Done`.
    pub fn end_with(&self, end: WorkloadEnd) {
        self.lock().end = Some(end);
    }

    pub fn fail_start(&self) {
        self.fail("start");
    }

    pub fn fail_collect(&self) {
        self.fail("collect");
    }

    /// Clear every scripted failure, as if the fault had been repaired.
    pub fn clear_failures(&self) {
        self.lock().failing.clear();
    }

    /// Make the named hook return an error.
    pub fn fail(&self, hook: &'static str) {
        self.lock().failing.push(hook);
    }

    /// Make the named hook record its call and then never return.
    pub fn hang(&self, hook: &'static str) {
        self.lock().hung.push(hook);
    }

    /// Make `collect` take `took`, and give it `budget` as its time limit.
    pub fn slow_collect(&self, took: Duration, budget: Duration) {
        self.lock().slow_collect = Some((took, budget));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WorkloadScript> {
        self.script
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn hook<T>(
        &self,
        name: &'static str,
        launch_id: &str,
        effect: impl FnOnce(&mut WorkloadScript) -> T,
    ) -> T {
        let call = Call::Hook {
            name,
            launch_id: launch_id.into(),
        };
        let (out, hung) = self
            .world
            .event(call, |_| {
                let mut script = self.lock();
                let out = effect(&mut script);
                (out, script.hung.contains(&name))
            })
            .await;
        if hung {
            std::future::pending::<()>().await;
        }
        out
    }
}

/// The scripted outcome of one plain hook: an error if the test asked for one.
fn scripted(script: &WorkloadScript, name: &'static str) -> Result<(), HookError> {
    if script.failing.contains(&name) {
        Err(HookError(format!("scripted {name} failure")))
    } else {
        Ok(())
    }
}

impl Workload for FakeWorkload {
    fn deliver_input<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("deliver_input", launch_id, |script| {
            scripted(script, "deliver_input")
        }))
    }

    fn start<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("start", launch_id, |script| scripted(script, "start")))
    }

    fn poll<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<WorkloadPoll, HookError>> {
        Box::pin(self.hook("poll", launch_id, |script| {
            Ok(if script.running_polls > 0 {
                script.running_polls -= 1;
                WorkloadPoll::Running
            } else {
                match script.end.unwrap_or(WorkloadEnd::Done) {
                    WorkloadEnd::Done => WorkloadPoll::Done,
                    WorkloadEnd::Failed => WorkloadPoll::Failed("scripted failure".into()),
                }
            })
        }))
    }

    fn stop<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("stop", launch_id, |script| scripted(script, "stop")))
    }

    fn collect<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(async move {
            let took = self.lock().slow_collect.map(|(took, _)| took);
            let out = self
                .hook("collect", launch_id, |script| scripted(script, "collect"))
                .await;
            if let Some(took) = took {
                tokio::time::sleep(took).await;
            }
            out
        })
    }

    fn collect_budget(&self) -> Duration {
        self.lock()
            .slow_collect
            .map_or(HOOK_TIMEOUT, |(_, budget)| budget)
    }

    fn close_tunnel<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("close_tunnel", launch_id, |script| {
            scripted(script, "close_tunnel")
        }))
    }

    fn wait_for_agent<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("wait_for_agent", launch_id, |script| {
            scripted(script, "wait_for_agent")
        }))
    }

    fn reap_transport<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("reap_transport", launch_id, |script| {
            scripted(script, "reap_transport")
        }))
    }

    fn delete_home<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("delete_home", launch_id, |script| {
            scripted(script, "delete_home")
        }))
    }
}

/// Whether a step changed the record or had to wait for the environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Moved,
    Waiting,
}

/// Where [`drive`] stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settled {
    /// The record is closed. `Terminated` is the only success.
    Closed(LaunchState),
    /// The record is open and needs another pass later.
    Waiting(LaunchState),
}

/// Build the next record from the current one, commit it, and only then let
/// the in-memory record change. A failed commit leaves the record at the last
/// persisted state.
fn advance(
    env: &Env<'_>,
    launch: &mut Launch,
    change: impl FnOnce(&mut Ledger),
) -> Result<(), LedgerError> {
    let mut next = launch.ledger().clone();
    change(&mut next);
    next.updated_at = env.clock.now();
    launch.commit(next)
}

fn vm_of(ledger: &Ledger) -> Result<VmId, LedgerError> {
    ledger
        .vm_id
        .clone()
        .ok_or_else(|| LedgerError::MissingVm(ledger.launch_id.clone()))
}

/// Run one hook under [`HOOK_TIMEOUT`]. A timeout is an error like any other.
async fn bounded<T>(work: impl Future<Output = Result<T, HookError>>) -> Result<T, HookError> {
    bounded_for(HOOK_TIMEOUT, work).await
}

/// Run one hook under its own `budget`. A timeout is an error like any other.
async fn bounded_for<T>(
    budget: Duration,
    work: impl Future<Output = Result<T, HookError>>,
) -> Result<T, HookError> {
    match tokio::time::timeout(budget, work).await {
        Ok(result) => result,
        Err(_) => Err(HookError(format!("hook timed out after {budget:?}"))),
    }
}

async fn within<T>(work: impl Future<Output = T>, unanswered: T) -> T {
    tokio::time::timeout(CONTROLLER_TIMEOUT, work)
        .await
        .unwrap_or(unanswered)
}

/// Controller calls, each bounded. A call that does not answer in time is the
/// same as an answer the driver cannot trust, so it never blocks the driver.
pub(crate) async fn launch_vm(
    controller: &dyn Controller,
    request: LaunchRequest,
) -> LaunchOutcome {
    within(controller.launch(request), LaunchOutcome::Unknown).await
}

pub(crate) async fn get_vm(controller: &dyn Controller, vm_id: &str) -> GetOutcome {
    within(controller.get(vm_id), GetOutcome::Unknown).await
}

pub(crate) async fn terminate_vm(controller: &dyn Controller, vm_id: &str) -> TerminateOutcome {
    within(controller.terminate(vm_id), TerminateOutcome::Unknown).await
}

pub(crate) async fn list_vms(
    controller: &dyn Controller,
    image: &str,
) -> Result<Vec<VmId>, Unavailable> {
    within(controller.list(image), Err(Unavailable)).await
}

pub(crate) async fn probe_vm(
    controller: &dyn Controller,
    vm_id: &str,
    nonce: &str,
) -> ProbeOutcome {
    within(
        controller.probe_identity(vm_id, nonce),
        ProbeOutcome::Unreachable,
    )
    .await
}

/// Start a fresh intent: persist `launching`, call the controller once, and
/// persist its answer. Only the caller that just created the intent may use
/// this. Any other record goes through [`recover`] or [`drive`].
///
/// # Errors
///
/// Returns an error if the record is not in `intent` or a write fails.
pub async fn begin(env: &Env<'_>, launch: &mut Launch) -> Result<(), LedgerError> {
    let ledger = launch.ledger();
    if ledger.state != LaunchState::Intent {
        return Err(LedgerError::UnexpectedState {
            launch_id: ledger.launch_id.clone(),
            expected: LaunchState::Intent,
            found: ledger.state,
        });
    }
    let request = LaunchRequest {
        client_token: ledger.idempotency_token.clone(),
        image: ledger.image.clone(),
        max_lifetime_secs: ledger.max_lifetime_secs,
        nonce: ledger.nonce.clone(),
    };
    let now = env.clock.now();
    advance(env, launch, |next| {
        next.launch_started_at = Some(now);
        next.state = LaunchState::Launching;
    })?;
    match launch_vm(env.controller, request).await {
        LaunchOutcome::Accepted { vm_id } => {
            let id = vm_id.clone();
            let committed = advance(env, launch, move |next| {
                next.vm_id = Some(vm_id);
                next.state = LaunchState::Accepted;
            });
            // An id that cannot be recorded is lost with this process.
            if committed.is_err() {
                let _ = terminate_vm(env.controller, &id).await;
            }
            committed
        }
        LaunchOutcome::Rejected { reason } => advance(env, launch, move |next| {
            next.failure = Some(FailureReason::Rejected { detail: reason });
            next.state = LaunchState::Rejected;
        }),
        // Never retried: recovery resolves it through the nonce.
        LaunchOutcome::Unknown => advance(env, launch, |next| {
            next.state = LaunchState::Unknown;
        }),
    }
}

/// Run a fresh intent until it settles.
///
/// # Errors
///
/// Returns an error if a write fails. The record then stays at its last
/// persisted state.
pub async fn begin_and_drive(env: &Env<'_>, launch: &mut Launch) -> Result<Settled, LedgerError> {
    begin(env, launch).await?;
    drive(env, launch).await
}

/// Advance an open record until it closes or has to wait, in the process that
/// holds its lock. A running workload is polled, not resumed from scratch.
///
/// # Errors
///
/// Returns an error if a write fails.
pub async fn drive(env: &Env<'_>, launch: &mut Launch) -> Result<Settled, LedgerError> {
    loop {
        let state = launch.ledger().state;
        if !state.is_open() {
            return Ok(Settled::Closed(state));
        }
        match step(env, launch).await? {
            Step::Moved => {}
            Step::Waiting => return Ok(Settled::Waiting(state)),
        }
    }
}

/// Resume an open record found on disk, after its previous driver died. A
/// launch whose workflow has not finished is never resumed: it is wound down
/// as interrupted. From `workflow_done` on, the launch runs to completion.
/// `intent` and `launching` become `unknown` on the first step, since a send
/// may have happened.
///
/// # Errors
///
/// Returns an error if a write fails.
pub async fn recover(env: &Env<'_>, launch: &mut Launch) -> Result<Settled, LedgerError> {
    if abandons_workflow(launch.ledger().state) {
        interrupt(
            env,
            launch,
            "the workflow was abandoned before it finished".into(),
        )
        .await?;
    }
    drive(env, launch).await
}

fn abandons_workflow(state: LaunchState) -> bool {
    matches!(
        state,
        LaunchState::Accepted
            | LaunchState::Verified
            | LaunchState::InputOk
            | LaunchState::Executing
    )
}

/// Whether an abandoned launch has done everything a host can do before it may
/// be left open: its bound VM is confirmed gone. A launch with no bound VM is
/// not done; its nonce hunt continues until a VM is found and terminated, or
/// its deadline passes. A launch whose identity was never proven stays open
/// and flagged until that deadline, by design.
#[must_use]
pub fn wound_down(ledger: &Ledger) -> bool {
    ledger.state == LaunchState::Terminating && !ledger.identity_proven && ledger.vm_terminated
}

/// Make one persisted transition, or report that the environment must settle first.
///
/// # Errors
///
/// Returns an error if a write fails.
pub async fn step(env: &Env<'_>, launch: &mut Launch) -> Result<Step, LedgerError> {
    let now = env.clock.now();
    let (state, launch_id, cutoff) = {
        let ledger = launch.ledger();
        (ledger.state, ledger.launch_id.clone(), ledger.cutoff())
    };
    if abandons_workflow(state) && cutoff.is_some_and(|cutoff| now >= cutoff) {
        return interrupt(
            env,
            launch,
            "the workflow did not finish before the driver cutoff".into(),
        )
        .await;
    }
    match state {
        LaunchState::Intent | LaunchState::Launching => {
            advance(env, launch, |next| {
                if next.launch_started_at.is_none() {
                    next.launch_started_at = Some(now);
                }
                next.state = LaunchState::Unknown;
            })?;
            Ok(Step::Moved)
        }
        LaunchState::Unknown => unknown_step(env, launch, now).await,
        LaunchState::Accepted => {
            let (vm_id, nonce) = {
                let ledger = launch.ledger();
                (vm_of(ledger)?, ledger.nonce.clone())
            };
            match probe_vm(env.controller, &vm_id, &nonce).await {
                ProbeOutcome::Match => {
                    advance(env, launch, |next| {
                        next.identity_proven = true;
                        next.state = LaunchState::Verified;
                    })?;
                    Ok(Step::Moved)
                }
                ProbeOutcome::Mismatch => {
                    advance(env, launch, |next| {
                        next.failure = Some(FailureReason::IdentityMismatch);
                        next.state = LaunchState::Terminating;
                    })?;
                    Ok(Step::Moved)
                }
                ProbeOutcome::Unreachable => {
                    let proof_due = launch
                        .ledger()
                        .launch_started_at
                        .is_some_and(|start| now >= start + IDENTITY_PROOF_LIMIT_SECS);
                    if proof_due {
                        // An accepted VM that never proves its identity is not
                        // ours to keep running until its cutoff.
                        interrupt(
                            env,
                            launch,
                            "the VM did not prove its identity in time".into(),
                        )
                        .await
                    } else {
                        Ok(Step::Waiting)
                    }
                }
            }
        }
        LaunchState::Verified => deliver_input_step(env, launch, &launch_id).await,
        LaunchState::InputOk => start_workload(env, launch).await,
        // A retry after a failed commit can find this without a start.
        LaunchState::Executing if !launch.started => {
            interrupt(env, launch, "the workflow was never started".into()).await
        }
        LaunchState::Executing => poll_step(env, launch, &launch_id).await,
        LaunchState::WorkflowDone => workflow_done_step(env, launch).await,
        LaunchState::Collected => {
            advance(env, launch, |next| next.state = LaunchState::Terminating)?;
            Ok(Step::Moved)
        }
        LaunchState::Terminating => terminating_step(env, launch, now).await,
        LaunchState::Rejected
        | LaunchState::Terminated
        | LaunchState::Failed
        | LaunchState::Interrupted
        | LaunchState::ClosedUnconfirmed
        | LaunchState::OperatorClosed => Ok(Step::Waiting),
    }
}

/// The workflow is over: collect its results, unless the run was cancelled
/// first, and record a failed collection without stopping the wind-down.
async fn deliver_input_step(
    env: &Env<'_>,
    launch: &mut Launch,
    launch_id: &str,
) -> Result<Step, LedgerError> {
    match bounded(env.workload.deliver_input(launch_id)).await {
        Ok(()) => {
            advance(env, launch, |next| next.state = LaunchState::InputOk)?;
            Ok(Step::Moved)
        }
        Err(error) => {
            interrupt(
                env,
                launch,
                format!("the workflow input could not be delivered: {}", error.0),
            )
            .await
        }
    }
}

async fn poll_step(
    env: &Env<'_>,
    launch: &mut Launch,
    launch_id: &str,
) -> Result<Step, LedgerError> {
    match bounded(env.workload.poll(launch_id)).await {
        Ok(WorkloadPoll::Running) => Ok(Step::Waiting),
        Ok(WorkloadPoll::Done) => {
            advance(env, launch, |next| next.state = LaunchState::WorkflowDone)?;
            Ok(Step::Moved)
        }
        Ok(WorkloadPoll::Failed(reason)) => {
            interrupt(env, launch, format!("the workflow failed: {reason}")).await
        }
        Err(error) => {
            interrupt(
                env,
                launch,
                format!("the workflow could not be polled: {}", error.0),
            )
            .await
        }
    }
}

async fn workflow_done_step(env: &Env<'_>, launch: &mut Launch) -> Result<Step, LedgerError> {
    let launch_id = launch.ledger().launch_id.clone();
    // A run cancelled after its workflow ended keeps no results.
    let collected = if env.cancelled() {
        Err(HookError("collection was cancelled".into()))
    } else {
        collect(env, &launch_id, launch.ledger().max_lifetime_secs).await
    };
    match collected {
        Ok(()) => {
            advance(env, launch, |next| next.state = LaunchState::Collected)?;
            Ok(Step::Moved)
        }
        // The failure is recorded in the same commit that moves the record
        // on toward termination, so it cannot be lost.
        Err(HookError(detail)) => {
            advance(env, launch, move |next| {
                // The text may carry guest output; the record stays small.
                next.failure = Some(FailureReason::CollectFailed {
                    detail: detail.chars().take(500).collect(),
                });
                next.state = LaunchState::Collected;
            })?;
            Ok(Step::Moved)
        }
    }
}

async fn collect(env: &Env<'_>, launch_id: &str, max_lifetime_secs: u64) -> Result<(), HookError> {
    // The VM is gone after its lifetime, so no collect can usefully run longer.
    let budget = env
        .workload
        .collect_budget()
        .min(Duration::from_secs(max_lifetime_secs))
        .min(COLLECT_LIMIT);
    let collecting = bounded_for(budget, env.workload.collect(launch_id));
    match &env.cancel {
        // Cancellation abandons the results; the VM is still terminated.
        Some(token) => tokio::select! {
            result = collecting => result,
            () = token.cancelled() => Err(HookError("collection was cancelled".into())),
        },
        None => collecting.await,
    }
}

async fn start_workload(env: &Env<'_>, launch: &mut Launch) -> Result<Step, LedgerError> {
    let launch_id = launch.ledger().launch_id.clone();
    // Persisted before the start hook, so a crash here never restarts the workflow.
    match advance(env, launch, |next| next.state = LaunchState::Executing) {
        Ok(()) => match bounded(env.workload.start(&launch_id)).await {
            Ok(()) => {
                launch.started = true;
                Ok(Step::Moved)
            }
            Err(error) => {
                interrupt(
                    env,
                    launch,
                    format!("the workflow could not start: {}", error.0),
                )
                .await
            }
        },
        // The Executing record may have reached the disk before the sync
        // failed. Memory then says executing, but start never ran here, so
        // the workflow must not be polled. Wind it down instead.
        Err(error) => {
            if launch.ledger().state == LaunchState::Executing {
                interrupt(
                    env,
                    launch,
                    "the workflow start could not be recorded".into(),
                )
                .await
            } else {
                Err(error)
            }
        }
    }
}

/// Abandon the workflow of a launch whose workflow has not finished, for a
/// cancellation the host learned outside the workload. Does nothing once the
/// workflow is over: collection then runs to completion either way.
///
/// # Errors
///
/// Returns an error if a write fails.
pub async fn abandon(env: &Env<'_>, launch: &mut Launch) -> Result<(), LedgerError> {
    if abandons_workflow(launch.ledger().state) {
        interrupt(
            env,
            launch,
            "the workflow was abandoned before it finished".into(),
        )
        .await?;
    }
    Ok(())
}

/// Stop the workload and keep its partial results, then move to teardown with
/// an interruption failure. A VM whose identity was never proven gets no
/// workload hooks at all: it is not known to be ours.
async fn interrupt(
    env: &Env<'_>,
    launch: &mut Launch,
    detail: String,
) -> Result<Step, LedgerError> {
    let (launch_id, proven) = {
        let ledger = launch.ledger();
        (ledger.launch_id.clone(), ledger.identity_proven)
    };
    if proven {
        // Results are best effort, and a guest may stall any of them. The
        // collect is capped well below the lifetime, so the VM is terminated
        // next either way.
        let _ = bounded(env.workload.stop(&launch_id)).await;
        // A cancelled run keeps no partial results: its VM is terminated at once.
        if !env.cancelled() {
            let _ = bounded_for(INTERRUPT_COLLECT_LIMIT, env.workload.collect(&launch_id)).await;
        }
    }
    advance(env, launch, |next| {
        next.failure = Some(FailureReason::Interrupted {
            detail: detail.chars().take(500).collect(),
        });
        next.state = LaunchState::Terminating;
    })?;
    Ok(Step::Moved)
}

/// Resolve an unanswered launch. A VM whose identity probe matches this
/// launch's nonce is ours: bind it and terminate it without letting it work.
async fn unknown_step(env: &Env<'_>, launch: &mut Launch, now: u64) -> Result<Step, LedgerError> {
    let (image, nonce, deadline) = {
        let ledger = launch.ledger();
        (
            ledger.image.clone(),
            ledger.nonce.clone(),
            ledger.deadline(),
        )
    };
    let Ok(candidates) = list_vms(env.controller, &image).await else {
        return Ok(Step::Waiting);
    };
    // A VM bound to another record has a different nonce, so this is only a
    // way to skip probes. A damaged record cannot make us bind the wrong VM.
    let claimed: BTreeSet<String> = env
        .store
        .scan()?
        .ledgers
        .into_iter()
        .filter_map(|other| other.vm_id)
        .collect();
    for candidate in candidates {
        if claimed.contains(&candidate) {
            continue;
        }
        if probe_vm(env.controller, &candidate, &nonce).await == ProbeOutcome::Match {
            advance(env, launch, move |next| {
                next.vm_id = Some(candidate);
                next.identity_proven = true;
                next.failure = Some(FailureReason::LaunchUnknownRecovered);
                next.state = LaunchState::Terminating;
            })?;
            return Ok(Step::Moved);
        }
    }
    if deadline.is_some_and(|deadline| now >= deadline) {
        advance(env, launch, |next| {
            next.failure = Some(FailureReason::Unconfirmed);
            next.state = LaunchState::ClosedUnconfirmed;
        })?;
        return Ok(Step::Moved);
    }
    Ok(Step::Waiting)
}

/// Terminate and confirm, then clean up locally, then close.
///
/// The recorded VM's termination is persisted before anything else, so a later
/// pass never depends on the controller still knowing the VM. A VM whose
/// identity was never proven is not closed until the deadline: until then it
/// stays open and flagged, and each pass hunts by nonce. Local cleanup happens
/// only after confirmation. If it fails, the failure is kept for the report
/// and the record stays open.
async fn terminating_step(
    env: &Env<'_>,
    launch: &mut Launch,
    now: u64,
) -> Result<Step, LedgerError> {
    let (launch_id, vm_id, failure, nonce, image, deadline, proven, terminated) = {
        let ledger = launch.ledger();
        (
            ledger.launch_id.clone(),
            vm_of(ledger)?,
            ledger.failure.clone(),
            ledger.nonce.clone(),
            ledger.image.clone(),
            ledger.deadline(),
            ledger.identity_proven,
            ledger.vm_terminated,
        )
    };
    // The tunnel and agent hooks run only for a VM proven to be ours, and only
    // where a workload could have run.
    if proven && !matches!(failure, Some(FailureReason::LaunchUnknownRecovered)) {
        let _ = bounded(env.workload.close_tunnel(&launch_id)).await;
        let _ = bounded(env.workload.wait_for_agent(&launch_id)).await;
    }
    if !terminated && confirm_terminated(env.controller, &vm_id).await {
        advance(env, launch, |next| next.vm_terminated = true)?;
        return Ok(Step::Moved);
    }
    if !terminated && proven {
        return flag_if_overdue(env, launch, now);
    }
    if !proven {
        // The hunt runs on every pass, whether or not the recorded VM is
        // confirmed, so a VM that proved our nonce is never left unhunted.
        let outcome = hunt(env.controller, &nonce, &image).await;
        let overdue = deadline.is_some_and(|deadline| now >= deadline);
        if !overdue {
            // Before the deadline the record stays open and flagged: its identity is unresolved.
            if launch.ledger().unconfirmed {
                return Ok(Step::Waiting);
            }
            advance(env, launch, |next| next.unconfirmed = true)?;
            return Ok(Step::Moved);
        }
        // At the deadline the flag says what is unresolved: a VM that may be ours
        // may still run, or the recorded VM was never confirmed gone.
        let flagged = outcome != HuntOutcome::Clear || !terminated;
        if launch.ledger().unconfirmed != flagged {
            advance(env, launch, move |next| next.unconfirmed = flagged)?;
            return Ok(Step::Moved);
        }
        // A VM that proved our nonce may still run until it is confirmed gone,
        // so the record stays open. The recorded VM must be confirmed too.
        // Only an unreachable VM or a failed listing lets the record close flagged.
        if outcome == HuntOutcome::Matched || !terminated {
            return Ok(Step::Waiting);
        }
    }
    if let Err(detail) = cleanup(env.workload, &launch_id).await {
        launch.set_blocked(Some(detail));
        return Ok(Step::Waiting);
    }
    launch.set_blocked(None);
    let closed = closing_state(launch.ledger());
    advance(env, launch, |next| next.state = closed)?;
    Ok(Step::Moved)
}

/// Reap the transport, then delete the home directory. Both are idempotent.
async fn cleanup(workload: &dyn Workload, launch_id: &str) -> Result<(), String> {
    bounded(workload.reap_transport(launch_id))
        .await
        .map_err(|HookError(detail)| format!("reap_transport: {detail}"))?;
    bounded(workload.delete_home(launch_id))
        .await
        .map_err(|HookError(detail)| format!("delete_home: {detail}"))
}

/// The state a closed record ends in. A record whose identity was never proven
/// never closes as success, and nor does one flagged unconfirmed.
fn closing_state(ledger: &Ledger) -> LaunchState {
    if !ledger.identity_proven || ledger.unconfirmed {
        return LaunchState::Failed;
    }
    match ledger.failure {
        None => LaunchState::Terminated,
        Some(FailureReason::Interrupted { .. }) => LaunchState::Interrupted,
        Some(_) => LaunchState::Failed,
    }
}

/// Past the deadline a confirmed-but-unconfirmable record is flagged once, and
/// then keeps trying.
fn flag_if_overdue(env: &Env<'_>, launch: &mut Launch, now: u64) -> Result<Step, LedgerError> {
    let overdue = launch
        .ledger()
        .deadline()
        .is_some_and(|deadline| now >= deadline);
    if overdue && !launch.ledger().unconfirmed {
        advance(env, launch, |next| next.unconfirmed = true)?;
        return Ok(Step::Moved);
    }
    Ok(Step::Waiting)
}

/// The result of one hunt by nonce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HuntOutcome {
    /// The listing worked, and every listed VM answered with another nonce.
    Clear,
    /// A VM proved our nonce. The hunt tried to terminate it, and this pass
    /// keeps the record open.
    Matched,
    /// A VM did not answer, or the listing failed, so the hunt cannot say what runs.
    Dirty,
}

/// Look for any VM that proves `nonce`, and terminate it. A lagging listing can
/// hide a live VM, so the record never closes clear before its deadline, when
/// the controller's lifetime limit has ended any such VM.
async fn hunt(controller: &dyn Controller, nonce: &str, image: &str) -> HuntOutcome {
    let Ok(candidates) = list_vms(controller, image).await else {
        return HuntOutcome::Dirty;
    };
    let mut outcome = HuntOutcome::Clear;
    for candidate in candidates {
        match probe_vm(controller, &candidate, nonce).await {
            ProbeOutcome::Mismatch => {}
            ProbeOutcome::Unreachable => {
                if outcome == HuntOutcome::Clear {
                    outcome = HuntOutcome::Dirty;
                }
            }
            ProbeOutcome::Match => {
                confirm_terminated(controller, &candidate).await;
                outcome = HuntOutcome::Matched;
            }
        }
    }
    outcome
}

/// Terminate only when a fresh `get` does not already report termination.
/// The terminate response is ignored: it is never evidence, and a lost
/// response is retried by the next pass.
pub async fn confirm_terminated(controller: &dyn Controller, vm_id: &str) -> bool {
    if get_vm(controller, vm_id).await == GetOutcome::Terminated {
        return true;
    }
    let _: TerminateOutcome = terminate_vm(controller, vm_id).await;
    get_vm(controller, vm_id).await == GetOutcome::Terminated
}
