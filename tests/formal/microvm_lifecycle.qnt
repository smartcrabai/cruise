// Symbolic model of the launch ledger for one session intent, mirroring
// src/microvm/{ledger,lifecycle,reconcile}.rs.
//
// Two processes can drive the record: the creator that began the launch, and a
// reconciler that starts later. Only the holder of the per-launch lock may act,
// and a crash releases the lock. The reconciler maps the persisted record once
// (recoverMap) before it acts.
//
// Identity. A VM is ours only after it answers our nonce, and that proof is
// persisted (proven). A launch can return the wrong VM id (the decoy). Then the
// record names the decoy, our own VM (ours) runs unseen, and a record whose
// identity was never proven stays open until its deadline. Until then it hunts
// by nonce, and the sweep keeps searching for ours after the record closes.
// Workload hooks never run against an unproven VM.
//
// Termination is confirmed and persisted (vmTerminated) before local cleanup.
// Cleanup is abstracted away, because it cannot change a closed record.
//
// Abstractions. Hooks run in zero time and never hang, so timeouts are not
// modeled. Revisions are not modeled; the CAS is tested in Rust. A probe that
// is unreachable is a VM that is alive but not yet proven, so no action is
// taken on it. A lagging list is not modeled, and Rust tests cover it.
// Liveness is not checked by bounded model checking.
module microvm_lifecycle {
  type Fault = Good | RetryLaunch | TrustTerminate | CallFirst | ResumeWorkload
    | NoLock | CloseWithVm | EarlyClose | HookUnproven | SweepSkipsClosed | UnreachableClear
    | HuntGated | CloseOnMatch | PollNoStart

  type LState = Intent | Launching | Accepted | Rejected | Unknown | Verified
    | InputOk | Executing | WorkflowDone | Collected | Terminating | Terminated
    | Failed | Interrupted | ClosedUnconfirmed

  type Reason = NoFailure | Abandoned | Recovered | Mismatch
  type Reply = NoReply | LaunchOk | LaunchNo | LaunchUnsure | LaunchWrong

  type State = { fault: Fault, ledger: LState, reason: Reason, bound: bool,
    unconfirmed: bool, proven: bool, vmTerminated: bool, wrong: bool, decoy: bool,
    holder: int, creatorUp: bool, reconcilerUp: bool, reconciled: bool,
    inflight: Reply, unsure: bool, ours: int, created: int, launchCount: int,
    workloadStarts: int, swept: bool, hookedUnproven: bool, now: int,
    matched: bool, hunted: bool }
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

  // The state a record closes in once its recorded VM is confirmed. A flagged
  // record closes as a failure.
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
  // without it. The reconciler acts only after it has mapped the record.
  pure def mayAct(st: State, p: int): bool =
    alive(st, p) and (st.holder == p or (st.fault == NoLock and p == reconciler))
      and (p == creator or st.reconciled)

  // An ours-VM is sweepable while its record is unproven. The SweepSkipsClosed
  // mutant stops the sweep at closed records.
  pure def sweepable(st: State): bool =
    not(st.proven) and (isOpenState(st.ledger) or st.fault != SweepSkipsClosed)

