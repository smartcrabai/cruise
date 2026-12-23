module model {
  // Candidate IDs stand for distinct, normalized backend/model identities.
  // Scope: Devin and the typed replay path for chains containing Devin or a
  // command. The Jcode-only classified retry path is unchanged.
  pure val ids = Set(0, 1, 2, 3)
  pure val cooldownMs = 1800000
  pure val devinError = "Reached free model rate limit"
  pure val jcodeError = "HTTP 429 Too Many Requests"
  pure val launchError = "backend did not start"

  pure def backend(id: int): str =
    if (id < 2) "devin" else if (id == 2) "jcode" else "command"

  pure def modelName(id: int): str =
    if (id == 0) "devin/main" else if (id == 1) "devin/spare"
    else if (id == 2) "jcode/spare" else "command/spare"

  // Distinguish numeric zero from nonzero, missing, and nonnumeric JSON.
  type Stats = { toolCalls: str, filesChanged: str, commandsRun: str }
  type Frame = { kind: str, method: str, updateKind: str, stats: Stats }
  type Hint = { unit: str, amount: int }
  type Turn = {
    frames: List[Frame], bridgeSame: bool, costSame: bool, cancelled: bool, hint: Hint
  }
  type Evidence = { turn: Turn, fresh: bool, tree: str, cleanup: str, executed: bool }

  pure val zero = { toolCalls: "zero", filesChanged: "zero", commandsRun: "zero" }
  pure val missing = { toolCalls: "missing", filesChanged: "missing", commandsRun: "missing" }

  pure def update(kind: str): Frame =
    { kind: "notification", method: "session/update", updateKind: kind, stats: missing }

  pure def notification(method: str): Frame =
    { kind: "notification", method: method, updateKind: "", stats: missing }

  pure def stopped(stats: Stats): Frame =
    { ...notification("_cognition.ai/agent_stopped"), stats: stats }

  pure def allowed(f: Frame): bool =
    f.kind == "notification" and
      (if (f.method == "session/update")
        Set("session_info_update", "usage_update", "config_option_update",
          "available_commands_update").contains(f.updateKind)
      else
        Set("_cognition.ai/connection_retry", "_cognition.ai/turn_stats",
          "_cognition.ai/output", "_cognition.ai/mcp/serversChanged",
          "_cognition.ai/agent_stopped").contains(f.method))

  pure def reports(t: Turn): Set[Frame] =
    t.frames.indices().map(i => t.frames[i]).filter(f =>
      f.kind == "notification" and f.method == "_cognition.ai/agent_stopped")

  pure def zeroReport(t: Turn): bool =
    reports(t).size() > 0 and reports(t).forall(f => f.stats == zero)

  pure def activity(t: Turn): bool =
    t.frames.indices().exists(i => not(allowed(t.frames[i]))) or
      reports(t).exists(f => f.stats.toolCalls == "nonzero" or
        f.stats.filesChanged == "nonzero" or f.stats.commandsRun == "nonzero") or
      not(t.bridgeSame) or not(t.costSame)

  pure def settledQuiet(e: Evidence): bool =
    e.fresh and not(e.turn.cancelled) and not(activity(e.turn)) and
      e.tree == "same" and e.cleanup == "reaped"

  pure def proven(e: Evidence): bool = settledQuiet(e) and zeroReport(e.turn)

  // Tokens abstract lexing of the provider text. Use the actual positive
  // duration for this decision, not the generic 60-second Retry-After clamp.
  pure def resetDelay(h: Hint): int =
    if (h.amount <= 0) 0
    else if (h.unit == "seconds" or h.unit == "Retry-After") h.amount * 1000
    else if (h.unit == "minutes") h.amount * 60000
    else if (h.unit == "hours") h.amount * 3600000
    else if (h.unit == "Retry-After-Ms") h.amount
    else 0

  pure val noHint = { unit: "absent", amount: 0 }
  pure val oneSecond = { unit: "seconds", amount: 1 }
  pure val twoMinutes = { unit: "minutes", amount: 2 }
  pure val twoHours = { unit: "hours", amount: 2 }
  pure val headerSeconds = { unit: "Retry-After", amount: 1 }
  pure val headerMillis = { unit: "Retry-After-Ms", amount: 1000 }
  pure val longHeader = { unit: "Retry-After", amount: 7200 }

  pure val observedFrames = [
    update("session_info_update"), update("session_info_update"), update("session_info_update"),
    notification("_cognition.ai/connection_retry"), notification("_cognition.ai/connection_retry"),
    notification("_cognition.ai/connection_retry"), notification("_cognition.ai/turn_stats"),
    stopped(zero),
  ]
  pure val otherAllowedFrames = [
    update("usage_update"), update("config_option_update"), update("available_commands_update"),
    notification("_cognition.ai/output"), notification("_cognition.ai/mcp/serversChanged"),
    stopped(zero), stopped(zero),
  ]

  pure def turn(frames: List[Frame], hint: Hint): Turn =
    { frames: frames, bridgeSame: true, costSame: true, cancelled: false, hint: hint }

  pure val observed = turn(observedFrames, { unit: "seconds", amount: 36 })
  pure val shortTurn = turn(observedFrames, oneSecond)
  pure val quietNoReport = turn([update("usage_update")], oneSecond)
  pure val noEvidence: Evidence = {
    turn: turn([], noHint), fresh: false, tree: "", cleanup: "", executed: false
  }

  type Request = {
    chain: List[int], policy: bool, explicitBackends: bool, fallback: bool, optIn: bool,
    maxRetries: int, maxDelayMs: int, resumeSdk: str, window: Set[int], unusable: Set[int]
  }
  type Entry = { model: str, reason: str, remainingMs: int }
  // Structured content on the existing on_notice path to run.log, CLI and WebUI.
  type Notice = {
    kind: str, source: str, destination: str, reason: str, resetMs: int,
    coolMs: int, waitMs: int, error: str, candidates: Set[Entry]
  }
  type Visit = { pos: int, at: int, attached: bool, snapshot: str }
  type Hop = {
    kind: str, fromPos: int, toPos: int, firstNext: int, at: int, due: int,
    evidence: Evidence
  }
  type Hit = { model: int, at: int, eligible: bool }
  type State = {
    req: Request, phase: str, pos: int, now: int, generation: int,
    deadlines: int -> int, hits: Set[Hit], failedLaunch: Set[int],
    visits: List[Visit], hops: List[Hop], used: int, wakeAt: int,
    capture: str, pending: Turn, uncertainRefusal: bool, replayBlocked: bool,
    lastError: str, notice: Notice
  }
  var s: State
  var diagram: { state: str, via: str }

  pure val noNotice: Notice = {
    kind: "", source: "", destination: "", reason: "", resetMs: 0,
    coolMs: 0, waitMs: 0, error: "", candidates: Set()
  }
  pure val mixed: Request = {
    chain: [0, 2], policy: true, explicitBackends: true, fallback: true, optIn: false,
    maxRetries: 1, maxDelayMs: 300000, resumeSdk: "", window: Set(), unusable: Set()
  }
  pure val solo = { ...mixed, chain: [0], explicitBackends: false }
  pure val scalar = { ...solo, policy: false, fallback: false }
  pure val opted = { ...mixed, optIn: true }

  // Explicit candidates remain available for the startup skip even when
  // switching after failure is disabled. Inputs are already deduplicated.
  pure def effectiveRequest(r: Request): Request =
    if (not(r.explicitBackends) and (not(r.policy) or not(r.fallback)))
      { ...r, chain: [r.chain[0]] }
    else r

  pure def initial(r: Request, at: int, generation: int, deadlines: int -> int,
                   hits: Set[Hit]): State =
    { req: effectiveRequest(r), phase: "Selecting model", pos: 0, now: at,
      generation: generation, deadlines: deadlines, hits: hits, failedLaunch: Set(),
      visits: [], hops: [], used: 0, wakeAt: 0, capture: "not taken", pending: noEvidence.turn,
      uncertainRefusal: false, replayBlocked: false, lastError: "", notice: noNotice }

  pure def current(st: State): int = st.req.chain[st.pos]

  pure def node(st: State): str =
    if (st.phase == "Ready") {
      val id = current(st)
      if (id == 0) "Devin primary selected" else if (id == 1) "Devin spare selected"
      else if (id == 2) "Jcode selected" else "Command selected"
    } else if (st.phase == "Running") {
      val sdk = backend(current(st))
      if (sdk == "devin") "Running Devin" else if (sdk == "jcode") "Running Jcode"
      else "Running command"
    } else st.phase

  action enter(after: State, via: str): bool = all {
    s' = after,
    diagram' = { state: node(after), via: via },
  }

  action start(r: Request, cooling: Set[int]): bool =
    enter(initial(r, 0, 0, ids.mapBy(id => if (cooling.contains(id)) cooldownMs else 0),
      Set()), "new request")

  pure def remaining(st: State, id: int): int =
    if (st.deadlines.get(id) > st.now) st.deadlines.get(id) - st.now else 0

  pure def unavailable(st: State, pos: int): str = {
    val id = st.req.chain[pos]
    if (st.req.window.contains(id)) "time window"
    else if (st.req.unusable.contains(id) or st.failedLaunch.contains(id)) "unusable"
    // from_candidates does not cool-gate an ordinary scalar without policy.
    else if ((pos > 0 or st.req.policy or st.req.explicitBackends) and remaining(st, id) > 0)
      "cooldown"
    else ""
  }

  pure def firstUsable(st: State, fromPos: int): int =
    st.req.chain.indices().filter(i => i >= fromPos and unavailable(st, i) == "")
      .fold(st.req.chain.length(), (a, b) => if (a < b) a else b)

  pure def candidateEntries(st: State): Set[Entry] =
    st.req.chain.indices().map(i => {
      val why = unavailable(st, i)
      val id = st.req.chain[i]
      { model: modelName(id), reason: why,
        remainingMs: if (why == "cooldown") remaining(st, id) else 0 }
    })

  pure def giveUp(st: State, n: Notice, blocked: bool): State =
    if (firstUsable(st, 0) == st.req.chain.length())
      { ...st, phase: "All models unavailable", replayBlocked: blocked,
        notice: { ...n, kind: "exhausted", error: st.lastError, candidates: candidateEntries(st) } }
    else
      { ...st, phase: "Failed", replayBlocked: blocked, notice: { ...n, kind: "stop" } }

  pure def canSwitch(r: Request): bool = r.policy and r.fallback and r.maxRetries > 0

  pure def terminal(st: State): bool =
    Set("Succeeded", "Replay blocked", "Failed", "All models unavailable", "Cancelled")
      .contains(st.phase)

  action selectModel = all {
    s.phase == "Selecting model",
    val pos = firstUsable(s, 0)
    if (pos == s.req.chain.length())
      enter(giveUp(s, { ...noNotice, reason: "no usable candidate" }, false), "no candidate")
    else if (pos > 0)
      enter({ ...s, phase: "Ready", pos: pos,
        notice: { ...noNotice, kind: "startup fallback", source: modelName(s.req.chain[0]),
          destination: modelName(s.req.chain[pos]), reason: unavailable(s, 0),
          coolMs: if (unavailable(s, 0) == "cooldown") remaining(s, s.req.chain[0]) else 0 } },
        "skip at startup")
    else enter({ ...s, phase: "Ready" }, "select primary"),
  }

  action dispatch(snapshotOk: bool): bool = all {
    s.phase == "Ready",
    val sdk = backend(current(s))
    val capture = if (sdk != "devin") "not taken"
      else if (snapshotOk) "captured" else "capture failed"
    val visit = { pos: s.pos, at: s.now, attached: s.req.resumeSdk == sdk, snapshot: capture }
    enter({ ...s, phase: "Running", capture: capture, visits: s.visits.append(visit) },
      if (visit.attached) "attach saved session" else "start attempt"),
  }

  // Only a typed usage-limit failure enters here. The bounded examples use
  // named candidates and the existing RateLimit cooldown class.
  pure def recordLimit(st: State, error: str): State = {
    val id = current(st)
    val hit = { model: id, at: st.now, eligible: st.req.policy }
    { ...st, lastError: error, hits: st.hits.union(Set(hit)),
      deadlines: if (hit.eligible) st.deadlines.put(id, st.now + cooldownMs) else st.deadlines }
  }

  pure def limitNotice(st: State, hint: Hint): Notice =
    { ...noNotice, source: modelName(current(st)), resetMs: resetDelay(hint),
      coolMs: if (st.req.policy) remaining(st, current(st)) else 0, error: st.lastError }

  pure def stopLimit(st: State, n: Notice, reason: str): State =
    { ...st, phase: "Replay blocked", replayBlocked: true,
      notice: { ...n, kind: "stop", reason: reason } }

  action receiveLimit(t: Turn): bool = all {
    s.phase == "Running",
    backend(current(s)) != "command",
    val isDevin = backend(current(s)) == "devin"
    val marked = recordLimit(s, if (isDevin) devinError else jcodeError)
    val n = limitNotice(marked, t.hint)
    enter(if (isDevin) { ...marked, phase: "Finalizing refusal", pending: t }
      else stopLimit(marked, n, "no zero-effect report"),
      if (isDevin) "Devin usage limit" else "SDK replay barrier"),
  }

  pure def denial(e: Evidence): str =
    if (not(e.fresh)) "resumed session"
    else if (e.turn.cancelled) "cancelled"
    else if (activity(e.turn)) "output/tool activity"
    else if (e.cleanup != "reaped") "session cleanup failed"
    else if (e.tree == "changed") "working tree changed"
    else if (e.tree != "same") "working tree comparison unavailable"
    else "no zero-effect report"

  pure def hop(st: State, kind: str, dst: int, nextPos: int, delay: int, e: Evidence): Hop =
    { kind: kind, fromPos: st.pos, toPos: dst, firstNext: nextPos,
      at: st.now, due: st.now + delay, evidence: e }

  pure def decideRefusal(st: State, e: Evidence): State = {
    val proved = proven(e)
    val legacy = st.req.policy and st.req.optIn and settledQuiet(e) and not(proved)
    val nextPos = firstUsable(st, st.pos + 1)
    val n = limitNotice(st, e.turn.hint)
    val delay = n.resetMs
    if (not(proved or legacy)) stopLimit(st, n, denial(e))
    else {
      val base = { ...st, uncertainRefusal: st.uncertainRefusal or legacy }
      if (canSwitch(st.req) and nextPos < st.req.chain.length()) {
        val kind = if (proved) "proven switch" else "legacy opt-in switch"
        { ...base, phase: "Ready", pos: nextPos, used: 0,
          hops: st.hops.append(hop(st, kind, nextPos, nextPos, 0, e)),
          notice: { ...n, kind: "fallback", destination: modelName(st.req.chain[nextPos]),
            reason: kind } }
      } else if (proved and delay > 0 and delay <= st.req.maxDelayMs and
                 st.used < st.req.maxRetries) {
        { ...base, phase: "Waiting for reset", used: st.used + 1, wakeAt: st.now + delay,
          hops: st.hops.append(hop(st, "proven wait", st.pos, nextPos, delay, e)),
          notice: { ...n, kind: "backoff", reason: "effect-free usage limit", waitMs: delay } }
      } else {
        val reason = if (legacy) "no permitted fallback for an unproven refusal"
          else if (st.used >= st.req.maxRetries) "retry budget exhausted"
          else if (delay == 0) "no usable reset hint"
          else "reset exceeds maximum delay"
        giveUp(base, { ...n, reason: reason }, base.uncertainRefusal)
      }
    }
  }

  // Snapshot and comparison stand for FileTracker. Reaped means close
  // succeeded, any required kill succeeded, and child exit was confirmed.
  // Parking a refused host does not qualify. Execution is environmental truth,
  // not a decision input: the complete attestation is sound, quiet alone is not.
  action settle(comparison: str, cleanup: str, executed: bool): bool = {
    val e: Evidence = {
      turn: s.pending, fresh: s.req.resumeSdk == "",
      tree: if (s.capture == "captured") comparison else "capture failed",
      cleanup: cleanup, executed: executed,
    }
    val after = decideRefusal(s, e)
    all {
      s.phase == "Finalizing refusal",
      not(proven(e) and executed),
      enter(after, if (after.phase == "Replay blocked") denial(e)
        else if (after.phase == "Ready") "switch immediately"
        else if (after.phase == "Waiting for reset") "wait for reset"
        else "give up"),
    }
  }

  action elapsed = all {
    s.phase == "Waiting for reset",
    enter({ ...s, phase: "Ready", now: s.wakeAt }, "reset wait elapsed"),
  }

  action cancelRetry = all {
    s.phase == "Waiting for reset" or (s.phase == "Ready" and s.hops.length() > 0),
    enter({ ...s, phase: "Cancelled", lastError: "interrupted" }, "cancel before dispatch"),
  }

  // Existing typed pre-launch failures retain their switch rule and are not
  // usage-limit hits. A post-spawn command failure takes the unknown path.
  action unstarted = all {
    s.phase == "Running",
    val failed = { ...s, lastError: launchError, failedLaunch: s.failedLaunch.union(Set(current(s))) }
    val nextPos = firstUsable(failed, s.pos + 1)
    val n = { ...noNotice, source: modelName(current(s)), reason: launchError, error: launchError }
    if (s.req.resumeSdk != "")
      enter({ ...failed, phase: "Replay blocked", replayBlocked: true }, "resumed launch failed")
    else if (canSwitch(s.req) and nextPos < s.req.chain.length())
      enter({ ...failed, phase: "Ready", pos: nextPos, used: 0,
        hops: s.hops.append(hop(s, "unstarted", nextPos, nextPos, 0, noEvidence)),
        notice: { ...n, kind: "fallback", destination: modelName(s.req.chain[nextPos]) } },
        "safe launch fallback")
    else enter(giveUp(failed, n, s.uncertainRefusal), "launch failed"),
  }

  pure val otherErrors = Set("bare -32010 unavailable", "auth required", "unknown result",
    "context exhausted", "command stderr 429")

  action failOther(error: str): bool = all {
    s.phase == "Running",
    otherErrors.contains(error),
    error != "bare -32010 unavailable" or backend(current(s)) == "devin",
    error != "command stderr 429" or backend(current(s)) == "command",
    enter({ ...s, phase: "Replay blocked", replayBlocked: true, lastError: error },
      "error without safe replay"),
  }

  action succeed = all {
    s.phase == "Running",
    enter({ ...s, phase: "Succeeded", lastError: "" }, "completed"),
  }

  // Two requests suffice to witness process-wide sharing. A later independent
  // run or manager re-entry does not inherit this request's prompt history.
  action later(r: Request, afterMs: int): bool = all {
    terminal(s), s.generation == 0, afterMs >= 0,
    enter(initial(r, s.now + afterMs, 1, s.deadlines, s.hits), "later request"),
  }

  action idle = all { terminal(s), enter(s, "idle") }

  pure val permission = { ...notification("session/request_permission"), kind: "request" }
  pure val otherRequest = { ...notification("_cognition.ai/turn_stats"), kind: "request" }
  pure val badFrames = Set(
    update("agent_message_chunk"), update("agent_thought_chunk"), update("tool_call"),
    update("tool_call_update"), update("plan"), update("current_mode_update"),
    update("future_update"), notification("_cognition.ai/future_method"), permission, otherRequest
  )
  pure val badReports = Set(
    stopped({ ...zero, toolCalls: "nonzero" }),
    stopped({ ...zero, filesChanged: "nonzero" }),
    stopped({ ...zero, commandsRun: "nonzero" }),
    stopped({ ...zero, toolCalls: "missing" }),
    stopped({ ...zero, filesChanged: "not numeric" }),
    stopped({ ...zero, commandsRun: "missing" })
  )

  pure def resumeForChain(chain: List[int], sdk: str): str =
    if (chain.indices().exists(i => chain[i] == 3)) "" else sdk

  action init = {
    nondet chain = Set([0], [0, 1], [0, 2], [0, 3], [0, 1, 2, 3], [2, 0], [3, 0]).oneOf()
    nondet policy = Bool.oneOf()
    nondet fallback = Bool.oneOf()
    nondet optIn = Bool.oneOf()
    nondet explicitBackends = Bool.oneOf()
    nondet maxRetries = 0.to(2).oneOf()
    nondet maxDelayMs = Set(999, 1000, 300000).oneOf()
    nondet resumeSdk = Set("", "devin", "jcode").oneOf()
    nondet window = ids.powerset().oneOf()
    nondet unusable = ids.powerset().oneOf()
    nondet cooling = ids.powerset().oneOf()
    start({ chain: chain, policy: policy, explicitBackends: explicitBackends, fallback: fallback,
      optIn: optIn, maxRetries: maxRetries, maxDelayMs: maxDelayMs, window: window,
      unusable: unusable, resumeSdk: resumeForChain(chain, resumeSdk) }, cooling)
  }

  action step = any {
    selectModel, elapsed, cancelRetry, unstarted, succeed, idle,
    {
      nondet snapshotOk = Bool.oneOf()
      dispatch(snapshotOk)
    },
    {
      nondet frames = Set([], observedFrames, otherAllowedFrames, quietNoReport.frames)
        .union(badFrames.union(badReports).map(f => observedFrames.append(f))).oneOf()
      nondet hint = Set(noHint, oneSecond, twoMinutes, twoHours, observed.hint,
        headerSeconds, headerMillis, longHeader, { unit: "seconds", amount: 0 },
        { unit: "invalid", amount: 1 }).oneOf()
      nondet bridgeSame = Bool.oneOf()
      nondet costSame = Bool.oneOf()
      nondet cancelled = Bool.oneOf()
      receiveLimit({ frames: frames, bridgeSame: bridgeSame, costSame: costSame,
        cancelled: cancelled, hint: hint })
    },
    {
      nondet comparison = Set("same", "changed", "compare failed").oneOf()
      nondet cleanup = Set("reaped", "close failed", "kill failed", "not reaped", "parked").oneOf()
      nondet executed = Bool.oneOf()
      settle(comparison, cleanup, executed)
    },
    {
      nondet error = otherErrors.oneOf()
      failOther(error)
    },
    {
      nondet afterMs = Set(0, 1000, cooldownMs).oneOf()
      nondet resumeSdk = Set("", "devin", "jcode").oneOf()
      later({ ...s.req, resumeSdk: resumeForChain(s.req.chain, resumeSdk) }, afterMs)
    },
  }

  // The sole exception to no replay after execution is the existing explicit
  // opt-in for a quiet, unproven refusal, and it only permits a model switch.
  val replaySafety = s.hops.indices().forall(i => {
    val h = s.hops[i]
    val e = h.evidence
    if (h.kind == "unstarted")
      h.toPos > h.fromPos and h.toPos == h.firstNext and h.due == h.at and
        canSwitch(s.req) and s.req.resumeSdk == ""
    else all {
      backend(s.req.chain[h.fromPos]) == "devin",
      settledQuiet(e) and s.req.resumeSdk == "",
      if (h.kind == "legacy opt-in switch")
        s.req.policy and s.req.optIn and not(zeroReport(e.turn)) and h.toPos > h.fromPos
      else proven(e) and not(e.executed),
      e.executed implies (h.kind == "legacy opt-in switch" and h.toPos > h.fromPos),
      if (h.kind == "proven wait")
        h.toPos == h.fromPos and
          (not(canSwitch(s.req)) or h.firstNext == s.req.chain.length()) and
          h.due - h.at == resetDelay(e.turn.hint) and h.due > h.at and
          h.due - h.at <= s.req.maxDelayMs
      else h.toPos == h.firstNext and h.toPos > h.fromPos and h.due == h.at and canSwitch(s.req),
    }
  })

  val boundedAttempts = all {
    s.req.chain.indices().contains(s.pos),
    0 <= s.used and s.used <= s.req.maxRetries,
    s.hops.indices().forall(i => s.req.chain.indices().contains(s.hops[i].toPos)),
    s.hops.indices().filter(i => i > 0).forall(i => s.hops[i - 1].toPos == s.hops[i].fromPos),
    s.req.chain.indices().forall(p =>
      s.hops.indices().filter(i => s.hops[i].kind == "proven wait" and s.hops[i].fromPos == p)
        .size() <= s.req.maxRetries),
    s.hops.indices().filter(i => s.hops[i].toPos > s.hops[i].fromPos).size() < s.req.chain.length(),
    s.hops.length() <= s.visits.length() and s.visits.length() <= 1 + s.hops.length(),
    s.visits.length() <= s.req.chain.length() * (1 + s.req.maxRetries),
  }

  val dispatchSafety = all {
    s.visits.indices().filter(i => i > 0).forall(i => {
      val h = s.hops[i - 1]
      s.visits[i - 1].pos == h.fromPos and s.visits[i].pos == h.toPos and
        s.visits[i].at >= h.due and
        (h.kind != "unstarted" implies h.evidence.cleanup == "reaped")
    }),
    s.visits.indices().forall(i => {
      val visit = s.visits[i]
      val sdk = backend(s.req.chain[visit.pos])
      (visit.snapshot != "not taken") == (sdk == "devin") and
        (visit.attached implies (i == 0 and sdk == s.req.resumeSdk))
    }),
    s.phase == "Finalizing refusal" implies
      (backend(current(s)) == "devin" and s.visits.length() == s.hops.length() + 1),
    s.phase == "Waiting for reset" implies
      (backend(current(s)) == "devin" and s.visits.length() == s.hops.length() and
        s.now < s.wakeAt and s.notice.kind == "backoff" and s.wakeAt - s.now == s.notice.waitMs),
  }

  val cooldownSafety =
    s.hits.forall(h => h.eligible implies (s.deadlines.get(h.model) >= h.at + cooldownMs))

  val terminalSafety = all {
    diagram.state == node(s),
    s.phase == "Replay blocked" implies s.replayBlocked,
    s.replayBlocked implies terminal(s),
    (s.uncertainRefusal and terminal(s) and s.phase != "Succeeded" and s.phase != "Cancelled")
      implies s.replayBlocked,
    s.phase == "All models unavailable" implies
      (s.notice.kind == "exhausted" and s.notice.error == s.lastError and
        s.notice.candidates == candidateEntries(s) and
        s.notice.candidates.forall(e => e.reason != "" and
          (e.reason == "cooldown" implies e.remainingMs > 0))),
  }
  val safety = replaySafety and boundedAttempts and dispatchSafety and cooldownSafety and terminalSafety

  action opening(r: Request): bool = start(r, Set()).then(selectModel).then(dispatch(true))
  action refusal(t: Turn, comparison: str, cleanup: str, executed: bool): bool =
    receiveLimit(t).then(settle(comparison, cleanup, executed))
  action clean(t: Turn): bool = refusal(t, "same", "reaped", false)
  action withFrame(f: Frame): bool = opening(opted)
    .then(refusal(turn(observedFrames.append(f), oneSecond), "same", "reaped", true))

  pure def attempts(st: State): List[int] =
    st.visits.foldl([], (acc, v) => acc.append(st.req.chain[v.pos]))

  val blockedOnce = s.phase == "Replay blocked" and s.replayBlocked and
    s.visits.length() == 1 and s.hops.length() == 0
  val cooledStop = blockedOnce and s.lastError == devinError and s.notice.kind == "stop" and
    s.notice.source == "devin/main" and s.notice.coolMs == cooldownMs and
    s.notice.error == devinError and remaining(s, 0) == cooldownMs and safety
  val activityStop = cooledStop and s.notice.reason == "output/tool activity"

  run observedMixedFallbackTest = opening(mixed).then(receiveLimit(observed))
    .expect(s.phase == "Finalizing refusal" and attempts(s) == [0] and s.hops.length() == 0 and safety)
    .then(settle("same", "reaped", false))
    .expect(diagram.state == "Jcode selected" and s.now == 0 and s.used == 0 and
      s.notice.kind == "fallback" and s.notice.source == "devin/main" and
      s.notice.destination == "jcode/spare" and s.notice.resetMs == 36000 and
      s.notice.coolMs == cooldownMs and s.notice.error == devinError and
      remaining(s, 0) == cooldownMs and remaining(s, 2) == 0 and not(s.uncertainRefusal) and safety)
    .then(dispatch(true)).then(succeed)
    .expect(s.phase == "Succeeded" and attempts(s) == [0, 2] and
      s.visits[1].snapshot == "not taken" and not(s.visits[1].attached) and safety)

  run longResetStillSwitchesToCommandTest = opening({ ...mixed, chain: [0, 3] })
    .then(clean({ ...observed, hint: twoHours })).then(dispatch(true)).then(succeed)
    .expect(s.phase == "Succeeded" and attempts(s) == [0, 3] and s.now == 0 and
      s.notice.destination == "command/spare" and s.notice.resetMs == 7200000 and
      s.visits[1].snapshot == "not taken" and safety)

  run immediateSwitchSkipsUnavailableCandidatesTest =
    start({ ...mixed, chain: [0, 1, 2, 3], window: Set(2) }, Set(1))
      .then(selectModel).then(dispatch(true)).then(clean(shortTurn))
      .expect(s.phase == "Ready" and current(s) == 3 and s.notice.waitMs == 0 and safety)

  run otherAllowedUpdatesAndMultipleZeroReportsTest = opening(mixed)
    .then(clean(turn(otherAllowedFrames, oneSecond)))
    .expect(s.phase == "Ready" and current(s) == 2 and s.hops[0].kind == "proven switch" and safety)

  run messageStopsTest = withFrame(update("agent_message_chunk")).expect(activityStop)
  run thoughtStopsTest = withFrame(update("agent_thought_chunk")).expect(activityStop)
  run toolCallStopsTest = withFrame(update("tool_call")).expect(activityStop)
  run toolUpdateStopsTest = withFrame(update("tool_call_update")).expect(activityStop)
  run planStopsTest = withFrame(update("plan")).expect(activityStop)
  run modeChangeStopsTest = withFrame(update("current_mode_update")).expect(activityStop)
  run permissionStopsTest = withFrame(permission).expect(activityStop)
  run requestIsNotAllowedNotificationTest = withFrame(otherRequest).expect(activityStop)
  run unknownUpdateStopsTest = withFrame(update("future_update")).expect(activityStop)
  run unknownMethodStopsTest = withFrame(notification("_cognition.ai/future_method")).expect(activityStop)
  run nonzeroToolReportStopsTest =
    withFrame(stopped({ ...zero, toolCalls: "nonzero" })).expect(activityStop)
  run nonzeroFileReportStopsTest =
    withFrame(stopped({ ...zero, filesChanged: "nonzero" })).expect(activityStop)
  run nonzeroCommandReportStopsTest =
    withFrame(stopped({ ...zero, commandsRun: "nonzero" })).expect(activityStop)

  run malformedSecondReportStopsTest = opening(mixed)
    .then(clean(turn(observedFrames.append(stopped({ ...zero, filesChanged: "not numeric" })), oneSecond)))
    .expect(cooledStop and s.notice.reason == "no zero-effect report")

  run missingCounterStopsTest = opening(mixed)
    .then(clean(turn(observedFrames.append(stopped({ ...zero, commandsRun: "missing" })), oneSecond)))
    .expect(cooledStop and s.notice.reason == "no zero-effect report")

  run absentReportStopsWithoutOptInTest = opening(mixed)
    .then(refusal(quietNoReport, "same", "reaped", true))
    .expect(cooledStop and s.notice.reason == "no zero-effect report")

  run bridgeCallChangeStopsTest = opening(opted)
    .then(refusal({ ...observed, bridgeSame: false }, "same", "reaped", true)).expect(activityStop)
  run costChangeStopsTest = opening(opted)
    .then(refusal({ ...observed, costSame: false }, "same", "reaped", true)).expect(activityStop)
  run cancelledTurnStopsTest = opening(opted).then(clean({ ...observed, cancelled: true }))
    .expect(cooledStop and s.notice.reason == "cancelled")
  run resumedTurnStopsTest = opening({ ...opted, resumeSdk: "devin" }).then(clean(observed))
    .expect(cooledStop and s.visits[0].attached and s.notice.reason == "resumed session")
  run resumeRequestStillBlocksWithoutAttachmentTest =
    opening({ ...opted, resumeSdk: "jcode" }).then(clean(observed))
      .expect(cooledStop and not(s.visits[0].attached) and s.notice.reason == "resumed session")
  run treeChangedStopsTest = opening(opted).then(refusal(observed, "changed", "reaped", true))
    .expect(cooledStop and s.notice.reason == "working tree changed")
  run snapshotCaptureFailureStopsTest = start(opted, Set()).then(selectModel).then(dispatch(false))
    .then(clean(observed))
    .expect(cooledStop and s.notice.reason == "working tree comparison unavailable")
  run comparisonFailureStopsTest = opening(opted)
    .then(refusal(observed, "compare failed", "reaped", false))
    .expect(cooledStop and s.notice.reason == "working tree comparison unavailable")
  run closeFailureStopsTest = opening(opted).then(refusal(observed, "same", "close failed", false))
    .expect(cooledStop and s.notice.reason == "session cleanup failed")
  run killFailureStopsTest = opening(opted).then(refusal(observed, "same", "kill failed", false))
    .expect(cooledStop and s.notice.reason == "session cleanup failed")
  run unconfirmedExitStopsTest = opening(opted).then(refusal(observed, "same", "not reaped", false))
    .expect(cooledStop and s.notice.reason == "session cleanup failed")
  run parkedHostDoesNotPermitReplayTest = opening(opted).then(refusal(observed, "same", "parked", false))
    .expect(cooledStop and s.notice.reason == "session cleanup failed")

  run quietOptInSwitchesAndRetainsReplayProtectionTest = opening(opted)
    .then(refusal(quietNoReport, "same", "reaped", true))
    .expect(s.uncertainRefusal and s.hops[0].kind == "legacy opt-in switch" and
      current(s) == 2 and remaining(s, 0) == cooldownMs and safety)
    .then(dispatch(true)).then(unstarted)
    .expect(s.phase == "All models unavailable" and s.replayBlocked and
      s.notice.error == launchError and attempts(s) == [0, 2] and safety)

  run quietOptInNeverWaitsTest = opening({ ...solo, optIn: true }).then(clean(quietNoReport))
    .expect(s.phase == "All models unavailable" and s.replayBlocked and s.used == 0 and
      s.hops.length() == 0 and attempts(s) == [0] and safety)

  run proofDoesNotPoisonLaterSafeErrorTest = opening(mixed).then(clean(observed))
    .then(dispatch(true)).then(unstarted)
    .expect(s.phase == "All models unavailable" and s.notice.error == launchError and
      not(s.uncertainRefusal) and not(s.replayBlocked) and safety)

  run laterUnknownResultHasItsOwnBarrierTest = opening(mixed).then(clean(observed))
    .then(dispatch(true)).then(failOther("unknown result"))
    .expect(s.phase == "Replay blocked" and s.replayBlocked and not(s.uncertainRefusal) and safety)

  run optInDoesNotOverrideDisabledSwitchTest = opening({ ...opted, fallback: false }).then(clean(quietNoReport))
    .expect(s.phase == "Failed" and s.replayBlocked and s.hops.length() == 0 and
      remaining(s, 0) == cooldownMs and safety)

  run shortResetWaitsThenSucceedsTest = opening(solo).then(clean(shortTurn))
    .expect(s.phase == "Waiting for reset" and attempts(s) == [0] and s.now == 0 and s.wakeAt == 1000 and
      s.notice.kind == "backoff" and s.notice.source == "devin/main" and
      s.notice.reason == "effect-free usage limit" and s.notice.waitMs == 1000 and
      remaining(s, 0) == cooldownMs and safety)
    .then(elapsed).then(dispatch(true)).then(succeed)
    .expect(s.phase == "Succeeded" and attempts(s) == [0, 0] and
      s.visits[1].at == 1000 and remaining(s, 0) == cooldownMs - 1000 and safety)

  run retryAfterInclusiveThresholdTest = opening({ ...solo, maxDelayMs: 1000 })
    .then(clean({ ...shortTurn, hint: headerSeconds }))
    .expect(s.phase == "Waiting for reset" and s.wakeAt == 1000 and safety)

  run retryAfterMillisAboveThresholdTest = opening({ ...solo, maxDelayMs: 999 })
    .then(clean({ ...shortTurn, hint: headerMillis }))
    .expect(s.phase == "All models unavailable" and s.notice.reason == "reset exceeds maximum delay" and
      s.notice.resetMs == 1000 and attempts(s) == [0] and s.hops.length() == 0 and safety)

  run minuteResetWaitsFullDurationTest = opening(solo).then(clean({ ...shortTurn, hint: twoMinutes }))
    .then(elapsed).then(dispatch(true)).then(succeed)
    .expect(s.phase == "Succeeded" and attempts(s) == [0, 0] and
      s.visits[1].at == 120000 and safety)

  run coolingCandidateDoesNotPreventWaitTest = start(mixed, Set(2))
    .then(selectModel).then(dispatch(true)).then(clean(shortTurn)
    ).expect(s.phase == "Waiting for reset" and current(s) == 0 and s.notice.waitMs == 1000 and safety)

  run disabledFallbackPreservesProvenWaitTest = opening({ ...mixed, fallback: false }).then(clean(shortTurn))
    .expect(s.phase == "Waiting for reset" and current(s) == 0 and s.hops[0].kind == "proven wait" and safety)

  run waitBudgetExhaustionTest = opening(solo).then(clean(shortTurn)).then(elapsed)
    .then(dispatch(true)).then(clean(shortTurn))
    .expect(s.phase == "All models unavailable" and s.notice.reason == "retry budget exhausted" and
      attempts(s) == [0, 0] and s.hops.length() == 1 and remaining(s, 0) == cooldownMs and
      not(s.replayBlocked) and safety)

  run zeroRetryBudgetDisablesReplayTest = opening({ ...mixed, maxRetries: 0 }).then(clean(shortTurn))
    .expect(s.phase == "Failed" and s.notice.reason == "retry budget exhausted" and
      not(s.replayBlocked) and s.hops.length() == 0 and attempts(s) == [0] and
      remaining(s, 0) == cooldownMs and safety)

  run hourResetIsNotClampedIntoEarlyReplayTest = opening(solo).then(clean({ ...observed, hint: twoHours }))
    .expect(s.phase == "All models unavailable" and s.notice.reason == "reset exceeds maximum delay" and
      s.notice.resetMs == 7200000 and s.now == 0 and attempts(s) == [0] and s.hops.length() == 0 and
      not(s.replayBlocked) and safety)

  run longRetryAfterIsNotClampedIntoEarlyReplayTest = opening(solo)
    .then(clean({ ...shortTurn, hint: longHeader }))
    .expect(s.phase == "All models unavailable" and s.notice.resetMs == 7200000 and
      s.notice.waitMs == 0 and s.now == 0 and attempts(s) == [0] and safety)

  run noHintDoesNotUseGenericBackoffTest = opening(solo).then(clean({ ...shortTurn, hint: noHint }))
    .expect(s.phase == "All models unavailable" and s.notice.reason == "no usable reset hint" and
      s.hops.length() == 0 and resetDelay({ unit: "seconds", amount: 0 }) == 0 and
      resetDelay({ unit: "invalid", amount: 1 }) == 0 and safety)

  run cancelDuringWaitTest = opening(solo).then(clean(shortTurn)).then(cancelRetry)
    .expect(s.phase == "Cancelled" and attempts(s) == [0] and s.now == 0 and safety)
  run cancelBeforeFallbackDispatchTest = opening(mixed).then(clean(shortTurn)).then(cancelRetry)
    .expect(s.phase == "Cancelled" and attempts(s) == [0] and remaining(s, 0) == cooldownMs and safety)

  run barrierCooldownAppliesToManagerReentryTest = opening(mixed).then(clean(quietNoReport))
    .expect(cooledStop)
    .then(later({ ...mixed, resumeSdk: "devin" }, 1000)).then(selectModel).then(dispatch(true))
    .expect(s.phase == "Running" and attempts(s) == [2] and not(s.visits[0].attached) and
      s.notice.kind == "startup fallback" and s.notice.source == "devin/main" and
      s.notice.destination == "jcode/spare" and s.notice.reason == "cooldown" and
      s.notice.coolMs == cooldownMs - 1000 and safety)

  run cooldownExpiresAtThirtyMinutesTest = opening(mixed).then(clean(quietNoReport))
    .then(later(mixed, cooldownMs)).then(selectModel).then(dispatch(true))
    .expect(attempts(s) == [0] and remaining(s, 0) == 0 and s.notice.kind == "" and safety)

  run noPolicyDoesNotStartCooldownTest = opening(scalar).then(clean(quietNoReport))
    .expect(blockedOnce and s.lastError == devinError and remaining(s, 0) == 0 and
      s.notice.coolMs == 0 and safety)

  run scalarRerunDoesNotGateOnSharedCooldownTest = opening(solo).then(clean(quietNoReport))
    .then(later(scalar, 1000)).then(selectModel).then(dispatch(true)).then(succeed)
    .expect(s.phase == "Succeeded" and attempts(s) == [0] and
      remaining(s, 0) == cooldownMs - 1000 and safety)

  run scalarStillHonorsTimeWindowTest = start({ ...scalar, window: Set(0) }, Set()).then(selectModel)
    .expect(s.phase == "All models unavailable" and s.visits.length() == 0 and
      s.notice.candidates == Set({ model: "devin/main", reason: "time window", remainingMs: 0 }) and safety)

  run explicitStartupSkipDoesNotRequireFailureSwitchTest =
    start({ ...mixed, policy: false, fallback: false }, Set(0)).then(selectModel).then(dispatch(true))
    .expect(attempts(s) == [2] and s.notice.kind == "startup fallback" and
      s.notice.reason == "cooldown" and safety)

  run exhaustedRunListsEveryCandidateAndLastErrorTest = opening({ ...mixed, chain: [0, 1, 2, 3],
    window: Set(2), unusable: Set(3) }).then(clean(observed)).then(dispatch(true))
    .then(clean({ ...observed, hint: twoHours }))
    .expect(s.phase == "All models unavailable" and attempts(s) == [0, 1] and
      s.notice.error == devinError and s.notice.candidates == Set(
        { model: "devin/main", reason: "cooldown", remainingMs: cooldownMs },
        { model: "devin/spare", reason: "cooldown", remainingMs: cooldownMs },
        { model: "jcode/spare", reason: "time window", remainingMs: 0 },
        { model: "command/spare", reason: "unusable", remainingMs: 0 }) and safety)

  run allCoolingOnLaterStartupTest = opening({ ...mixed, chain: [0, 1] })
    .then(clean(observed)).then(dispatch(true)).then(clean({ ...observed, hint: twoHours }))
    .then(later({ ...mixed, chain: [0, 1] }, 1000)).then(selectModel)
    .expect(s.phase == "All models unavailable" and s.visits.length() == 0 and s.notice.error == "" and
      s.notice.candidates == Set(
        { model: "devin/main", reason: "cooldown", remainingMs: cooldownMs - 1000 },
        { model: "devin/spare", reason: "cooldown", remainingMs: cooldownMs - 1000 }) and safety)

  run mixedJcodeLimitKeepsBarrierAndCoolsTest = opening({ ...opted, chain: [2, 0] }).then(receiveLimit(observed))
    .expect(blockedOnce and attempts(s) == [2] and s.visits[0].snapshot == "not taken" and
      s.notice.source == "jcode/spare" and s.notice.reason == "no zero-effect report" and
      s.notice.error == jcodeError and s.notice.coolMs == cooldownMs and
      remaining(s, 2) == cooldownMs and safety)

  run commandTextIsNotTypedProofTest = opening({ ...mixed, chain: [3, 0] })
    .then(failOther("command stderr 429"))
    .expect(blockedOnce and attempts(s) == [3] and s.lastError == "command stderr 429" and
      s.hits == Set() and safety)

  run commandBeforeSpawnCanStillSwitchTest = opening({ ...mixed, chain: [3, 0] }).then(unstarted)
    .then(dispatch(true)).then(succeed)
    .expect(s.phase == "Succeeded" and attempts(s) == [3, 0] and
      s.hops[0].kind == "unstarted" and s.hits == Set() and safety)

  run bareUnavailableIsNotUsageLimitTest = opening(opted).then(failOther("bare -32010 unavailable"))
    .expect(blockedOnce and s.lastError == "bare -32010 unavailable" and s.hits == Set() and safety)
  run authFailureIsNotUsageLimitTest = opening(opted).then(failOther("auth required"))
    .expect(blockedOnce and s.lastError == "auth required" and s.hits == Set() and safety)
  run contextExhaustionIsNotUsageLimitTest = opening({ ...mixed, chain: [2, 0] })
    .then(failOther("context exhausted"))
    .expect(blockedOnce and s.lastError == "context exhausted" and s.hits == Set() and safety)
}
