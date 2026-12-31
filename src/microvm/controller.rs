//! The `MicroVM` controller boundary. Only the scripted in-memory fake exists in
//! this module; the real controller is wired in a later change.
//!
//! Invariant for every caller: after [`LaunchOutcome::Unknown`] the caller
//! must never launch again for the same intent, and SDK-level automatic retries
//! must be disabled. A `get` returning `NotFound` is not evidence of
//! termination, and neither is the response to a `terminate` call; only a
//! `get` returning [`GetOutcome::Terminated`] confirms it.

use futures::future::BoxFuture;
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

pub type VmId = String;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchRequest {
    /// The launch id, sent as the controller's idempotency token.
    pub client_token: String,
    pub image: String,
    /// The hard lifetime limit. The controller must end the VM at this age.
    pub max_lifetime_secs: u64,
    /// The VM must later prove this value through [`Controller::probe_identity`].
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    /// The VM exists and was created for this request.
    Accepted { vm_id: VmId },
    /// A modeled, definite refusal (4xx-equivalent). No VM was created.
    Rejected { reason: String },
    /// Timeout, disconnect, or 5xx-equivalent. The VM may or may not exist.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetOutcome {
    Running,
    Terminated,
    /// Never proof of termination.
    NotFound,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateOutcome {
    /// The response arrived. This is not evidence of termination.
    Accepted,
    /// The response was lost. The termination may or may not have happened.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The VM proved the nonce we sent.
    Match,
    /// The VM answered with a different nonce.
    Mismatch,
    /// The VM did not answer.
    Unreachable,
}

/// The controller could not enumerate VMs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unavailable;

/// The object-safe controller boundary, in the style of `proxy.rs`.
pub trait Controller: Send + Sync {
    fn launch(&self, request: LaunchRequest) -> BoxFuture<'_, LaunchOutcome>;
    fn get<'a>(&'a self, vm_id: &'a str) -> BoxFuture<'a, GetOutcome>;
    fn terminate<'a>(&'a self, vm_id: &'a str) -> BoxFuture<'a, TerminateOutcome>;
    fn list<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<Vec<VmId>, Unavailable>>;
    fn probe_identity<'a>(&'a self, vm_id: &'a str, nonce: &'a str) -> BoxFuture<'a, ProbeOutcome>;
}

/// One recorded call, in the order the code under test made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    Launch {
        token: String,
    },
    Get {
        vm_id: VmId,
    },
    Terminate {
        vm_id: VmId,
    },
    List {
        image: String,
    },
    Probe {
        vm_id: VmId,
    },
    /// A workload hook; the name is the hook's method name.
    Hook {
        name: &'static str,
        launch_id: String,
    },
}

/// Where a simulated host crash interrupts the call with this event index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashPhase {
    /// The crash happens before the call has any effect.
    Before,
    /// The call takes effect, but its response is lost.
    After,
}

/// What the next launch call does. The queue is consumed in order; an empty
/// queue means [`LaunchScript::Accept`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchScript {
    Accept,
    Reject,
    /// The response is lost. The VM exists only when `vm_exists` is set.
    Unknown {
        vm_exists: bool,
    },
    /// Our VM is created, but the response names a different VM that proves
    /// some other nonce. This is the wrong-`vm_id` case.
    AcceptWithDecoy,
}

/// What the next terminate call does. An empty queue means [`TerminateScript::Honor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateScript {
    /// The VM stops and the response is `Accepted`.
    Honor,
    /// The VM stops and the response is lost.
    HonorLostResponse,
    /// The request is dropped and the response is `Accepted`.
    Ignore,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    Running,
    Terminated,
}

#[derive(Debug, Clone)]
struct FakeVm {
    image: String,
    nonce: String,
    max_lifetime_secs: u64,
    run: Run,
    reachable: bool,
}

