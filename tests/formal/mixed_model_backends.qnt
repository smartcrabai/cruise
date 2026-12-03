// #107 proposal: one resolved prompt visit. Backend adapters must prove the
// failure boundary; text such as "429" from an arbitrary CLI is not proof.
module mixed_model_backends {
  type Candidate = { backend: str, model: str }
  pure val sdk = { backend: "jcode", model: "shared" }
  pure val command = { backend: "command:A", model: "shared" }
  pure val secondCommand = { backend: "command:B", model: "shared" }
  pure val sdkTail = { backend: "jcode", model: "other" }
  // `sdk` and its effort variant have the same normalized identity. Command
  // backend IDs stand for full configured argv; command model IDs are exact.
  pure val chains = Set([sdk, sdk, command, secondCommand], [command, sdk], [sdk, sdkTail])
  pure val ids = Set(sdk, command, secondCommand, sdkTail)
  pure def isSdk(c: Candidate): bool = c.backend == "jcode"
  type Request = { chain: List[Candidate], window: Set[Candidate], cooldown: Set[Candidate],
    sdkRequired: bool, resume: bool, budget: bool }
  type State = { request: Request, cursor: int, seen: Set[Candidate], current: Candidate,
    attempts: List[Candidate], output: bool, effects: bool, usedResume: bool, reason: str }
  var s: State
  var diagram: { state: str, via: str }

  pure val ordinary = { chain: [sdk, sdk, command, secondCommand], window: Set(), cooldown: Set(),
    sdkRequired: false, resume: false, budget: true }
  pure def initState(r: Request): State = { request: r, cursor: 0, seen: Set(), current: sdk,
    attempts: [], output: false, effects: false, usedResume: false, reason: "none" }
  action start(r: Request): bool = all {
    s' = initState(r), diagram' = { state: "Preflight", via: "resolve effective chain" }
  }
  action init = {
    nondet chain = chains.oneOf()
    nondet window = ids.powerset().oneOf()
    nondet cooldown = ids.powerset().oneOf()
    nondet sdkRequired = Bool.oneOf()
    nondet resume = Bool.oneOf()
    nondet budget = Bool.oneOf()
    start({ chain: chain, window: window, cooldown: cooldown,
      sdkRequired: sdkRequired, resume: resume, budget: budget })
  }
  action go(state: str, via: str, updated: State): bool = all {
    s' = updated, diagram' = { state: state, via: via }
  }
  pure def allowed(r: Request): bool =
    not(r.sdkRequired or r.resume) or r.chain.indices().forall(i => isSdk(r.chain[i]))
  action preflight = all {
    diagram.state == "Preflight",
    if (allowed(s.request)) go("Select candidate", "all candidates support request", s)
    else go("Stop", "incompatible candidate; nothing started", { ...s, reason: "configuration" })
  }
  pure def skipReason(r: Request, seen: Set[Candidate], c: Candidate): str =
    if (seen.contains(c)) "duplicate identity"
    else if (r.window.contains(c)) "disabled time window"
    else if (r.cooldown.contains(c)) "cooldown"
    else "none"
  action pick = all {
    diagram.state == "Select candidate",
    if (s.cursor >= s.request.chain.length())
      go("Stop", "no usable candidate", { ...s, reason: "exhausted" })
    else {
      val c = s.request.chain[s.cursor]
      val why = skipReason(s.request, s.seen, c)
      if (why != "none") go("Select candidate", "skip: window, cooldown, or duplicate",
        { ...s, cursor: s.cursor + 1, seen: s.seen.union(Set(c)) })
      else go("Ready", "first usable candidate", { ...s, current: c })
    }
  }
  action attempt = all {
    diagram.state == "Ready",
    not(s.request.resume) or isSdk(s.current),
    go(if (isSdk(s.current)) "Jcode attempt" else "Command attempt",
      if (s.request.resume) "attach saved SDK session" else "fresh attempt",
      { ...s, attempts: s.attempts.append(s.current), usedResume: s.request.resume })
  }
  val running = diagram.state == "Jcode attempt" or diagram.state == "Command attempt"
  action emit = all { running, go(diagram.state, "observe output or effect", { ...s, output: true }) }
  action effect = all { running, go(diagram.state, "observe output or effect", { ...s, effects: true }) }
  action succeed = all { running, go("Done", "success", s) }

  // The caller may establish one of these facts; an unstructured transport
  // error or exit after spawn uses unknown, even with empty stdout and 429 stderr.
  pure val failureKinds = Set("sdk refused safely", "command never started", "auth/permission", "unknown")
  pure def maySwitch(kind: str, st: State): bool = all {
    st.request.budget, not(st.request.resume or st.output or st.effects),
    if (isSdk(st.current)) kind == "sdk refused safely" else kind == "command never started"
  }
  action advance = all {
    diagram.state == "May switch",
    maySwitch(s.reason, s),
    go("Select candidate", "advance in order", { ...s, cursor: s.cursor + 1,
      seen: s.seen.union(Set(s.current)) })
  }
  action failWith(kind: str): bool = all {
    running, failureKinds.contains(kind),
    kind != "command never started" or not(s.output or s.effects),
    kind != "command never started" or not(isSdk(s.current)),
    kind != "sdk refused safely" or isSdk(s.current),
    if (maySwitch(kind, s)) go("May switch", kind, { ...s, reason: kind })
    else go("Stop", "auth, unknown outcome, replay barrier, or no budget",
      { ...s, reason: kind })
  }
  action idle = all { s' = s, diagram' = diagram }
  action step = any {
    preflight, pick, attempt, emit, effect, succeed, advance,
    { nondet kind = failureKinds.oneOf(); failWith(kind) }, idle
  }

