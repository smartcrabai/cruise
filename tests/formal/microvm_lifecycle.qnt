// Symbolic model of the launch ledger for one session intent, mirroring
// src/microvm/{ledger,lifecycle,reconcile}.rs.
//
// Two processes can drive the record: the creator that began the launch, and a
// reconciler that starts later. Only the holder of the per-launch lock may act,
// and a crash releases the lock. The record is persisted as a whole, so a
// reconciler that acquires the lock always sees the last committed state. The
// reconciler maps the record once (recoverMap) before it acts. Controller
// answers are nondeterministic within what the real controller can say. An
// unknown launch response may or may not have created a VM, and a VM may appear
// late. Termination is reported only for a VM that really terminated.
//
// Abstractions. Hooks run in zero time and never hang, so timeouts are not
// modeled. Revisions are not modeled, because the CAS is tested in Rust. Every
// VM here belongs to this launch, so a foreign VM and a probe timeout are not
// modeled. Identity mismatch is a Mismatch reason on this launch's own VM.
// Overdue flagging is an action gated by the clock. Liveness is not checked by
// bounded model checking, so it is covered by the run scenarios and Rust tests.
module microvm_lifecycle {
  type Fault = Good | RetryLaunch | TrustTerminate | CallFirst | ResumeWorkload
    | NoLock | CloseWithVm

  type LState = Intent | Launching | Accepted | Rejected | Unknown | Verified
    | InputOk | Executing | WorkflowDone | Collected | Terminating | Terminated
    | Failed | Interrupted | ClosedUnconfirmed

  type Reason = NoFailure | Abandoned | Recovered | Mismatch
  type Reply = NoReply | LaunchOk | LaunchNo | LaunchUnsure

  type State = { fault: Fault, ledger: LState, reason: Reason, bound: bool,
    unconfirmed: bool, holder: int, creatorUp: bool, reconcilerUp: bool,
    reconciled: bool, inflight: Reply, unsure: bool, live: int, created: int,
    launchCount: int, workloadStarts: int, confirmed: bool, swept: bool, now: int }
  var s: State

  pure val creator = 1
  pure val reconciler = 2
  pure val deadline = 3
  pure val horizon = 4

  // States in which the workload may already have started. A recovery or an
  // interruption abandons them instead of resuming.
  pure def abandons(l: LState): bool =
    Set(Accepted, Verified, InputOk, Executing).contains(l)

  pure def isOpenState(l: LState): bool =
    not(Set(Rejected, Terminated, Failed, Interrupted, ClosedUnconfirmed).contains(l))

  pure def finalState(r: Reason, flagged: bool): LState =
    if (flagged) Failed
    else if (r == NoFailure) Terminated
    else if (r == Abandoned) Interrupted
    else Failed

  pure def launchable(fault: Fault, l: LState): bool =
    l == Launching or (fault == CallFirst and l == Intent)

  pure def alive(st: State, p: int): bool =
    if (p == creator) st.creatorUp else st.reconcilerUp

  // The lock decides who may act. The NoLock mutant lets the reconciler act
  // without it. Only the reconciler acts after it has mapped the record.
  pure def mayAct(st: State, p: int): bool =
    alive(st, p) and (st.holder == p or (st.fault == NoLock and p == reconciler))
      and (p == creator or st.reconciled)