#[derive(Debug, Default)]
struct Inner {
    vms: BTreeMap<VmId, FakeVm>,
    calls: Vec<Call>,
    crash: Option<(usize, CrashPhase)>,
    launch_script: VecDeque<LaunchScript>,
    terminate_script: VecDeque<TerminateScript>,
    terminate_default: Option<TerminateScript>,
    get_script: VecDeque<GetOutcome>,
    list_unavailable: bool,
    /// Call kinds that take effect and then never answer.
    hung: Vec<&'static str>,
    next_vm: u64,
}

/// Shared state of the fake controller and the fake workload. Several
/// controller or workload handles may share one world, which is how a test
/// models a daemon restart against the same cloud account.
#[derive(Debug, Default)]
pub struct FakeWorld {
    inner: Mutex<Inner>,
    crashed: tokio::sync::Notify,
}

impl FakeWorld {
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Crash at the call with this zero-based event index. Every controller
    /// and workload call counts as one event.
    pub fn crash_at(&self, index: usize, phase: CrashPhase) {
        self.lock().crash = Some((index, phase));
    }

    /// Remove any scheduled crash, as a restarted daemon would have none.
    pub fn clear_crash(&self) {
        self.lock().crash = None;
    }

    /// Wait until a scheduled crash has taken effect.
    pub async fn crashed(&self) {
        self.crashed.notified().await;
    }

    /// Number of events so far, including the ones that crashed.
    #[must_use]
    pub fn event_count(&self) -> usize {
        self.lock().calls.len()
    }

    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    pub fn script_launch(&self, outcomes: impl IntoIterator<Item = LaunchScript>) {
        self.lock().launch_script.extend(outcomes);
    }

    pub fn script_terminate(&self, outcomes: impl IntoIterator<Item = TerminateScript>) {
        self.lock().terminate_script.extend(outcomes);
    }

    /// How terminate behaves once its queue is empty. The default is `Honor`.
    pub fn set_terminate_default(&self, script: TerminateScript) {
        self.lock().terminate_default = Some(script);
    }

    /// Queue overrides for `get`, such as a lagging `NotFound`.
    pub fn script_get(&self, outcomes: impl IntoIterator<Item = GetOutcome>) {
        self.lock().get_script.extend(outcomes);
    }

    /// Make `list` fail until reset.
    pub fn set_list_unavailable(&self, unavailable: bool) {
        self.lock().list_unavailable = unavailable;
    }

    /// VM-side anomaly: a VM we never launched appears in the account.
    pub fn inject_vm(&self, image: &str, nonce: &str) -> VmId {
        let mut inner = self.lock();
        inner.next_vm += 1;
        let vm_id = format!("injected-{}", inner.next_vm);
        inner.vms.insert(
            vm_id.clone(),
            FakeVm {
                image: image.into(),
                nonce: nonce.into(),
                max_lifetime_secs: 0,
                run: Run::Running,
                reachable: true,
            },
        );
        vm_id
    }

    /// VM-side anomaly: the VM answers its identity probe with another nonce.
    pub fn tamper_nonce(&self, vm_id: &str, nonce: &str) {
        if let Some(vm) = self.lock().vms.get_mut(vm_id) {
            vm.nonce = nonce.into();
        }
    }

    pub fn set_reachable(&self, vm_id: &str, reachable: bool) {
        if let Some(vm) = self.lock().vms.get_mut(vm_id) {
            vm.reachable = reachable;
        }
    }

    /// Whether the VM is running in the account, regardless of what any
    /// response claimed.
    #[must_use]
    pub fn is_running(&self, vm_id: &str) -> bool {
        self.lock()
            .vms
            .get(vm_id)
            .is_some_and(|vm| vm.run == Run::Running)
    }

    /// The hard lifetime the controller was asked to enforce for this VM.
    #[must_use]
    pub fn max_lifetime_of(&self, vm_id: &str) -> Option<u64> {
        self.lock().vms.get(vm_id).map(|vm| vm.max_lifetime_secs)
    }

