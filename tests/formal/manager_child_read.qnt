// Bounded abstraction of the coordinator reading the saved session of one launched child:
// the state file can be unreadable at any time, for a moment or for good, while the child
// runs, finishes, fails or loses its process. Each failed read is one step, so the child,
// the file and the owner can change between two reads. Atomic actions abstract the control
// and writer locks. Does not model the filesystem, why a read fails, more than one child,
// pause, or Git.
// Production: session_read::Reads, manager_coordinator::{observe_child,
// inspect_goal_children, resume_task}, manager_coordinator::interruption::{block,
// block_unreadable, recover}.
module manager_child_read {
  type State = { status: str, cause: str, readable: bool, failed: int, phase: str,
    owner: bool, launches: int, requests: int, integrated: bool, hidden: int }
  var s: State
  var previous: State
  var event: str
  // Production reads five times; three keep the traces short.
  pure val MAX_READS = 3
  // `phase` is the saved phase of the child, `owner` the process that executes it.
  // `failed` counts the failed reads of the current inspection.
  pure val initial: State = { status: "active", cause: "none", readable: true, failed: 0,
    phase: "running", owner: true, launches: 1, requests: 1, integrated: false, hidden: 0 }
  action init = all { s' = initial, previous' = initial, event' = "init" }
  action record(n: State, e: str): bool = all { previous' = s, s' = n, event' = e }
  val active = s.status == "active"

  // Outside Manager's control, also while the Goal is blocked.
  action hide = all { s.readable, s.hidden < 2,
    record({ ...s, readable: false, hidden: s.hidden + 1 }, "hide") }
  action restore = all { not(s.readable), record({ ...s, readable: true }, "restore") }
  action childCompletes = all { s.owner,
    record({ ...s, phase: "completed", owner: false }, "childCompletes") }
  action childFails = all { s.owner,
    record({ ...s, phase: "failed", owner: false }, "childFails") }
  action ownerDies = all { s.owner, record({ ...s, owner: false }, "ownerDies") }

  // One inspection: a readable child is left alone, integrated or found interrupted.
  action readSucceeds = all { active, not(s.integrated), s.readable,
    if (not(s.owner) and s.phase == "completed")
      record({ ...s, failed: 0, integrated: true }, "integrate")
    else if (not(s.owner) and s.phase == "running")
      record({ ...s, failed: 0, status: "blocked", cause: "interrupted" }, "interrupt")
    else record({ ...s, failed: 0 }, "observe") }
  action readFails = all { active, not(s.integrated), not(s.readable),
    if (s.failed + 1 < MAX_READS) record({ ...s, failed: s.failed + 1 }, "readAgain")
    else record({ ...s, failed: 0, status: "blocked", cause: "unreadable" }, "blockUnread") }

  // `cruise manager resume GOAL`. An unreadable child may still run or have finished; it is
  // left as it is. Only a child whose process is gone without a result is suspended.
  // `manager_corrections.qnt` covers an interruption whose owner turns out to be alive.
  action recover = all { s.status == "blocked", s.readable,
    record({ ...s, status: "active", cause: "none",
      phase: if (s.phase == "running" and not(s.owner)) "suspended" else s.phase },
      "recover") }
  action rejectRecovery = all { s.status == "blocked", not(s.readable),
    record(s, "rejectRecovery") }
  // `cruise manager resume GOAL TASK`: the only action here that starts the child.
  action resumeTask = all { active, s.readable, not(s.owner), s.launches < 3,
    Set("failed", "suspended").contains(s.phase),
    record({ ...s, phase: "running", owner: true, launches: s.launches + 1,
      requests: s.requests + 1 }, "launch") }
  action idle = record(s, "idle")
  action step = any { hide, restore, childCompletes, childFails, ownerDies, readSucceeds,
    readFails, recover, rejectRecovery, resumeTask, idle }

  val oneFailedReadDoesNotBlock =
    (s.cause == "unreadable" and previous.cause != "unreadable") implies all {
      event == "blockUnread", not(previous.readable), previous.failed == MAX_READS - 1 }
  // Nothing but an explicit task resume starts the child, and never beside another process.
  val launchedOnlyOnRequest = all { s.launches == s.requests,
    s.launches != previous.launches implies event == "launch" and not(previous.owner) }
  val recoveryReattaches = event == "recover" implies all { previous.readable,
    s == { ...previous, status: "active", cause: "none", phase: s.phase },
    s.phase != previous.phase implies
      previous.phase == "running" and not(previous.owner) and s.phase == "suspended" }
  // A result saved while the Goal was blocked is neither overwritten nor run again.
  val resultIsKept = previous.phase == "completed" implies s.phase == "completed"
  val blockedUntilRecovered = (previous.status == "blocked" and event != "recover") implies
    s.status == "blocked" and s.cause == previous.cause and not(s.integrated)
  val rejectionChangesNothing = event == "rejectRecovery" implies s == previous
  val lifecycle = all {
    s.owner implies s.phase == "running",
    s.integrated implies s.phase == "completed" and s.status == "active",
    s.status == "blocked" iff s.cause != "none",
    s.failed < MAX_READS,
  }
  val safety = all { oneFailedReadDoesNotBlock, launchedOnlyOnRequest, recoveryReattaches,
    resultIsKept, blockedUntilRecovered, rejectionChangesNothing, lifecycle }

  run transientFailureDoesNotBlockTest = init.then(hide).then(readFails).then(readFails)
    .then(restore).then(readSucceeds)
    .expect(s.status == "active" and s.failed == 0 and s.launches == 1 and safety)
  run lastingFailureBlocksTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).expect(s.cause == "unreadable" and s.owner and safety)
  run runningChildIsReattachedTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).then(restore).then(recover).then(readSucceeds).then(childCompletes)
    .then(readSucceeds).expect(s.integrated and s.launches == 1 and safety)
  run resultOfABlockedGoalIsIntegratedTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).then(childCompletes).then(restore).then(recover).then(readSucceeds)
    .expect(s.integrated and s.launches == 1 and safety)
  run reattachedChildIsNotLaunchedTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).then(restore).then(recover).then(resumeTask).fail()
  run goneSessionStaysBlockedTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).then(rejectRecovery).expect(s.status == "blocked" and safety)
  run goneSessionIsNotRecoveredTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).then(recover).fail()
  run deadChildNeedsAnExplicitResumeTest = init.then(hide).then(readFails).then(readFails)
    .then(readFails).then(ownerDies).then(restore).then(recover)
    .expect(s.phase == "suspended" and s.launches == 1 and safety).then(resumeTask)
    .expect(s.launches == 2 and safety)
  run interruptedChildIsSuspendedTest = init.then(ownerDies)
    .then(readSucceeds).expect(s.cause == "interrupted" and safety).then(recover)
    .expect(s.phase == "suspended" and safety)
}
