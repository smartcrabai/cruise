//! Drives one launch through the ledger states.
//!
//! A [`Launch`] is the driver's exclusive ownership of a record. Each
//! transition is built on a copy and committed before the controller or
//! workload call it authorizes, and the in-memory record changes only after the
//! commit succeeds. A step makes at most one persisted transition and one
//! controller or workload call, so a crash between two effects leaves a record
//! that [`recover`] resolves from disk alone. A killed driver is never resumed
//! in memory: dropping the `Launch` releases the lock, and reconcile claims it.

use super::controller::{
    Call, Controller, FakeWorld, GetOutcome, LaunchOutcome, LaunchRequest, ProbeOutcome,
    TerminateOutcome, VmId,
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

/// Everything a launch needs from its environment.
pub struct Env<'a> {
    pub store: &'a LedgerStore,
    pub controller: &'a dyn Controller,
    pub workload: &'a dyn Workload,
    pub clock: &'a dyn Clock,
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
    start_fails: bool,
    collect_fails: bool,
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
        self.lock().start_fails = true;
    }

    pub fn fail_collect(&self) {
        self.lock().collect_fails = true;
    }

    /// Make the named hook record its call and then never return.
    pub fn hang(&self, hook: &'static str) {
        self.lock().hung.push(hook);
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

impl Workload for FakeWorkload {
    fn deliver_input<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("deliver_input", launch_id, |_| Ok(())))
    }

    fn start<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("start", launch_id, |script| {
            if script.start_fails {
                Err(HookError("scripted start failure".into()))
            } else {
                Ok(())
            }
        }))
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
        Box::pin(self.hook("stop", launch_id, |_| Ok(())))
    }

    fn collect<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("collect", launch_id, |script| {
            if script.collect_fails {
                Err(HookError("scripted collect failure".into()))
            } else {
                Ok(())
            }
        }))
    }

    fn close_tunnel<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("close_tunnel", launch_id, |_| Ok(())))
    }

    fn wait_for_agent<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("wait_for_agent", launch_id, |_| Ok(())))
    }

    fn reap_transport<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("reap_transport", launch_id, |_| Ok(())))
    }

    fn delete_home<'a>(&'a self, launch_id: &'a str) -> BoxFuture<'a, Result<(), HookError>> {
        Box::pin(self.hook("delete_home", launch_id, |_| Ok(())))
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
/// the in-memory record change. A failed commit leaves both at the last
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
    match tokio::time::timeout(HOOK_TIMEOUT, work).await {
        Ok(result) => result,
        Err(_) => Err(HookError(format!("hook timed out after {HOOK_TIMEOUT:?}"))),
    }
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
    match env.controller.launch(request).await {
        LaunchOutcome::Accepted { vm_id } => advance(env, launch, move |next| {
            next.vm_id = Some(vm_id);
            next.state = LaunchState::Accepted;
        }),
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
        interrupt(env, launch).await?;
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
        return interrupt(env, launch).await;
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
            match env.controller.probe_identity(&vm_id, &nonce).await {
                ProbeOutcome::Match => {
                    advance(env, launch, |next| next.state = LaunchState::Verified)?;
                    Ok(Step::Moved)
                }
                ProbeOutcome::Mismatch => {
                    advance(env, launch, |next| {
                        next.failure = Some(FailureReason::IdentityMismatch);
                        next.state = LaunchState::Terminating;
                    })?;
                    Ok(Step::Moved)
                }
                ProbeOutcome::Unreachable => Ok(Step::Waiting),
            }
        }
        LaunchState::Verified => match bounded(env.workload.deliver_input(&launch_id)).await {
            Ok(()) => {
                advance(env, launch, |next| next.state = LaunchState::InputOk)?;
                Ok(Step::Moved)
            }
            Err(_) => interrupt(env, launch).await,
        },
        LaunchState::InputOk => {
            // Persisted before the start hook, so a crash here never restarts the workflow.
            advance(env, launch, |next| next.state = LaunchState::Executing)?;
            match bounded(env.workload.start(&launch_id)).await {
                Ok(()) => Ok(Step::Moved),
                Err(_) => interrupt(env, launch).await,
            }
        }
        LaunchState::Executing => match bounded(env.workload.poll(&launch_id)).await {
            Ok(WorkloadPoll::Running) => Ok(Step::Waiting),
            Ok(WorkloadPoll::Done) => {
                advance(env, launch, |next| next.state = LaunchState::WorkflowDone)?;
                Ok(Step::Moved)
            }
            Ok(WorkloadPoll::Failed(_)) | Err(_) => interrupt(env, launch).await,
        },
        LaunchState::WorkflowDone => match bounded(env.workload.collect(&launch_id)).await {
            Ok(()) => {
                advance(env, launch, |next| next.state = LaunchState::Collected)?;
                Ok(Step::Moved)
            }
            // The failure is recorded in the same commit that moves the record
            // on toward termination, so it cannot be lost.
            Err(HookError(detail)) => {
                advance(env, launch, move |next| {
                    next.failure = Some(FailureReason::CollectFailed { detail });
                    next.state = LaunchState::Collected;
                })?;
                Ok(Step::Moved)
            }
        },
        LaunchState::Collected => {
            advance(env, launch, |next| next.state = LaunchState::Terminating)?;
            Ok(Step::Moved)
        }
        LaunchState::Terminating => terminating_step(env, launch, now).await,
        LaunchState::Rejected
        | LaunchState::Terminated
        | LaunchState::Failed
        | LaunchState::Interrupted
        | LaunchState::ClosedUnconfirmed => Ok(Step::Waiting),
    }
}