    /// Ids of the running VMs for an image, in creation order.
    #[must_use]
    pub fn running_vms(&self, image: &str) -> Vec<VmId> {
        self.lock()
            .vms
            .iter()
            .filter(|(_, vm)| vm.image == image && vm.run == Run::Running)
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Number of running VMs for an image.
    #[must_use]
    pub fn running_count(&self, image: &str) -> usize {
        self.lock()
            .vms
            .values()
            .filter(|vm| vm.image == image && vm.run == Run::Running)
            .count()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Record one event and report whether a crash is scheduled on it.
    fn begin(&self, call: Call) -> Option<CrashPhase> {
        let mut inner = self.lock();
        let index = inner.calls.len();
        inner.calls.push(call);
        match inner.crash {
            Some((at, phase)) if at == index => Some(phase),
            _ => None,
        }
    }

    /// Make every call of `kind` take effect and then never answer. Kinds are
    /// `launch`, `get`, `terminate`, `list`, `probe`, and `hook`.
    pub fn hang_controller(&self, kind: &'static str) {
        self.lock().hung.push(kind);
    }

    /// The VM is forgotten by the controller, so `get` says `NotFound` for it
    /// from now on, even though it has terminated.
    pub fn forget_vm(&self, vm_id: &str) {
        self.lock().vms.remove(vm_id);
    }

    /// Apply one event. A scheduled crash suspends the caller forever, which
    /// drops the driver future in the test, as a killed process would.
    pub(crate) async fn event<T>(
        &self,
        call: Call,
        effect: impl FnOnce(&mut FakeInner<'_>) -> T,
    ) -> T {
        let kind = call_kind(&call);
        let crash = self.begin(call);
        if crash == Some(CrashPhase::Before) {
            self.hang().await;
        }
        let out = {
            let mut guard = self.lock();
            effect(&mut FakeInner(&mut guard))
        };
        if crash == Some(CrashPhase::After) {
            self.hang().await;
        }
        let hung = self.lock().hung.contains(&kind);
        if hung {
            std::future::pending::<()>().await;
        }
        out
    }

    async fn hang(&self) {
        self.crashed.notify_one();
        std::future::pending::<()>().await;
    }
}

fn call_kind(call: &Call) -> &'static str {
    match call {
        Call::Launch { .. } => "launch",
        Call::Get { .. } => "get",
        Call::Terminate { .. } => "terminate",
        Call::List { .. } => "list",
        Call::Probe { .. } => "probe",
        Call::Hook { .. } => "hook",
    }
}

/// Mutable view of the fake world, given to one event's effect.
pub(crate) struct FakeInner<'a>(&'a mut Inner);

impl FakeInner<'_> {
    fn create_vm(&mut self, image: &str, nonce: &str, max_lifetime_secs: u64) -> VmId {
        self.0.next_vm += 1;
        let vm_id = format!("vm-{}", self.0.next_vm);
        self.0.vms.insert(
            vm_id.clone(),
            FakeVm {
                image: image.into(),
                nonce: nonce.into(),
                max_lifetime_secs,
                run: Run::Running,
                reachable: true,
            },
        );
        vm_id
    }

    fn launch(&mut self, request: &LaunchRequest) -> LaunchOutcome {
        let script = self
            .0
            .launch_script
            .pop_front()
            .unwrap_or(LaunchScript::Accept);
        let lifetime = request.max_lifetime_secs;
        match script {
            LaunchScript::Accept => LaunchOutcome::Accepted {
                vm_id: self.create_vm(&request.image, &request.nonce, lifetime),
            },
            LaunchScript::Reject => LaunchOutcome::Rejected {
                reason: "scripted refusal".into(),
            },
            LaunchScript::Unknown { vm_exists } => {
                if vm_exists {
                    self.create_vm(&request.image, &request.nonce, lifetime);
                }
                LaunchOutcome::Unknown
            }
            LaunchScript::AcceptWithDecoy => {
                self.create_vm(&request.image, &request.nonce, lifetime);
                let decoy = self.create_vm(&request.image, "decoy-nonce", lifetime);
                LaunchOutcome::Accepted { vm_id: decoy }
            }
        }
    }

