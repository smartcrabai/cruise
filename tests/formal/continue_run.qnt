// After a failure that may have changed something, the first request is not sent
// again: the same conversation continues. Covers one step whose models are all
// jcode. A failure, interrupt, timeout or runtime stop can happen at any time.
//
// Invariants
//   firstNeverResent    : after a write or command, the first request is not sent
//   readOnlyNeverWrites : a read-only step cannot write after continuing or switching
//   noRunAfterCancel    : after an interrupt, nothing is sent until a person resumes
//   noOverlapWithCommand: nothing is sent while an earlier command still runs,
//                         including one orphaned by a jcode runtime that exited
//   stopsWhenUnusable   : nothing is sent when the conversation cannot be used
//
// Not guaranteed: that the model heeds the request not to repeat finished work.
// It may do the same operation again inside the continuation (residual risk).
module base {
  const CONTINUE_AFTER_EFFECT: bool // continue after an effect (false = send the first request again: the old behaviour)
  const KEEP_MARK: bool // carry the mark across workflow retries, requeue and restart
  const STRICT_ALLOWLIST: bool // keep the list of reading-only tools narrow
  const REAP_BEFORE_SEND: bool // stop and confirm the previous attempt's commands before sending
  const STOP_IF_UNUSABLE: bool // stop when the conversation cannot be used (false = start a new one)
  const KEEP_PERMISSION: bool // apply the step's permission to the continuation too
  const CHECK_CANCEL: bool // send nothing automatically once an interrupt was seen
  const STOP_IF_UNTRACEABLE: bool // stop when the runtime exits before a command finished

  pure val MAX_ATTEMPTS = 4

  type Perm = ReadOnly | Full
  type Phase = Idle | Running | Failed | Done | Blocked | Cancelled

  var phase: Phase
  var stepPerm: Perm
  var attemptPerm: Perm
  var attempts: int
  var effect: bool          // a write or command happened in this conversation
  var marked: bool          // what Cruise remembers
  var cmdRunning: bool      // a process a tool started is still running
  var usable: bool          // the same conversation can be reattached
  var cancelled: bool       // interrupted and not yet resumed by a person
  var untraceable: bool     // the runtime exited before a command finished
  // Records of violations
  var resentFirst: bool
  var wroteReadOnly: bool
  var sentCancelled: bool
  var overlapped: bool
  var sentUnusable: bool

  action init = all {
    nondet p = Set(ReadOnly, Full).oneOf()
    all { stepPerm' = p, attemptPerm' = p },
    phase' = Idle, attempts' = 0, effect' = false, marked' = false,
    cmdRunning' = false, usable' = true, cancelled' = false, untraceable' = false,
    resentFirst' = false, wroteReadOnly' = false, sentCancelled' = false,
    overlapped' = false, sentUnusable' = false,
  }

  val nextPerm: Perm = if (KEEP_PERMISSION) stepPerm else Full
  val budgetLeft = attempts < MAX_ATTEMPTS
  val cancelOk = not(cancelled) or not(CHECK_CANCEL)
  // Once orphaned, stopping cannot be confirmed; assuming it worked overlaps.
  val commandsOk = not(cmdRunning) or not(REAP_BEFORE_SEND)
    or (untraceable and not(STOP_IF_UNTRACEABLE))
  val lostCommands = untraceable and STOP_IF_UNTRACEABLE

  // first = send the first request to a new conversation; not(first) = send only the continuation to the same one.
  action send(first: bool): bool = all {
    phase' = Running,
    attemptPerm' = nextPerm,
    attempts' = attempts + 1,
    resentFirst' = (resentFirst or (first and effect)),
    sentCancelled' = (sentCancelled or cancelled),
    overlapped' = (overlapped or cmdRunning),
    sentUnusable' = (sentUnusable or (effect and not(usable))),
    usable' = if (first) true else usable,
    stepPerm' = stepPerm, effect' = effect, marked' = marked,
    cmdRunning' = cmdRunning, cancelled' = cancelled, untraceable' = untraceable, wroteReadOnly' = wroteReadOnly,
  }

  action unchangedRecords = all {
    resentFirst' = resentFirst, sentCancelled' = sentCancelled,
    overlapped' = overlapped, sentUnusable' = sentUnusable,
  }

  action start = all { phase == Idle, send(true) }

  action useWriteTool = all {
    phase == Running,
    attemptPerm == Full,
    effect' = true,
    marked' = if (STRICT_ALLOWLIST) true else marked,
    cmdRunning' = true,
    wroteReadOnly' = (wroteReadOnly or (stepPerm == ReadOnly)),
    phase' = phase, stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts,
    usable' = usable, cancelled' = cancelled, untraceable' = untraceable, unchangedRecords,
  }

  action commandEnds = all {
    cmdRunning, cmdRunning' = false,
    phase' = phase, stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts,
    effect' = effect, marked' = marked, usable' = usable, cancelled' = cancelled, untraceable' = untraceable,
    wroteReadOnly' = wroteReadOnly, unchangedRecords,
  }

