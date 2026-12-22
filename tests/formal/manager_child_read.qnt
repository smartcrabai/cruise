// Bounded abstraction of the coordinator reading the saved sessions of the launched children
// of one Goal with two independent tasks. A state file can be unreadable or missing at any
// time, for a moment or for good, while the child runs, finishes, fails or loses its
// process. Each failed read is one step, so the child, the file and the owner can change
// between two reads. Atomic actions abstract the control and writer locks. Does not model
// the filesystem, why a read fails, the capacity, agents left behind by a dead process, a
// second Goal, or Git beyond which attempts the Goal branch contains.
// Production: session_read::Reads, manager_coordinator::{observe_child,
// inspect_goal_children, resume_task}, manager_coordinator::interruption::{block,
// block_unreadable, recover}.
// PROPOSED, not in production: everything reached by `retry` on a blocked Goal, that is
// `refusal`, `retry`, `lost` and `runnerSaved`, and a dispatch that needs neither the session
// of a superseded nor of an integrated attempt. MANAGER_LOST_CHILD.md lists the open choices.
// The existing retry of a readable failed or suspended child is unchanged and not modelled.
module manager_child_read {
  // `file`: "ok"; "unreadable", when something shows that the session is not gone (it is
  // damaged, access is denied, or the whole session storage is away); or "missing", when the
  // storage is there but the session or its state file is not. Production cannot tell a
  // deleted file from one that will come back, so a missing file can be restored here too,
  // even after a retry.
  // `phase` is the saved phase of the child. `owner` is the process that executes it: none,
  // this daemon ("here") or one that this daemon did not start ("elsewhere").
  // `failed` counts the failed reads of the current inspection.
  // `work` is what the worktree and branch of the attempt hold; both belong to it alone.
  // `result`: "none"; "pinned", a commit saved in the Goal; "moving", integration began and
  // its outcome was not saved; or "integrated".
  type Attempt = { state: str, file: str, phase: str, owner: str, failed: int, work: str,
    result: str }
  // `cause` and `child` say why the Goal is blocked and which attempt the reason names.
  // `runnerSaved`: the Goal itself names the process of the first attempts, as later versions
  // would save it; otherwise only the session names it. `tip` holds the attempts in the Goal
  // branch, `lost` those given up as gone, saved with the place of their worktree and branch
  // and shown to the owner.
  type State = { cause: str, child: str, paused: bool, at: str -> Attempt, runnerSaved: bool,
    tip: Set[str], lost: Set[str], launches: int, requests: int }
  var s: State
  var previous: State
  var event: str
  // The task a retry named, whether its owner confirmed that nothing runs it, and the answer.
  var asked: { task: str, confirmed: bool, answer: str }

  // Production reads five times; three keep the traces short.
  pure val MAX_READS = 3
  pure val TASKS = Set("A", "B")
  pure val IDS = Set("A1", "A2", "B1", "B2")
  pure def first(task: str): str = if (task == "A") "A1" else "B1"
  pure def second(task: str): str = if (task == "A") "A2" else "B2"
  pure def otherThan(task: str): str = if (task == "A") "B" else "A"
  pure def taskOf(id: str): str = if (Set("A1", "A2").contains(id)) "A" else "B"
  pure val absent: Attempt = { state: "absent", file: "ok", phase: "planned", owner: "none",
    failed: 0, work: "none", result: "none" }
  pure val running: Attempt = { ...absent, state: "launched", phase: "running", owner: "here" }
  pure def initial(runnerSaved: bool): State = { cause: "none", child: "", paused: false,
    at: IDS.mapBy(id => if (Set("A1", "B1").contains(id)) running else absent),
    runnerSaved: runnerSaved, tip: Set(), lost: Set(), launches: 2, requests: 2 }
  pure val nothingAsked = { task: "", confirmed: false, answer: "" }