    fn get(&mut self, vm_id: &str) -> GetOutcome {
        if let Some(outcome) = self.0.get_script.pop_front() {
            return outcome;
        }
        match self.0.vms.get(vm_id).map(|vm| vm.run) {
            Some(Run::Running) => GetOutcome::Running,
            Some(Run::Terminated) => GetOutcome::Terminated,
            None => GetOutcome::NotFound,
        }
    }

    fn terminate(&mut self, vm_id: &str) -> TerminateOutcome {
        let script = self
            .0
            .terminate_script
            .pop_front()
            .or(self.0.terminate_default)
            .unwrap_or(TerminateScript::Honor);
        let honored = script != TerminateScript::Ignore;
        if honored && let Some(vm) = self.0.vms.get_mut(vm_id) {
            vm.run = Run::Terminated;
        }
        match script {
            TerminateScript::HonorLostResponse => TerminateOutcome::Unknown,
            TerminateScript::Honor | TerminateScript::Ignore => TerminateOutcome::Accepted,
        }
    }

    fn list(&self, image: &str) -> Result<Vec<VmId>, Unavailable> {
        if self.0.list_unavailable {
            return Err(Unavailable);
        }
        Ok(self
            .0
            .vms
            .iter()
            .filter(|(_, vm)| vm.image == image && vm.run == Run::Running)
            .map(|(id, _)| id.clone())
            .collect())
    }

    fn probe(&self, vm_id: &str, nonce: &str) -> ProbeOutcome {
        match self.0.vms.get(vm_id) {
            Some(vm) if vm.reachable && vm.run == Run::Running => {
                if vm.nonce == nonce {
                    ProbeOutcome::Match
                } else {
                    ProbeOutcome::Mismatch
                }
            }
            _ => ProbeOutcome::Unreachable,
        }
    }
}

/// A [`Controller`] backed by a [`FakeWorld`].
#[derive(Debug, Clone)]
pub struct FakeController {
    world: Arc<FakeWorld>,
}

impl FakeController {
    #[must_use]
    pub fn new(world: Arc<FakeWorld>) -> Self {
        Self { world }
    }

    #[must_use]
    pub fn world(&self) -> &Arc<FakeWorld> {
        &self.world
    }
}

impl Controller for FakeController {
    fn launch(&self, request: LaunchRequest) -> BoxFuture<'_, LaunchOutcome> {
        let call = Call::Launch {
            token: request.client_token.clone(),
        };
        Box::pin(self.world.event(call, move |inner| inner.launch(&request)))
    }

    fn get<'a>(&'a self, vm_id: &'a str) -> BoxFuture<'a, GetOutcome> {
        let call = Call::Get {
            vm_id: vm_id.into(),
        };
        Box::pin(self.world.event(call, |inner| inner.get(vm_id)))
    }

    fn terminate<'a>(&'a self, vm_id: &'a str) -> BoxFuture<'a, TerminateOutcome> {
        let call = Call::Terminate {
            vm_id: vm_id.into(),
        };
        Box::pin(self.world.event(call, |inner| inner.terminate(vm_id)))
    }

    fn list<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<Vec<VmId>, Unavailable>> {
        let call = Call::List {
            image: image.into(),
        };
        Box::pin(self.world.event(call, |inner| inner.list(image)))
    }

    fn probe_identity<'a>(&'a self, vm_id: &'a str, nonce: &'a str) -> BoxFuture<'a, ProbeOutcome> {
        let call = Call::Probe {
            vm_id: vm_id.into(),
        };
        Box::pin(self.world.event(call, |inner| inner.probe(vm_id, nonce)))
    }
}