  action initialize(f: Fault): bool = s' = { fault: f, ledger: Intent, reason: NoFailure,
    bound: false, unconfirmed: false, proven: false, vmTerminated: false, wrong: false,
    decoy: false, holder: creator, creatorUp: true, reconcilerUp: false,
    reconciled: false, inflight: NoReply, unsure: false, ours: 0, created: 0,
    launchCount: 0, workloadStarts: 0, swept: false, hookedUnproven: false, now: 0,
    matched: false, hunted: false }
  action init = initialize(Good)
  action retryInit = initialize(RetryLaunch)
  action trustInit = initialize(TrustTerminate)
  action callFirstInit = initialize(CallFirst)
  action resumeInit = initialize(ResumeWorkload)
  action noLockInit = initialize(NoLock)
  action closeWithVmInit = initialize(CloseWithVm)
  action earlyCloseInit = initialize(EarlyClose)
  action unreachableClearInit = initialize(UnreachableClear)
  action hookUnprovenInit = initialize(HookUnproven)
  action sweepSkipsInit = initialize(SweepSkipsClosed)
  action huntGatedInit = initialize(HuntGated)
  action closeOnMatchInit = initialize(CloseOnMatch)
  action pollNoStartInit = initialize(PollNoStart)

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
    s' = { ...s, inflight: LaunchOk, ours: s.ours + 1, created: s.created + 1,
      launchCount: s.launchCount + 1 }
  }
  action callLaunchWrong(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchWrong, ours: s.ours + 1, created: s.created + 1,
      decoy: true, launchCount: s.launchCount + 1 }
  }
  action callLaunchNo(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchNo, launchCount: s.launchCount + 1 }
  }
  action callLaunchUnsureVm(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchUnsure, ours: s.ours + 1, created: s.created + 1,
      launchCount: s.launchCount + 1 }
  }
  action callLaunchUnsureNoVm(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight == NoReply, launchable(s.fault, s.ledger),
    s' = { ...s, inflight: LaunchUnsure, launchCount: s.launchCount + 1 }
  }
  action recordLaunch(p: int): bool = all {
    p == creator, mayAct(s, p), s.inflight != NoReply,
    s' = { ...s, inflight: NoReply,
      bound: s.inflight == LaunchOk or s.inflight == LaunchWrong,
      wrong: s.inflight == LaunchWrong,
      unsure: s.unsure or s.inflight == LaunchUnsure,
      ledger: if (s.inflight == LaunchOk or s.inflight == LaunchWrong) Accepted
        else if (s.inflight == LaunchNo) Rejected
        else Unknown }
  }

  // An accepted record proves the VM it named. Only the right VM can prove it.
  action verifyMatch(p: int): bool = all {
    mayAct(s, p), s.ledger == Accepted, not(s.wrong), s.ours > 0,
    s' = { ...s, ledger: Verified, proven: true }
  }
  // The wrong VM answers with another nonce. The record is not proven, and it
  // is terminated as a mismatch. Our own VM is left for the hunt.
  action verifyFail(p: int): bool = all {
    mayAct(s, p), s.ledger == Accepted, s.wrong,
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
  // Stop and collect run only against a VM whose identity is proven.
  action interrupt(p: int): bool = all {
    mayAct(s, p), abandons(s.ledger),
    s' = { ...s, ledger: Terminating, reason: Abandoned,
      hookedUnproven: s.hookedUnproven or (not(s.proven) and s.fault == HookUnproven) }
  }

  // Recovery of an unknown launch: a VM the nonce identifies is bound and
  // terminated without work. Without one, the launch closes unconfirmed at the
  // deadline. The record closes only once it has no VM.
  action sweepFound(p: int): bool = all {
    mayAct(s, p), s.ledger == Unknown, s.ours > 0,
    s' = { ...s, ledger: Terminating, reason: Recovered, bound: true, wrong: false,
      proven: true }
  }
  action retryLaunch(p: int): bool = all {
    s.fault == RetryLaunch, mayAct(s, p), s.ledger == Unknown,
    s' = { ...s, ledger: Launching }
  }
  action closeUnconfirmed(p: int): bool = all {
    mayAct(s, p), s.now >= deadline, s.ledger == Unknown, not(s.bound),
    s' = { ...s, ledger: ClosedUnconfirmed }
  }

  // Termination of the recorded VM. The recorded VM is the decoy when wrong,
  // and ours otherwise. The confirmation is persisted, and only then is the
  // record eligible to close.
  action sendTerminate(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, not(s.vmTerminated),
    if (s.wrong) s.decoy else s.ours > 0,
    s' = if (s.wrong) { ...s, decoy: false } else { ...s, ours: s.ours - 1 }
  }
  action confirmRecorded(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, not(s.vmTerminated), s.created > 0,
    if (s.wrong) not(s.decoy) else s.ours == 0,
    s' = { ...s, vmTerminated: true }
  }
  // The hunt runs on every pass of a proof-less record, whether or not the
  // recorded VM is confirmed. The HuntGated mutant waits for the recorded VM,
  // as the old code did.
  pure def huntable(st: State): bool =
    st.ledger == Terminating and not(st.proven) and st.ours > 0
      and (st.fault != HuntGated or st.vmTerminated)
  // The hunt finds a VM that proves our nonce and terminates it.
  action huntTerminate(p: int): bool = all {
    mayAct(s, p), huntable(s),
    s' = { ...s, ours: s.ours - 1, matched: true, hunted: true }
  }
  // The hunt finds a VM that proves our nonce, but its termination is not
  // confirmed. The record stays open while that VM may still run.
  action huntIgnored(p: int): bool = all {
    mayAct(s, p), huntable(s),
    s' = { ...s, matched: true }
  }
  // A proven record closes once its recorded VM is confirmed.
  action closeProven(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, s.vmTerminated, s.proven,
    s' = { ...s, ledger: finalState(s.reason, s.unconfirmed) }
  }
  // An unproven record is flagged, and closes only at its deadline.
  action flagUnproven(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, s.vmTerminated, not(s.proven),
    not(s.unconfirmed),
    s' = { ...s, unconfirmed: true }
  }
  // At the deadline the record is flagged exactly when a VM of ours may still run.
  // A matched VM keeps the record open until it is confirmed gone. The
  // UnreachableClear mutant treats an unreachable VM as clear, and closes
  // unflagged. The CloseOnMatch mutant closes a matched record anyway.
  action closeUnproven(p: int): bool = all {
    mayAct(s, p), s.ledger == Terminating, s.vmTerminated, not(s.proven),
    s.now >= deadline,
    s.fault == CloseOnMatch or not(s.matched and s.ours > 0),
    s' = { ...s, ledger: Failed,
      unconfirmed: if (s.fault == UnreachableClear) false else s.ours > 0 }
  }
  // A proven record past its deadline is flagged, and stays open until confirmed.
  // The CloseWithVm mutant closes it while its VM may still run.
  action flagOverdue(p: int): bool = all {
    mayAct(s, p), s.now >= deadline, s.ledger == Terminating, s.proven,
    not(s.vmTerminated), not(s.unconfirmed),
    s' = if (s.fault == CloseWithVm)
      { ...s, ledger: Failed, unconfirmed: true }
    else
      { ...s, unconfirmed: true }
  }
  // The EarlyClose mutant closes an unproven record before its deadline.
  action closeEarly(p: int): bool = all {
    s.fault == EarlyClose, mayAct(s, p), s.ledger == Terminating, not(s.proven),
    s' = { ...s, ledger: Failed }
  }
  // The executing record may reach the disk before the directory sync fails.
  // The driver reloads it as executing, with no start in this process, and
  // interrupts it. The PollNoStart mutant polls the workflow instead.
  action executingCommitFails(p: int): bool = all {
    mayAct(s, p), s.ledger == InputOk,
    s' = if (s.fault == PollNoStart) { ...s, ledger: Executing }
      else { ...s, ledger: Terminating, reason: Abandoned }
  }
  // The TrustTerminate mutant treats the terminate response as termination proof.
  action trustTerminate(p: int): bool = all {
    s.fault == TrustTerminate, mayAct(s, p), s.ledger == Terminating, s.ours > 0,
    s.proven,
    s' = { ...s, ledger: finalState(s.reason, s.unconfirmed), vmTerminated: true }
  }

  // The sweep needs only a live reconciler. It terminates a live VM of ours
  // whose nonce the closed record proved, while the record is still sweepable.
  action sweepTerminate: bool = all {
    s.reconcilerUp, not(isOpenState(s.ledger)), sweepable(s), s.ours > 0,
    s' = { ...s, ours: s.ours - 1, swept: true }
  }

  // A VM from a launch whose response was lost may appear late.
  action lateAppear: bool = all {
    s.unsure, s.created == 0, not(s.bound),
    s.ledger == Unknown or s.ledger == ClosedUnconfirmed,
    s' = { ...s, ours: s.ours + 1, created: s.created + 1 }
  }

  action tick = all {
    s.now < horizon,
    s' = { ...s, now: s.now + 1 }
  }

  action stepProc(p: int): bool = any {
    persistLaunching(p), callLaunchOk(p), callLaunchWrong(p), callLaunchNo(p),
    callLaunchUnsureVm(p), callLaunchUnsureNoVm(p), recordLaunch(p), recoverMap(p),
    verifyMatch(p), verifyFail(p), deliverInput(p), startWorkload(p), resumeWorkload(p),
    finishWorkload(p), collect(p), teardown(p), interrupt(p), sweepFound(p),
    retryLaunch(p), closeUnconfirmed(p), sendTerminate(p), confirmRecorded(p),
    huntTerminate(p), huntIgnored(p), closeProven(p), flagUnproven(p), closeUnproven(p),
    flagOverdue(p), closeEarly(p), trustTerminate(p), executingCommitFails(p)
  }

  action step = any {
    stepProc(creator), stepProc(reconciler),
    acquire, release(creator), release(reconciler), crashCreator, crashReconciler,
    startReconciler, sweepTerminate, lateAppear, tick
  }

  // Invariants of the implementation.
  // One VM of ours per launch at a time, and no second launch after an unknown response.
  val atMostOneLiveVm = s.ours <= 1
  val noRetryAfterUnknown = s.launchCount <= 1
  // Success is reported only for a proven VM whose termination was confirmed and
  // persisted, with no VM of ours or the decoy left running.
  val successNeedsTermination = (s.ledger == Terminated) implies
    (s.ours == 0 and not(s.decoy) and s.vmTerminated and s.proven)
  // The launch call is authorized only by a persisted launching state.
  val callAfterWrite = (s.created > 0) implies (s.ledger != Intent)
  // A workflow starts once, and a restart never resumes it.
  val workloadStartedOnce = s.workloadStarts <= 1
  // A closed record never leaves a VM of ours running unless the nonce sweep
  // can still find it.
  val closedLiveVmSweepable = (not(isOpenState(s.ledger)) and s.ours > 0) implies sweepable(s)
  // An unproven record does not close before its deadline. Rejected records
  // never had a VM.
  val unprovenClosesOnlyAtDeadline = (not(isOpenState(s.ledger)) and not(s.proven)
    and s.ledger != Rejected) implies (s.now >= deadline)
  // A closed unproven record that may still have a VM of ours is flagged, so an
  // operator sees the open question. Records closed as ClosedUnconfirmed carry
  // that flag in their state.
  val unprovenCloseFlagsLiveVm = (not(isOpenState(s.ledger)) and not(s.proven)
    and s.ledger != Rejected and s.ledger != ClosedUnconfirmed and s.ours > 0)
    implies s.unconfirmed
  // No stop or collect hook runs against a VM whose identity was never proven.
  val hooksOnlyProven = not(s.hookedUnproven)
  // Only the lock holder acts on the record: the reconciler maps it only while
  // holding the lock, and the creator issues calls only while holding it.
  val exclusiveDriver = (s.reconciled implies s.holder == reconciler)
    and (s.inflight != NoReply implies s.holder == creator)
  // The hunt runs on every pass of a proof-less record, so no VM of ours it
  // could find is left unhunted: the hunt is enabled whenever the record is open.
  val unprovenHuntEnabled = (s.ledger == Terminating and not(s.proven) and s.ours > 0)
    implies huntable(s)
  // A closed unproven record never leaves a matched VM of ours behind open: the
  // record closes flagged only when no VM proved our nonce.
  val unprovenCloseNoMatchedVm = (not(isOpenState(s.ledger)) and not(s.proven)
    and s.ours > 0) implies not(s.matched)
  // A workflow reports done only after it was started in this process.
  val doneOnlyAfterStart = Set(WorkflowDone, Collected, Terminated).contains(s.ledger)
    implies (s.workloadStarts >= 1)
  val safety = all { atMostOneLiveVm, noRetryAfterUnknown, successNeedsTermination,
    callAfterWrite, workloadStartedOnce, closedLiveVmSweepable, unprovenClosesOnlyAtDeadline,
    unprovenCloseFlagsLiveVm, hooksOnlyProven, exclusiveDriver, unprovenHuntEnabled,
    unprovenCloseNoMatchedVm, doneOnlyAfterStart }

  // Negated reachability predicates, queried by bounded model checking.
  val noSuccessWitness = s.ledger != Terminated
  val noRecoveredWitness = not(s.ledger == Failed and s.reason == Recovered)
  val noUnconfirmedWitness = s.ledger != ClosedUnconfirmed
  val noInterruptWitness = s.ledger != Interrupted
  val noFlaggedWitness = not(s.ledger == Failed and s.unconfirmed and s.proven)
  val noUnprovenCloseWitness = not(s.ledger == Failed and not(s.proven))
  val noUnreachableCloseWitness = not(s.ledger == Failed and not(s.proven) and s.wrong
    and s.ours > 0)
  val noSweepWitness = not(s.swept)
  val noTakeoverWitness = not(s.ledger == Interrupted and s.holder == reconciler)
  val noHuntBeforeConfirmWitness = not(s.hunted and not(s.vmTerminated))

  run successTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(startWorkload(creator)).then(finishWorkload(creator)).then(collect(creator))
    .then(teardown(creator)).then(sendTerminate(creator)).then(confirmRecorded(creator))
    .then(closeProven(creator))
    .expect(s.ledger == Terminated and safety)
  run recoveredTest = init.then(persistLaunching(creator)).then(callLaunchUnsureVm(creator))
    .then(recordLaunch(creator)).then(sweepFound(creator)).then(sendTerminate(creator))
    .then(confirmRecorded(creator)).then(closeProven(creator))
    .expect(s.ledger == Failed and s.reason == Recovered and safety)
  run unconfirmedTest = init.then(persistLaunching(creator)).then(callLaunchUnsureNoVm(creator))
    .then(recordLaunch(creator)).then(tick).then(tick).then(tick)
    .then(closeUnconfirmed(creator))
    .expect(s.ledger == ClosedUnconfirmed and safety)
  run restartInterruptTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(startWorkload(creator)).then(crashCreator).then(startReconciler).then(acquire)
    .then(recoverMap(reconciler)).then(sendTerminate(reconciler))
    .then(confirmRecorded(reconciler)).then(closeProven(reconciler))
    .expect(s.ledger == Interrupted and s.holder == reconciler and safety)
  run rejectedTest = init.then(persistLaunching(creator)).then(callLaunchNo(creator))
    .then(recordLaunch(creator)).expect(s.ledger == Rejected and s.ours == 0 and safety)
  run overdueFlagTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(startWorkload(creator)).then(finishWorkload(creator)).then(collect(creator))
    .then(teardown(creator)).then(tick).then(tick).then(tick)
    .then(flagOverdue(creator))
    .expect(s.ledger == Terminating and s.unconfirmed and s.ours == 1 and safety)
  run wrongVmDeadlineTest = init.then(persistLaunching(creator)).then(callLaunchWrong(creator))
    .then(recordLaunch(creator)).then(interrupt(creator)).then(sendTerminate(creator))
    .then(confirmRecorded(creator)).then(flagUnproven(creator)).then(tick).then(tick)
    .then(tick).then(closeUnproven(creator))
    .expect(s.ledger == Failed and s.wrong and s.ours == 1 and safety)
  run executingFailureTest = init.then(persistLaunching(creator)).then(callLaunchOk(creator))
    .then(recordLaunch(creator)).then(verifyMatch(creator)).then(deliverInput(creator))
    .then(executingCommitFails(creator))
    .expect(s.ledger == Terminating and s.workloadStarts == 0 and safety)
  run matchedKeepsOpenTest = init.then(persistLaunching(creator)).then(callLaunchWrong(creator))
    .then(recordLaunch(creator)).then(interrupt(creator)).then(huntIgnored(creator))
    .then(sendTerminate(creator)).then(confirmRecorded(creator)).then(flagUnproven(creator))
    .then(tick).then(tick).then(tick)
    .expect(s.ledger == Terminating and s.matched and s.ours == 1 and s.now >= deadline
      and safety)
  run lateSweepTest = init.then(persistLaunching(creator)).then(callLaunchUnsureNoVm(creator))
    .then(recordLaunch(creator)).then(tick).then(tick).then(tick)
    .then(closeUnconfirmed(creator)).then(startReconciler).then(lateAppear)
    .then(sweepTerminate)
    .expect(s.swept and s.ours == 0 and s.ledger == ClosedUnconfirmed and safety)
}