  action initialize(f: Fault): bool = s' = { fault: f, ledger: Intent, reason: NoFailure,
    bound: false, unconfirmed: false, holder: creator, creatorUp: true,
    reconcilerUp: false, reconciled: false, inflight: NoReply, unsure: false, live: 0,
    created: 0, launchCount: 0, workloadStarts: 0, confirmed: false, swept: false, now: 0 }
  action init = initialize(Good)
  action retryInit = initialize(RetryLaunch)
  action trustInit = initialize(TrustTerminate)
  action callFirstInit = initialize(CallFirst)
  action resumeInit = initialize(ResumeWorkload)
  action noLockInit = initialize(NoLock)
  action closeWithVmInit = initialize(CloseWithVm)

  // Lock and process lifecycle.
  action acquire = all {
    s.reconcilerUp, s.holder == 0, not(s.reconciled),
    s' = { ...s, holder: reconciler }
  }
  action release(p: int): bool = all {
    s.holder == p, s.inflight == NoReply,
    s' = { ...s, holder: 0, reconciled: if (p == reconciler) false else s.reconciled }
  }
  action crashCreator = all {
    s.creatorUp,
    s' = { ...s, creatorUp: false, inflight: NoReply,
      holder: if (s.holder == creator) 0 else s.holder }
  }
  action crashReconciler = all {
    s.reconcilerUp,
    s' = { ...s, reconcilerUp: false, reconciled: false,
      holder: if (s.holder == reconciler) 0 else s.holder }
  }
  action startReconciler = all {
    not(s.reconcilerUp),
    s' = { ...s, reconcilerUp: true, reconciled: false }
  }

  // The reconciler maps the persisted record once after it takes the lock.
  // The creator's launch path never runs this.
  action recoverMap(p: int): bool = all {
    p == reconciler, alive(s, p), not(s.reconciled),
    s.holder == reconciler or s.fault == NoLock,
    s' = { ...s, reconciled: true,
      ledger: if (s.ledger == Intent or s.ledger == Launching) Unknown
        else if (s.fault != ResumeWorkload and abandons(s.ledger)) Terminating
        else s.ledger,
      reason: if (s.fault != ResumeWorkload and abandons(s.ledger)) Abandoned else s.reason }
  }

  // The launch path: persist launching, call the controller, persist its answer.
  action persistLaunching(p: int): bool = all {
    p == creator, s.fault != CallFirst, mayAct(s, p), s.ledger == Intent,
    s' = { ...s, ledger: Launching }
  }
  action callLaunchOk(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchOk, live: s.live + 1, created: s.created + 1,
      launchCount: s.launchCount + 1 }
  }
  action callLaunchNo(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchNo, launchCount: s.launchCount + 1 }
  }
  action callLaunchUnsureVm(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchUnsure, live: s.live + 1, created: s.created + 1,
      launchCount: s.launchCount + 1 }
  }
  action callLaunchUnsureNoVm(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchUnsure, launchCount: s.launchCount + 1 }
  }
  action recordLaunch(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight != NoReply,
    s' = { ...s, inflight: NoReply,
      bound: s.inflight == LaunchOk,
      unsure: s.unsure or s.inflight == LaunchUnsure,
      ledger: if (s.inflight == LaunchOk) Accepted
        else if (s.inflight == LaunchNo) Rejected
        else Unknown }
  }

  // Once the record is Accepted, the driver verifies the VM's nonce and runs the workflow.
  action verifyMatch(p: int): bool = all {
    mayAct(s, p), s.ledger == Accepted, s.live > 0,
    s' = { ...s, ledger: Verified }
  }
  action verifyFail(p: int): bool = all {
    mayAct(s, p), s.ledger == Accepted,
    s' = { ...s, ledger: Terminating, reason: Mismatch }
  }
  action deliverInput(p: int): bool = all {
    mayAct(s, p), s.ledger == Verified,
    s' = { ...s, ledger: InputOk }
  }
  // Executing is persisted before the start hook, so a crash never repeats the start.
  action startWorkload(p: int): bool = all {
    mayAct(s, p), s.ledger == InputOk,
    s' = { ...s, ledger: Executing, workloadStarts: s.workloadStarts + 1 }
  }
  action resumeWorkload(p: int): bool = all {
    mayAct(s, p), s.fault == ResumeWorkload, s.ledger == Executing,
    s' = { ...s, workloadStarts: s.workloadStarts + 1 }
  }
  action finishWorkload(p: int): bool = all {
    mayAct(s, p), s.ledger == Executing,
    s' = { ...s, ledger: WorkflowDone }
  }
  action collect(p: int): bool = all {
    mayAct(s, p), s.ledger == WorkflowDone,
    s' = { ...s, ledger: Collected }
  }
  action teardown(p: int): bool = all {
    mayAct(s, p), s.ledger == Collected,
    s' = { ...s, ledger: Terminating, reason: NoFailure }
  }
  action interrupt(p: int): bool = all {
    mayAct(s, p), abandons(s.ledger),
    s' = { ...s, ledger: Terminating, reason: Abandoned }
  }

  // Recovery of an unknown launch: a VM the nonce identifies is bound and
  // terminated without work. Without one, the launch closes unconfirmed at the
  // deadline. The record closes only once it has no VM.
  action sweepFound(p: int): bool = all {
    mayAct(s, p), s.ledger == Unknown, s.live > 0,
    s' = { ...s, ledger: Terminating, reason: Recovered, bound: true }
  }
  action retryLaunch(p: int): bool = all {
    s.fault == RetryLaunch, mayAct(s, p), s.ledger == Unknown,
    s' = { ...s, ledger: Launching }
  }
  action closeUnconfirmed(p: int): bool = all {
    mayAct(s, p), s.now >= deadline, s.ledger == Unknown, not(s.bound),
    s' = { ...s, ledger: ClosedUnconfirmed }
  }
  // Past the deadline a bound record is flagged and stays open. The CloseWithVm
  // mutant closes it anyway, while the VM may still run.
  action flagOverdue(p: int): bool = all {
    mayAct(s, p), s.now >= deadline, s.ledger == Terminating, not(s.unconfirmed),
    s' = if (s.fault == CloseWithVm)
      { ...s, ledger: ClosedUnconfirmed }
    else
      { ...s, unconfirmed: true }
  }

  // Teardown. Terminate changes the environment but gives the driver no
  // evidence. Only a fresh get that reports Terminated confirms it.
  action sendTerminate(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, s.live > 0,
    s' = { ...s, live: s.live - 1 }
  }
  action trustTerminate(p: int): bool = all {
    s.fault == TrustTerminate, mayAct(s, p), s.ledger == Terminating, s.live > 0,
    s' = { ...s, ledger: finalState(s.reason, s.unconfirmed), confirmed: true }
  }
  action confirmTerminated(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, s.live == 0, s.created > 0,
    s' = { ...s, ledger: finalState(s.reason, s.unconfirmed), confirmed: true }
  }

  // The sweep needs only a live reconciler. It terminates a live VM that no
  // record claims and whose nonce the closed record proves.
  action sweepTerminate: bool = all {
    s.reconcilerUp, not(isOpenState(s.ledger)), not(s.bound), s.live > 0,
    s' = { ...s, live: s.live - 1, swept: true }
  }

  // A VM from a launch whose response was lost may appear late.
  action lateAppear: bool = all {
    s.unsure, s.created == 0, not(s.bound),
    s.ledger == Unknown or s.ledger == ClosedUnconfirmed,
    s' = { ...s, live: s.live + 1, created: s.created + 1 }
  }

  action tick = all {
    s.now < horizon,
    s' = { ...s, now: s.now + 1 }
  }

  action stepProc(p: int): bool = any {
    persistLaunching(p), callLaunchOk(p), callLaunchNo(p), callLaunchUnsureVm(p),
    callLaunchUnsureNoVm(p), recordLaunch(p), recoverMap(p), verifyMatch(p), verifyFail(p),
    deliverInput(p), startWorkload(p), resumeWorkload(p), finishWorkload(p), collect(p),
    teardown(p), interrupt(p), sweepFound(p), retryLaunch(p), closeUnconfirmed(p),
    flagOverdue(p), sendTerminate(p), trustTerminate(p), confirmTerminated(p)
  }

  action step = any {
    stepProc(creator), stepProc(reconciler),
    acquire, release(creator), release(reconciler), crashCreator, crashReconciler,
    startReconciler, sweepTerminate, lateAppear, tick
  }

  // Invariants of the implementation.
  // One VM per launch at a time, and no second launch after an unknown response.
  val atMostOneLiveVm = s.live <= 1
  val noRetryAfterUnknown = s.launchCount <= 1
  // Success is reported only for a VM that terminated and was confirmed by get.
  val successNeedsTermination = (s.ledger == Terminated) implies (s.live == 0 and s.confirmed)
  // The launch call is authorized only by a persisted launching state.
  val callAfterWrite = (s.created > 0) implies (s.ledger != Intent)
  // A workflow starts once, and a restart never resumes it.
  val workloadStartedOnce = s.workloadStarts <= 1
  // A closed record never leaves a live VM it can still see. A live VM of a
  // closed record is unbound, so the nonce sweep can still find it.
  val closedLiveVmSweepable = (not(isOpenState(s.ledger)) and s.live > 0) implies not(s.bound)
  // Only the lock holder acts on the record: the reconciler maps it only while
  // holding the lock, and the creator issues calls only while holding it.
  val exclusiveDriver = (s.reconciled implies s.holder == reconciler)
    and (s.inflight != NoReply implies s.holder == creator)
  val safety = all { atMostOneLiveVm, noRetryAfterUnknown, successNeedsTermination,
    callAfterWrite, workloadStartedOnce, closedLiveVmSweepable, exclusiveDriver }

  // Negated reachability predicates, queried by bounded model checking.
  val noSuccessWitness = s.ledger != Terminated
  val noRecoveredWitness = not(s.ledger == Failed and s.reason == Recovered)
  val noUnconfirmedWitness = s.ledger != ClosedUnconfirmed
  val noInterruptWitness = s.ledger != Interrupted
  val noFlaggedWitness = not(s.ledger == Failed and s.unconfirmed)
  val noSweepWitness = not(s.swept)
  val noTakeoverWitness = not(s.ledger == Interrupted and s.holder == reconciler)

  run successTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(startWorkload(creator)).then(finishWorkload(creator)).then(collect(creator))
    .then(teardown(creator)).then(sendTerminate(creator)).then(confirmTerminated(creator))
    .expect(s.ledger == Terminated and safety)
  run recoveredTest = init.then(persistLaunching(creator)).then(callLaunchUnsureVm(creator))
    .then(recordLaunch(creator)).then(crashCreator).then(startReconciler).then(acquire)
    .then(recoverMap(reconciler)).then(sweepFound(reconciler)).then(sendTerminate(reconciler))
    .then(confirmTerminated(reconciler))
    .expect(s.ledger == Failed and s.reason == Recovered and safety)
  run unconfirmedTest = init.then(persistLaunching(creator)).then(callLaunchUnsureNoVm(creator))
    .then(recordLaunch(creator)).then(tick).then(tick).then(tick)
    .then(closeUnconfirmed(creator))
    .expect(s.ledger == ClosedUnconfirmed and safety)
  run restartInterruptTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(startWorkload(creator)).then(crashCreator).then(startReconciler).then(acquire)
    .then(recoverMap(reconciler)).then(sendTerminate(reconciler))
    .then(confirmTerminated(reconciler))
    .expect(s.ledger == Interrupted and s.holder == reconciler and safety)
  run rejectedTest = init.then(persistLaunching(creator)).then(callLaunchNo(creator))
    .then(recordLaunch(creator)).expect(s.ledger == Rejected and s.live == 0 and safety)
  run overdueFlagTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(startWorkload(creator)).then(finishWorkload(creator)).then(collect(creator))
    .then(teardown(creator)).then(tick).then(tick).then(tick)
    .then(flagOverdue(creator))
    .expect(s.ledger == Terminating and s.unconfirmed and s.live == 1 and safety)
  run lateSweepTest = init.then(persistLaunching(creator)).then(callLaunchUnsureNoVm(creator))
    .then(recordLaunch(creator)).then(tick).then(tick).then(tick)
    .then(closeUnconfirmed(creator)).then(startReconciler).then(lateAppear)
    .then(sweepTerminate)
    .expect(s.swept and s.live == 0 and s.ledger == ClosedUnconfirmed and safety)
}