  action goTo(p: Phase): bool = all {
    phase' = p, stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts,
    effect' = effect, marked' = marked, cmdRunning' = cmdRunning, usable' = usable,
    cancelled' = cancelled, untraceable' = untraceable, wroteReadOnly' = wroteReadOnly, unchangedRecords,
  }

  action succeed = all { phase == Running, not(cmdRunning), goTo(Done) }
  // A provider failure or timeout. Commands can keep running (measured).
  action fails = all { phase == Running, goTo(Failed) }

  // The runtime is killed or crashes; a command it started is left running.
  action runtimeExits = all {
    phase == Running, cmdRunning,
    untraceable' = true,
    phase' = Failed, stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts,
    effect' = effect, marked' = marked, cmdRunning' = cmdRunning, usable' = usable,
    cancelled' = cancelled, wroteReadOnly' = wroteReadOnly, unchangedRecords,
  }

  // A crashed runtime, broken conversation or reboot can make the conversation unusable.
  action sessionLost = all {
    phase == Failed, usable' = false,
    phase' = phase, stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts,
    effect' = effect, marked' = marked, cmdRunning' = cmdRunning, cancelled' = cancelled, untraceable' = untraceable,
    wroteReadOnly' = wroteReadOnly, unchangedRecords,
  }

  // Stop the descendant processes and confirm none remain.
  action reap = all {
    REAP_BEFORE_SEND, phase == Failed or phase == Cancelled, not(untraceable), cmdRunning,
    commandEnds,
  }

  action cancel = all {
    phase == Running or phase == Failed,
    cancelled' = true, untraceable' = untraceable,
    phase' = Cancelled,
    stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts, effect' = effect,
    marked' = marked, cmdRunning' = cmdRunning, usable' = usable,
    wroteReadOnly' = wroteReadOnly, unchangedRecords,
  }

  action humanResume = all {
    phase == Cancelled,
    cancelled' = false, untraceable' = untraceable,
    phase' = Failed,
    stepPerm' = stepPerm, attemptPerm' = attemptPerm, attempts' = attempts, effect' = effect,
    marked' = marked, cmdRunning' = cmdRunning, usable' = usable,
    wroteReadOnly' = wroteReadOnly, unchangedRecords,
  }

  val mustContinue = marked and CONTINUE_AFTER_EFFECT

  action sendNext = all {
    phase == Failed or (phase == Cancelled and not(CHECK_CANCEL)),
    budgetLeft, cancelOk, commandsOk, not(lostCommands),
    any {
      all { not(mustContinue), send(true) },
      all { mustContinue, usable, send(false) },
      all { mustContinue, not(usable), not(STOP_IF_UNUSABLE), send(true) },
    },
  }

  // Workflow retry, requeue, resume after restart. Without the mark it starts over.
  action workflowRetry = all {
    phase == Failed, budgetLeft, cancelOk, commandsOk, not(lostCommands), not(KEEP_MARK), send(true),
  }

  action stop = all {
    phase == Failed,
    not(budgetLeft) or (mustContinue and not(usable)) or lostCommands,
    goTo(Blocked),
  }

  action step = any {
    start, useWriteTool, commandEnds, succeed, fails, sessionLost, runtimeExits, reap, cancel, humanResume,
    sendNext, workflowRetry, stop,
  }

  val firstNeverResent = not(resentFirst)
  val readOnlyNeverWrites = not(wroteReadOnly)
  val noRunAfterCancel = not(sentCancelled)
  val noOverlapWithCommand = not(overlapped)
  val stopsWhenUnusable = not(sentUnusable)
  val safety = firstNeverResent and readOnlyNeverWrites and noRunAfterCancel
    and noOverlapWithCommand and stopsWhenUnusable

  // Reachability: violations show a continuation is sent and a read-only failure still switches.
  val neverContinuesAfterEffect = not(effect and attempts >= 2 and phase == Running)
  val neverSwitchesWithoutEffect = not(not(effect) and attempts >= 2)
}

module planB {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module today {
  import base(CONTINUE_AFTER_EFFECT = false, KEEP_MARK = false, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = false, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module forgetsMark {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = false, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module looseAllowlist {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = false,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module noReap {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = false, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module fallsBackToResend {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = false, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module losesReadOnly {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = false, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = true).*
}
module ignoresCancel {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = false,
    STOP_IF_UNTRACEABLE = true).*
}
module ignoresRuntimeExit {
  import base(CONTINUE_AFTER_EFFECT = true, KEEP_MARK = true, STRICT_ALLOWLIST = true,
    REAP_BEFORE_SEND = true, STOP_IF_UNUSABLE = true, KEEP_PERMISSION = true, CHECK_CANCEL = true,
    STOP_IF_UNTRACEABLE = false).*
}