  pure def superseded(st: State, id: str): bool =
    id == first(taskOf(id)) and st.at.get(second(taskOf(id))).state != "absent"
  pure def latest(st: State, task: str): str =
    if (st.at.get(second(task)).state == "absent") first(task) else second(task)
  // The children an inspection reads: launched, neither superseded nor integrated.
  pure def current(st: State, id: str): bool = and { st.at.get(id).state == "launched",
    not(superseded(st, id)), st.at.get(id).result != "integrated" }
  pure def allReadable(st: State): bool =
    IDS.forall(id => current(st, id) implies st.at.get(id).file == "ok")
  pure def save(st: State, id: str, a: Attempt): State = { ...st, at: st.at.set(id, a) }
  pure val CHILD_CAUSES = Set("unreadable", "interrupted")

  action start(runnerSaved: bool): bool = all { s' = initial(runnerSaved),
    previous' = initial(runnerSaved), event' = "init", asked' = nothingAsked }
  pure def attemptOk(a: Attempt): bool = all {
    a.state == "launched" implies a.phase != "planned",
    a.state != "launched" implies a == { ...absent, state: a.state },
    a.owner != "none" implies a.phase == "running",
    a.result != "none" implies a.phase == "completed" and a.work == "committed",
    0 <= a.failed, a.failed < MAX_READS }
  pure def oldOk(old: Attempt, runnerSaved: bool): bool = all {
    Set("none", "pinned").contains(old.result),
    old.owner == "none" or (old.owner == "elsewhere" and not(runnerSaved)) }
  pure def wellFormed(st: State): bool = all {
    IDS.forall(id => attemptOk(st.at.get(id))),
    IDS.forall(id => val result = st.at.get(id).result
      and { result == "integrated" implies st.tip.contains(id),
        st.tip.contains(id) implies Set("moving", "integrated").contains(result) }),
    TASKS.forall(task => st.at.get(first(task)).state == "launched"),
    IDS.forall(id => superseded(st, id) implies oldOk(st.at.get(id), st.runnerSaved)),
    st.lost == IDS.filter(id => superseded(st, id)),
    st.child != "" iff CHILD_CAUSES.contains(st.cause),
    st.child != "" implies current(st, st.child),
    st.launches + IDS.filter(id => st.at.get(id).state == "reserved").size() == st.requests }
  // Turns any values into those of a well-formed attempt, and leaves a well-formed one as it
  // is, so `startAnywhere` can produce every well-formed state.
  pure def pick(state: str, values: (str, str, str, str, str, int)): Attempt =
    if (state != "launched") { ...absent, state: state } else {
      val phase = values._2
      val result = if (phase == "completed") values._5 else "none"
      { state: state, file: values._1, phase: phase,
        owner: if (phase == "running") values._3 else "none",
        work: if (result == "none") values._4 else "committed", result: result,
        failed: values._6 } }
  pure def pickOld(old: Attempt, replaced: bool, runnerSaved: bool): Attempt =
    if (not(replaced)) old
    else { ...old, result: if (old.result == "none") "none" else "pinned",
      owner: if (runnerSaved or old.owner == "none") "none" else "elsewhere" }
  pure val VALUES = tuples(Set("ok", "unreadable", "missing"),
    Set("running", "completed", "failed", "suspended"), Set("none", "here", "elsewhere"),
    Set("none", "changed", "committed"), Set("none", "pinned", "moving", "integrated"),
    0.to(MAX_READS - 1))
  // Every well-formed state, reachable or not. `safety` contains `wellFormed`, so checking one
  // step from here covers traces of any length. Random traces from `start` rarely get as far
  // as a retry.
  action startAnywhere = {
    nondet a1 = VALUES.oneOf()
    nondet b1 = VALUES.oneOf()
    nondet a2 = VALUES.oneOf()
    nondet b2 = VALUES.oneOf()
    nondet stateA = Set("absent", "reserved", "launched").oneOf()
    nondet stateB = Set("absent", "reserved", "launched").oneOf()
    nondet moved = IDS.powerset().oneOf()
    nondet cause = Set("none", "unreadable", "interrupted", "other").oneOf()
    nondet child = IDS.oneOf()
    nondet runnerSaved = Set(true, false).oneOf()
    nondet paused = Set(true, false).oneOf()
    val at = IDS.mapBy(id =>
      if (id == "A1") pickOld(pick("launched", a1), stateA != "absent", runnerSaved)
      else if (id == "B1") pickOld(pick("launched", b1), stateB != "absent", runnerSaved)
      else if (id == "A2") pick(stateA, a2) else pick(stateB, b2))
    val some: State = { ...initial(runnerSaved), at: at, cause: cause, paused: paused,
      child: if (CHILD_CAUSES.contains(cause)) child else "",
      tip: IDS.filter(id => at.get(id).result == "integrated"
        or (at.get(id).result == "moving" and moved.contains(id))),
      lost: TASKS.filter(task => at.get(second(task)).state != "absent").map(task => first(task)),
      requests: 2 + IDS.filter(id => at.get(id).state == "reserved").size() }
    all { wellFormed(some), s' = some, previous' = some, event' = "init",
      asked' = nothingAsked } }
  action init = any { start(true), start(false), startAnywhere }
  action record(n: State, e: str): bool = all { previous' = s, s' = n, event' = e,
    asked' = nothingAsked }
  val active = s.cause == "none" and not(s.paused)

  // Outside Manager's control, also while the Goal is blocked, and for superseded attempts.
  action hide(id: str, how: str): bool = all { s.at.get(id).state == "launched",
    s.at.get(id).file == "ok", record(s.save(id, { ...s.at.get(id), file: how }), "hide") }
  action restore(id: str): bool = all { s.at.get(id).file != "ok",
    record(s.save(id, { ...s.at.get(id), file: "ok" }), "restore") }
  action childWorks(id: str, work: str): bool = all { s.at.get(id).owner != "none",
    s.at.get(id).work != "committed",
    record(s.save(id, { ...s.at.get(id), work: work }), "childWorks") }
  action childEnds(id: str, phase: str): bool = all { s.at.get(id).owner != "none",
    record(s.save(id, { ...s.at.get(id), phase: phase, owner: "none" }), "childEnds") }
  action ownerDies(id: str): bool = all { s.at.get(id).owner != "none",
    record(s.save(id, { ...s.at.get(id), owner: "none" }), "ownerDies") }
  // Another daemon took over while the process that runs the child lives on.
  action ownerDetaches(id: str): bool = all { s.at.get(id).owner == "here",
    record(s.save(id, { ...s.at.get(id), owner: "elsewhere" }), "ownerDetaches") }

  // One inspection: a readable child is left alone, finalized, integrated or found interrupted.
  action readSucceeds(id: str): bool = {
    val a = { ...s.at.get(id), failed: 0 }
    all { active, current(s, id), a.file == "ok",
      if (a.owner == "none" and a.phase == "completed")
        if (a.result == "none")
          record(s.save(id, { ...a, result: "pinned", work: "committed" }), "finalize")
        else record({ ...s.save(id, { ...a, result: "integrated" }),
          tip: s.tip.union(Set(id)) }, "integrate")
      else if (a.owner == "none" and a.phase == "running")
        record({ ...s.save(id, a), cause: "interrupted", child: id }, "interrupt")
      else record(s.save(id, a), "observe") } }
  // The daemon died after it saved that integration began, before or after the Goal branch
  // moved. With a readable session, the next inspection completes it.
  action integrationStops(id: str, moved: bool): bool = all { active, current(s, id),
    s.at.get(id).file == "ok", s.at.get(id).result == "pinned",
    record({ ...s.save(id, { ...s.at.get(id), result: "moving" }),
      tip: if (moved) s.tip.union(Set(id)) else s.tip }, "integrationStops") }
  action readFails(id: str): bool = {
    val a = s.at.get(id)
    all { active, current(s, id), a.file != "ok",
      if (a.failed + 1 < MAX_READS)
        record(s.save(id, { ...a, failed: a.failed + 1 }), "readAgain")
      else record({ ...s.save(id, { ...a, failed: 0 }), cause: "unreadable", child: id },
        "blockUnread") } }
  // Any block that has nothing to do with a child, which neither command below may leave.
  action otherProblem = all { active, record({ ...s, cause: "other" }, "otherProblem") }

  action pause = all { not(s.paused), record({ ...s, paused: true }, "pause") }
  action unpause = all { s.paused, not(CHILD_CAUSES.contains(s.cause)),
    record({ ...s, paused: false }, "unpause") }

  // `cruise manager resume GOAL`. An unreadable child may still run or have finished; it is
  // left as it is. Only a child whose process is gone without a result is suspended. It reads
  // every current child, so a second one that cannot be read keeps the Goal blocked.
  // `manager_corrections.qnt` covers an interruption whose owner turns out to be alive.
  action recover = all { CHILD_CAUSES.contains(s.cause), allReadable(s),
    record({ ...s, cause: "none", child: "", paused: false,
      at: IDS.mapBy(id => {
        val a = s.at.get(id)
        if (current(s, id) and a.phase == "running" and a.owner == "none")
          { ...a, phase: "suspended" }
        else a }) }, "recover") }
  action rejectRecovery = all { CHILD_CAUSES.contains(s.cause), not(allReadable(s)),
    record(s, "rejectRecovery") }
  // `cruise manager resume GOAL TASK`: continues the same attempt.
  action resumeTask(id: str): bool = {
    val a = s.at.get(id)
    all { active, current(s, id), a.file == "ok", a.owner == "none", a.result == "none",
      Set("failed", "suspended").contains(a.phase),
      record({ ...s.save(id, { ...a, phase: "running", owner: "here" }),
        launches: s.launches + 1, requests: s.requests + 1 }, "launch") } }

  // What can be known about the process of an attempt whose session is missing.
  pure def runner(st: State, id: str): str = {
    val a = st.at.get(id)
    if (a.owner == "here") "alive"
    else if (st.runnerSaved or id == second(taskOf(id)))
      if (a.owner == "elsewhere") "alive" else "none"
    else "unknown" }
  // Why `cruise manager retry GOAL TASK` changes nothing; "" if it redoes the task. It judges
  // the task that was named, not the one in the reason of the block.
  pure def refusal(st: State, task: str, confirmed: bool): str = {
    val id = latest(st, task)
    val a = st.at.get(id)
    if (not(TASKS.contains(task))) "no such task"
    else if (not(CHILD_CAUSES.contains(st.cause))) "not blocked for a child"
    else if (a.result == "integrated") "already integrated"
    else if (a.state == "reserved") "already being redone"
    else if (a.file == "ok") "still readable"
    else if (a.file == "unreadable") "not gone"
    else if (a.result == "moving") "integration unclear"
    else if (runner(st, id) == "alive") "still running"
    else if (runner(st, id) == "unknown" and not(confirmed)) "runner unknown"
    else "" }
  // It saves a new attempt and starts nothing. The Goal continues unless the block names
  // another child or another child cannot be read; then it stays blocked for that one.
  action retry(task: str, confirmed: bool): bool = {
    val answer = refusal(s, task, confirmed)
    val old = latest(s, task)
    val redone = { ...s.save(second(task), { ...absent, state: "reserved" }),
      lost: s.lost.union(Set(old)), requests: s.requests + 1 }
    val after = if (s.child != old) redone
      else if (allReadable(redone)) { ...redone, cause: "none", child: "" }
      else { ...redone, cause: "unreadable", child: latest(redone, otherThan(task)) }
    all {
      // The model stops at two attempts of a task; production does not.
      answer == "" implies old == first(task),
      previous' = s, s' = if (answer == "") after else s,
      event' = if (answer == "") "retry" else "rejectRetry",
      asked' = { task: task, confirmed: confirmed, answer: answer } } }
  // The coordinator starts a saved attempt in a new worktree from the current Goal branch.
  // Two can wait at once. Gone sessions of superseded or integrated attempts do not stop it.
  action dispatch(id: str): bool = all { active, s.at.get(id).state == "reserved",
    allReadable(s), record({ ...s.save(id, running), launches: s.launches + 1 }, "dispatch") }

  action idle = record(s, "idle")
  action step = {
    nondet id = IDS.oneOf()
    nondet task = Set("A", "B", "unknown").oneOf()
    nondet flag = Set(true, false).oneOf()
    any { hide(id, if (flag) "missing" else "unreadable"), restore(id),
      childWorks(id, if (flag) "changed" else "committed"),
      childEnds(id, if (flag) "completed" else "failed"), ownerDies(id), ownerDetaches(id),
      readSucceeds(id), integrationStops(id, flag), readFails(id), pause, unpause,
      // Drawn less often, because hardly anything can follow it.
      all { id == "A1", flag, otherProblem }, recover, rejectRecovery,
      resumeTask(id), retry(task, flag), dispatch(id), idle } }

  val oneFailedReadDoesNotBlock = event == "blockUnread" implies
    previous.at.get(s.child).file != "ok" and previous.at.get(s.child).failed == MAX_READS - 1
  // Nothing but an explicit resume or retry starts a child, and each starts one at most once.
  val launchedOnlyOnRequest = all {
    s.requests != previous.requests implies Set("launch", "retry").contains(event),
    s.launches != previous.launches implies Set("launch", "dispatch").contains(event),
    IDS.forall(id => s.at.get(id).owner != previous.at.get(id).owner implies
      s.at.get(id).owner != "here" or previous.at.get(id).owner == "none") }
  val recoveryReattaches = event == "recover" implies all { allReadable(previous),
    s == { ...previous, cause: "none", child: "", paused: false, at: s.at },
    IDS.forall(id => s.at.get(id) != previous.at.get(id) implies all {
      previous.at.get(id).phase == "running", previous.at.get(id).owner == "none",
      s.at.get(id) == { ...previous.at.get(id), phase: "suspended" } }) }
  // A result saved while the Goal was blocked is neither overwritten nor run again.
  val resultIsKept = IDS.forall(id =>
    previous.at.get(id).phase == "completed" implies s.at.get(id).phase == "completed")
  val blockedUntilRecovered = all {
    (previous.cause != "none" and not(Set("recover", "retry").contains(event))) implies
      s.cause == previous.cause and s.child == previous.child,
    previous.cause != "none" implies s.tip == previous.tip and s.launches == previous.launches }
  val rejectionChangesNothing =
    Set("rejectRecovery", "rejectRetry").contains(event) implies s == previous

  // A retry is accepted only for a child of this block that is missing, that no known process
  // executes, and whose result cannot be in the Goal branch.
  val retriedOnlyWhenGone = event == "retry" implies {
    val old = latest(previous, asked.task)
    all { CHILD_CAUSES.contains(previous.cause), previous.at.get(old).file == "missing",
      not(previous.tip.contains(old)),
      Set("none", "pinned").contains(previous.at.get(old).result),
      previous.at.get(old).owner != "here",
      previous.runnerSaved implies previous.at.get(old).owner == "none",
      not(previous.runnerSaved) implies asked.confirmed } }
  // The old attempt, every other task, the Goal branch and a pause stay exactly as they were.
  val retryTouchesOnlyItsTask = event == "retry" implies all {
    IDS.forall(id => id != second(asked.task) implies s.at.get(id) == previous.at.get(id)),
    previous.at.get(second(asked.task)) == absent,
    s.tip == previous.tip, s.paused == previous.paused, s.launches == previous.launches,
    s.lost == previous.lost.union(Set(first(asked.task))) }
  // The block passes to the other child; it is never dropped while that one cannot be read.
  val otherLostChildStaysBlocked = event == "retry" implies all {
    s.cause == "none" implies allReadable(s), s.child != "" implies current(s, s.child) }
  val nothingIntegratedTwice = all { previous.tip.subseteq(s.tip),
    TASKS.forall(task => not(Set(first(task), second(task)).subseteq(s.tip))) }
  // Even if a missing session comes back, or an unknown process still runs it.
  val supersededIsInert = IDS.forall(id => superseded(previous, id) implies all {
    s.at.get(id).result == previous.at.get(id).result, not(s.tip.contains(id)),
    s.at.get(id).owner == previous.at.get(id).owner or s.at.get(id).owner == "none" })
  val neverTwoKnownRuns = TASKS.forall(task =>
    (superseded(s, first(task)) and s.at.get(first(task)).owner != "none") implies
      s.at.get(first(task)).owner == "elsewhere" and not(s.runnerSaved))
  // Only the child itself or its finalization changes its files, and they never disappear.
  val nothingIsDestroyed = IDS.forall(id => all {
    previous.at.get(id).work != "none" implies s.at.get(id).work != "none",
    previous.at.get(id).work == "committed" implies s.at.get(id).work == "committed",
    s.at.get(id).work != previous.at.get(id).work implies
      Set("childWorks", "finalize").contains(event) })
  val ownerIsToldWhatIsKept = all { previous.lost.subseteq(s.lost),
    TASKS.forall(task => superseded(s, first(task)) implies s.lost.contains(first(task))) }
  // A block for a child can be left by one of the two commands, unless the file is not gone,
  // the process still lives, or an integration has to be reviewed by hand.
  val noDeadEnd = CHILD_CAUSES.contains(s.cause) implies or { allReadable(s),
    TASKS.exists(task => refusal(s, task, true) == ""),
    TASKS.exists(task => {
      val id = latest(s, task)
      current(s, id) and or { s.at.get(id).file == "unreadable", runner(s, id) == "alive",
        s.at.get(id).file == "missing" and s.at.get(id).result == "moving" } }) }
  val safety = all { oneFailedReadDoesNotBlock, launchedOnlyOnRequest, recoveryReattaches,
    resultIsKept, blockedUntilRecovered, rejectionChangesNothing, retriedOnlyWhenGone,
    retryTouchesOnlyItsTask, otherLostChildStaysBlocked, nothingIntegratedTwice,
    supersededIsInert, neverTwoKnownRuns, nothingIsDestroyed, ownerIsToldWhatIsKept, noDeadEnd,
    wellFormed(s) }

  // The reads that block the Goal for a child whose file is not "ok".
  action blockFor(id: str): bool = readFails(id).then(readFails(id)).then(readFails(id))
  action loseAndBlock(id: str): bool = hide(id, "missing").then(blockFor(id))

  run transientFailureDoesNotBlockTest = start(true).then(hide("A1", "missing"))
    .then(readFails("A1")).then(readFails("A1")).then(restore("A1")).then(readSucceeds("A1"))
    .expect(active and s.at.get("A1").failed == 0 and s.launches == 2 and safety)
  run lastingFailureBlocksTest = start(true).then(hide("A1", "unreadable"))
    .then(blockFor("A1"))
    .expect(s.cause == "unreadable" and s.at.get("A1").owner == "here" and safety)
  run runningChildIsReattachedTest = start(true).then(loseAndBlock("A1")).then(restore("A1"))
    .then(recover).then(readSucceeds("A1")).then(childEnds("A1", "completed"))
    .then(readSucceeds("A1")).then(readSucceeds("A1"))
    .expect(s.tip == Set("A1") and s.launches == 2 and safety)
  run resultOfABlockedGoalIsIntegratedTest = start(true).then(loseAndBlock("A1"))
    .then(childEnds("A1", "completed")).then(restore("A1")).then(recover)
    .then(readSucceeds("A1")).then(readSucceeds("A1"))
    .expect(s.tip == Set("A1") and s.launches == 2 and safety)
  run reattachedChildIsNotLaunchedTest = start(true).then(loseAndBlock("A1"))
    .then(restore("A1")).then(recover).then(resumeTask("A1")).fail()
  run goneSessionStaysBlockedTest = start(true).then(loseAndBlock("A1")).then(rejectRecovery)
    .expect(s.cause == "unreadable" and safety)
  run goneSessionIsNotRecoveredTest = start(true).then(loseAndBlock("A1")).then(recover).fail()
  run deadChildNeedsAnExplicitResumeTest = start(true).then(loseAndBlock("A1"))
    .then(ownerDies("A1")).then(restore("A1")).then(recover)
    .expect(s.at.get("A1").phase == "suspended" and s.launches == 2 and safety)
    .then(resumeTask("A1")).expect(s.launches == 3 and safety)
  run interruptedChildIsSuspendedTest = start(true).then(ownerDies("A1"))
    .then(readSucceeds("A1")).expect(s.cause == "interrupted" and safety).then(recover)
    .expect(s.at.get("A1").phase == "suspended" and safety)

  // `startAnywhere` leaves out no well-formed attempt, replaced or not.
  run startAnywhereIsCompleteTest = init.expect(VALUES.forall(v => {
    val a: Attempt = { state: "launched", file: v._1, phase: v._2, owner: v._3, work: v._4,
      result: v._5, failed: v._6 }
    all { attemptOk(a) implies pick("launched", v) == a,
      Set(true, false).forall(saved => oldOk(a, saved) implies pickOld(a, true, saved) == a) } }))

  // Redoing a task whose child session is gone.
  run goneChildIsRedoneTest = start(true).then(childWorks("A1", "changed"))
    .then(ownerDies("A1")).then(loseAndBlock("A1")).then(retry("A", false))
    .expect(active and s.launches == 2 and s.lost == Set("A1") and safety)
    .then(dispatch("A2")).then(childEnds("A2", "completed")).then(readSucceeds("A2"))
    .then(readSucceeds("A2"))
    .expect(s.tip == Set("A2") and s.launches == 3 and s.at.get("A1").work == "changed"
      and s.at.get("B1") == running and safety)
  run finishedButLostCommitIsKeptTest = start(true).then(childEnds("A1", "completed"))
    .then(readSucceeds("A1")).then(loseAndBlock("A1")).then(retry("A", false))
    .expect(active and s.at.get("A1").work == "committed" and s.at.get("A1").result == "pinned"
      and s.tip == Set() and safety)
  run integratedSiblingIsNotRedoneTest = start(true).then(childEnds("B1", "completed"))
    .then(readSucceeds("B1")).then(readSucceeds("B1")).then(ownerDies("A1"))
    .then(loseAndBlock("A1")).then(retry("B", true))
    .expect(asked.answer == "already integrated" and safety).then(retry("A", false))
    .then(hide("B1", "missing")).then(dispatch("A2"))
    .expect(s.tip == Set("B1") and s.launches == 3 and safety)
  run readableChildIsNotRedoneTest = start(true).then(ownerDies("A1"))
    .then(loseAndBlock("A1")).then(restore("A1")).then(retry("A", true))
    .expect(asked.answer == "still readable" and safety).then(recover).expect(active)
  run unreadableChildIsNotRedoneTest = start(true).then(ownerDies("A1"))
    .then(hide("A1", "unreadable")).then(blockFor("A1")).then(retry("A", true))
    .expect(asked.answer == "not gone" and safety)
  run livingOwnerIsNotRedoneTest = start(true).then(loseAndBlock("A1")).then(retry("A", true))
    .expect(asked.answer == "still running" and safety).then(ownerDetaches("A1"))
    .then(retry("A", true)).expect(asked.answer == "still running" and safety)
    .then(ownerDies("A1")).then(retry("A", false)).expect(active and safety)
  run unknownRunnerNeedsConfirmationTest = start(false).then(ownerDies("A1"))
    .then(loseAndBlock("A1")).then(retry("A", false))
    .expect(asked.answer == "runner unknown" and safety).then(retry("A", true))
    .expect(active and safety)
  run wrongTaskIsNotRedoneTest = start(true).then(ownerDies("A1")).then(loseAndBlock("A1"))
    .then(retry("B", true)).expect(asked.answer == "still readable" and safety)
    .then(retry("unknown", true)).expect(asked.answer == "no such task" and safety)
  run otherBlockIsNotLeftTest = start(true).then(ownerDies("A1")).then(otherProblem)
    .then(hide("A1", "missing")).then(retry("A", true))
    .expect(asked.answer == "not blocked for a child" and safety)
  run unclearIntegrationIsNotRedoneTest = start(true).then(childEnds("A1", "completed"))
    .then(readSucceeds("A1")).then(integrationStops("A1", true)).then(loseAndBlock("A1"))
    .then(retry("A", true)).expect(asked.answer == "integration unclear" and safety)
    .then(restore("A1")).then(recover).then(readSucceeds("A1"))
    .expect(s.tip == Set("A1") and s.lost == Set() and safety)
  run secondRetryIsRefusedTest = start(true).then(ownerDies("A1")).then(ownerDies("B1"))
    .then(hide("B1", "missing")).then(loseAndBlock("A1")).then(retry("A", false))
    .then(retry("A", true)).expect(asked.answer == "already being redone" and safety)
  // Each lost child takes its own retry, in either order; nothing starts before the last one.
  run twoGoneChildrenAreRedoneOneByOneTest = start(true).then(ownerDies("A1"))
    .then(ownerDies("B1")).then(hide("B1", "missing")).then(loseAndBlock("A1"))
    .then(retry("A", false))
    .expect(s.cause == "unreadable" and s.child == "B1" and s.launches == 2 and safety)
    .then(retry("B", false)).expect(active and s.lost == Set("A1", "B1") and safety)
    .then(dispatch("A2")).then(dispatch("B2")).expect(s.launches == 4 and safety)
  run theUnnamedGoneChildCanGoFirstTest = start(true).then(ownerDies("A1"))
    .then(ownerDies("B1")).then(hide("B1", "missing")).then(loseAndBlock("A1"))
    .then(retry("B", false)).expect(s.child == "A1" and s.lost == Set("B1") and safety)
    .then(retry("A", false)).expect(active and safety)
  run nothingStartsWhileAnotherIsLostTest = start(true).then(ownerDies("A1"))
    .then(hide("B1", "missing")).then(loseAndBlock("A1")).then(retry("A", false))
    .then(dispatch("A2")).fail()
  run otherUnreadableChildIsReattachedTest = start(true).then(ownerDies("A1"))
    .then(hide("B1", "unreadable")).then(loseAndBlock("A1")).then(retry("A", false))
    .expect(s.child == "B1" and safety).then(restore("B1")).then(recover).then(dispatch("A2"))
    .expect(s.launches == 3 and s.at.get("B1") == running and safety)
  run pausedGoalStaysPausedTest = start(true).then(ownerDies("A1")).then(loseAndBlock("A1"))
    .then(pause).then(retry("A", false)).expect(s.paused and s.cause == "none" and safety)
    .then(unpause).then(dispatch("A2")).expect(s.launches == 3 and safety)
  run sessionThatComesBackIsIgnoredTest = start(true).then(childEnds("A1", "completed"))
    .then(loseAndBlock("A1")).then(retry("A", false)).then(dispatch("A2")).then(restore("A1"))
    .then(readSucceeds("A1")).fail()
  run oldSessionDoesNotStopTheNewAttemptTest = start(true).then(childEnds("A1", "completed"))
    .then(loseAndBlock("A1")).then(retry("A", false)).then(restore("A1")).then(dispatch("A2"))
    .then(childEnds("A2", "completed")).then(readSucceeds("A2")).then(readSucceeds("A2"))
    .expect(s.tip == Set("A2") and safety)
}