/// Stop the workload, keep its partial results, and move to teardown with an
/// interruption failure. Stop and collect are best effort: a hung guest does
/// not delay termination.
async fn interrupt(env: &Env<'_>, launch: &mut Launch) -> Result<Step, LedgerError> {
    let launch_id = launch.ledger().launch_id.clone();
    // Results are best effort. The VM is terminated next either way.
    let _ = bounded(env.workload.stop(&launch_id)).await;
    let _ = bounded(env.workload.collect(&launch_id)).await;
    advance(env, launch, |next| {
        next.failure = Some(FailureReason::Interrupted);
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
    let Ok(candidates) = env.controller.list(&image).await else {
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
        if env.controller.probe_identity(&candidate, &nonce).await == ProbeOutcome::Match {
            advance(env, launch, move |next| {
                next.vm_id = Some(candidate);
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

/// Close the tunnel and let the agent wind down, then terminate and confirm
/// the VM, then reap the transport and delete the home directory. The record
/// closes only after all of that. If the VM is still not confirmed at the
/// deadline, the record is flagged and stays open, holding its slot.
async fn terminating_step(
    env: &Env<'_>,
    launch: &mut Launch,
    now: u64,
) -> Result<Step, LedgerError> {
    let (launch_id, vm_id, failure, nonce, image) = {
        let ledger = launch.ledger();
        (
            ledger.launch_id.clone(),
            vm_of(ledger)?,
            ledger.failure.clone(),
            ledger.nonce.clone(),
            ledger.image.clone(),
        )
    };
    // No tunnel or agent exists for a VM we never reached, so there is nothing
    // to wait for and a hung hook must not hold up its termination.
    let reached_agent = !matches!(
        failure,
        Some(FailureReason::LaunchUnknownRecovered | FailureReason::IdentityMismatch)
    );
    if reached_agent {
        let _ = bounded(env.workload.close_tunnel(&launch_id)).await;
        let _ = bounded(env.workload.wait_for_agent(&launch_id)).await;
    }
    if !confirm_terminated(env.controller, &vm_id).await {
        return flag_if_overdue(env, launch, now);
    }
    if matches!(failure, Some(FailureReason::IdentityMismatch))
        && !hunt_clear(env.controller, &vm_id, &nonce, &image).await
    {
        return flag_if_overdue(env, launch, now);
    }
    // Local cleanup runs only after termination is confirmed. If it fails,
    // the record stays open, and the next pass retries it.
    if bounded(env.workload.reap_transport(&launch_id))
        .await
        .is_err()
    {
        return Ok(Step::Waiting);
    }
    if bounded(env.workload.delete_home(&launch_id)).await.is_err() {
        return Ok(Step::Waiting);
    }
    let closed = closing_state(launch.ledger());
    advance(env, launch, |next| next.state = closed)?;
    Ok(Step::Moved)
}

/// The state a confirmed termination closes with.
fn closing_state(ledger: &Ledger) -> LaunchState {
    match (&ledger.failure, ledger.unconfirmed) {
        (None, false) => LaunchState::Terminated,
        (Some(FailureReason::Interrupted), false) => LaunchState::Interrupted,
        _ => LaunchState::Failed,
    }
}

/// Past the deadline the record is flagged once, and then keeps trying.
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

/// Before closing an identity mismatch, find any other VM that proves our
/// nonce and terminate it too. Returns `true` only once no such VM is left
/// running. A list failure or an unconfirmed termination returns `false`.
async fn hunt_clear(
    controller: &dyn Controller,
    returned_vm: &str,
    nonce: &str,
    image: &str,
) -> bool {
    let Ok(candidates) = controller.list(image).await else {
        return false;
    };
    for candidate in candidates {
        if candidate == returned_vm {
            continue;
        }
        if controller.probe_identity(&candidate, nonce).await == ProbeOutcome::Match
            && !confirm_terminated(controller, &candidate).await
        {
            return false;
        }
    }
    true
}

/// Terminate only when a fresh `get` does not already report termination.
/// The terminate response is ignored: it is never evidence, and a lost
/// response is retried by the next pass.
pub async fn confirm_terminated(controller: &dyn Controller, vm_id: &str) -> bool {
    if controller.get(vm_id).await == GetOutcome::Terminated {
        return true;
    }
    let _: TerminateOutcome = controller.terminate(vm_id).await;
    controller.get(vm_id).await == GetOutcome::Terminated
}