  val attempted = s.attempts.indices().map(i => s.attempts[i])
  val safety = all {
    s.cursor >= 0 and s.cursor <= s.request.chain.length(),
    s.attempts.length() == attempted.size(),
    attempted.intersect(s.request.window.union(s.request.cooldown)) == Set(),
    s.seen.subseteq(attempted.union(s.request.window).union(s.request.cooldown)),
    s.request.chain.indices().filter(i => i < s.cursor).forall(i => s.seen.contains(s.request.chain[i])),
    (diagram.state == "Ready" or running) implies
      (s.cursor < s.request.chain.length() and s.request.chain[s.cursor] == s.current
        and skipReason(s.request, s.seen, s.current) == "none"),
    s.attempts.indices().forall(i =>
      s.request.chain.indices().exists(p => s.request.chain[p] == s.attempts[i]
        and s.attempts.indices().filter(j => j < i).forall(j =>
          s.request.chain.indices().exists(q => q < p and s.request.chain[q] == s.attempts[j])))),
    diagram.state != "May switch" or maySwitch(s.reason, s),
    not(s.usedResume) or (s.request.resume and attempted.forall(isSdk) and attempted.size() <= 1),
    allowed(s.request) or attempted == Set(),
    not(s.request.sdkRequired) or attempted.forall(isSdk),
    not(s.output or s.effects) or Set("Jcode attempt", "Command attempt", "Done", "Stop").contains(diagram.state),
    not(s.request.budget) implies s.attempts.length() <= 1
  }

  action sdkAttempt = start(ordinary).then(preflight).then(pick).then(attempt)
  action commandAttempt = start({ ...ordinary, chain: [command, sdk] }).then(preflight).then(pick).then(attempt)
  action resumedAttempt = start({ ...ordinary, chain: [sdk, sdkTail], resume: true })
    .then(preflight).then(pick).then(attempt)
  run sdkToCommandTest = sdkAttempt.then(failWith("sdk refused safely")).then(advance)
    .then(pick).then(pick).then(attempt).then(succeed)
    .expect(s.attempts == [sdk, command] and diagram.state == "Done" and safety)
  run commandToSdkBeforeSpawnTest = commandAttempt.then(failWith("command never started"))
    .then(advance).then(pick).then(attempt).then(succeed)
    .expect(s.attempts == [command, sdk] and safety)
  run windowAndCooldownTest = start({ ...ordinary, window: Set(sdk), cooldown: Set(command) })
    .then(preflight).then(pick).then(pick).then(pick).then(pick).then(attempt)
    .expect(s.attempts == [secondCommand] and safety)
  run allUnavailableTest = start({ ...ordinary, chain: [command, sdk], window: Set(command), cooldown: Set(sdk) })
    .then(preflight).then(pick).then(pick).then(pick)
    .expect(s.attempts == [] and s.reason == "exhausted" and safety)
  run incompatibleDisabledTailTest = start({ ...ordinary, sdkRequired: true, window: Set(command, secondCommand) })
    .then(preflight).expect(s.attempts == [] and s.reason == "configuration" and safety)
  run unauthorizedTest = commandAttempt.then(failWith("auth/permission"))
    .expect(diagram.state == "Stop" and s.attempts == [command] and safety)
  run noBudgetTest = start({ ...ordinary, budget: false }).then(preflight).then(pick).then(attempt)
    .then(failWith("sdk refused safely")).expect(diagram.state == "Stop" and safety)
  run outputStopsTest = sdkAttempt.then(emit).then(failWith("sdk refused safely"))
    .expect(diagram.state == "Stop" and s.attempts == [sdk] and safety)
  run effectStopsTest = sdkAttempt.then(effect).then(failWith("sdk refused safely"))
    .expect(diagram.state == "Stop" and s.attempts == [sdk] and safety)
  run unknownExitStopsTest = commandAttempt.then(failWith("unknown"))
    .expect(diagram.state == "Stop" and s.attempts == [command] and safety)
  run ambiguousSdkSendStopsTest = sdkAttempt.then(failWith("unknown"))
    .expect(diagram.state == "Stop" and s.attempts == [sdk] and safety)
  run sdkResumeSucceedsTest = resumedAttempt.then(succeed)
    .expect(s.usedResume and s.attempts == [sdk] and safety)
  run sdkResumeNeverSwitchesTest = resumedAttempt.then(failWith("sdk refused safely"))
    .expect(diagram.state == "Stop" and s.usedResume and s.attempts == [sdk] and safety)
  run resumeNeverReachesCommandTest = start({ ...ordinary, resume: true }).then(preflight)
    .expect(diagram.state == "Stop" and not(s.usedResume) and s.attempts == [] and safety)
  // Counterexamples rejected by the actual transition guards, not alternate implementations.
  run rejectBypassPreflightTest = start(ordinary).then(attempt).fail()
  run rejectReplayUnknownTest = commandAttempt.then(failWith("unknown")).then(advance).fail()
  run rejectReplayOutputTest = sdkAttempt.then(emit).then(failWith("sdk refused safely")).then(advance).fail()
  run rejectReplayResumeTest = resumedAttempt.then(failWith("sdk refused safely")).then(advance).fail()
}
