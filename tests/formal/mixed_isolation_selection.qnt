// PR #947 follow-up design (rev 2, not committed): one resolved prompt visit
// in a mixed SDK+command candidate chain when the step may require isolation.
//
// Revision: `isSdk` and `canIsolate` are separate facts. On the newly opened
// path (candidate-object chains that include a command backend, previously
// rejected), a require_bubblewrap step may ONLY start actually isolated
// attempts. An unavailable host or a failed isolation init stops the step
// with a reason before any agent starts. SDK-only chains (object or scalar)
// and legacy single command keep the existing warn-and-proceed fallback.
module mixed_isolation_selection {
  type Candidate = { backend: str, model: str }
  pure val sdk = { backend: "jcode", model: "shared" }
  pure val command = { backend: "command:A", model: "shared" }
  pure val sdkTail = { backend: "jcode", model: "other" }
  pure val ids = Set(sdk, command, sdkTail)
  pure val chains = Set([command, sdk], [sdk, command], [command], [sdk], [sdk, sdkTail], [command, sdk, sdkTail])
  pure def isSdk(c: Candidate): bool = c.backend == "jcode"
  pure def includesCommand(chain: List[Candidate]): bool = chain.indices().exists(i => not(isSdk(chain[i])))
  pure def allSdk(chain: List[Candidate]): bool = chain.indices().forall(i => isSdk(chain[i]))

  // objects = the chain-of-origin used candidate objects (ordered selection);
  // false = legacy scalar model on a single backend.
  // chain   = the EFFECTIVE candidate list AFTER step.model override resolution:
  //           a non-matching override narrows it to one candidate on the
  //           executor default backend; a matching override keeps the chain.
  // strict  = mixed origin AND the effective candidates include a command
  //           backend. Narrowing to a single jcode model is lenient (the
  //           pre-#947 warning path is preserved); narrowing to a single
  //           command outcome stays strict and cannot escape the former
  //           rejection; SDK-only object chains stay lenient.
  type Request = { chain: List[Candidate], window: Set[Candidate], cooldown: Set[Candidate],
    objects: bool, isolation: bool, sdkTools: bool, bwrapAvailable: bool, budget: bool }
  pure def strictPath(r: Request): bool = r.objects and includesCommand(r.chain)

  type State = { request: Request, cursor: int, seen: Set[Candidate], current: Candidate,
    attempts: List[Candidate], sandboxed: List[bool], warned: bool, output: bool, reason: str }
  var s: State
  var diagram: { state: str, via: str }

  pure val ordinary = { chain: [command, sdk], window: Set(), cooldown: Set(), objects: true,
    isolation: false, sdkTools: false, bwrapAvailable: true, budget: true }
  pure val required = { ...ordinary, isolation: true }
  pure def initState(r: Request): State = { request: r, cursor: 0, seen: Set(), current: sdk,
    attempts: [], sandboxed: [], warned: false, output: false, reason: "none" }
  action start(r: Request): bool = all {
    s' = initState(r), diagram' = { state: "Preflight", via: "resolve effective chain" } }
  action init = {
    nondet chain = chains.oneOf()
    nondet window = ids.powerset().oneOf()
    nondet cooldown = ids.powerset().oneOf()
    nondet objects = Bool.oneOf()
    nondet isolation = Bool.oneOf()
    nondet sdkTools = Bool.oneOf()
    nondet bwrap = Bool.oneOf()
    nondet budget = Bool.oneOf()
    // Legacy single-backend requests have exactly one candidate.
    val c = if (objects) chain else [chain[0]]
    start({ chain: c, window: window, cooldown: cooldown, objects: objects, isolation: isolation,
      sdkTools: sdkTools, bwrapAvailable: bwrap, budget: budget })
  }
  action go(state: str, via: str, updated: State): bool = all {
    s' = updated, diagram' = { state: state, via: via } }

  pure def hasSdk(chain: List[Candidate]): bool = chain.indices().exists(i => isSdk(chain[i]))
  // Validation of the ORIGINAL effective chain (before any isolation filter):
  // unchanged: other required SDK tools reject any command candidate.
  // Isolation is not a rejection: command candidates are filtered at runtime.
  // A strict chain without any jcode candidate can never isolate, so it is
  // rejected before anything starts.
  pure def preflightReason(r: Request): str =
    if (r.objects and r.sdkTools and not(allSdk(r.chain))) "configuration: required SDK tools"
    else if (strictPath(r) and r.isolation and not(hasSdk(r.chain))) "configuration: no isolatable candidate"
    else "none"
  action preflight = all {
    diagram.state == "Preflight",
    val why = preflightReason(s.request)
    if (why == "none") go("Select candidate", "chain supports request", s)
    else go("Stop", why, { ...s, reason: why })
  }
  // Runtime isolation filter: on the strict path a required visit skips
  // command candidates. Window/cooldown/duplicate stay distinct reasons.
  pure def skipReason(r: Request, seen: Set[Candidate], c: Candidate): str =
    if (strictPath(r) and r.isolation and not(isSdk(c))) "not isolatable"
    else if (seen.contains(c)) "duplicate identity"
    else if (r.window.contains(c)) "disabled time window"
    else if (r.cooldown.contains(c)) "cooldown"
    else "none"
  action pick = all {
    diagram.state == "Select candidate",
    if (s.cursor >= s.request.chain.length()) {
      val why = if (strictPath(s.request) and s.request.isolation) "no isolatable candidate available"
        else "exhausted"
      go("Stop", why, { ...s, reason: why })
    } else {
      val c = s.request.chain[s.cursor]
      val why = skipReason(s.request, s.seen, c)
      if (why != "none") go("Select candidate", why,
        { ...s, cursor: s.cursor + 1, seen: s.seen.union(Set(c)) })
      else go("Ready", "first usable candidate", { ...s, current: c })
    }
  }

  // Isolation gate, checked per attempt before the agent starts.
  // strict required: only a actually isolated start is allowed; anything
  //   else stops with a reason and never starts the agent.
  // lenient (sdk-only objects, legacy sdk, legacy command): the existing
  //   warn-and-proceed unconfined fallback.
  // ordinary steps: no isolation requested at all.
  pure def mustIsolate(st: State): bool = strictPath(st.request) and st.request.isolation
  pure def lenientRequired(st: State): bool =
    st.request.isolation and not(strictPath(st.request))
  action attempt = all {
    diagram.state == "Ready",
    val strict = mustIsolate(s)
    if (strict and not(s.request.bwrapAvailable))
      go("Stop", "isolation unavailable on host", { ...s, reason: "isolation unavailable on host" })
    else if (strict and not(isSdk(s.current)))
      // Unreachable by construction of the filter; kept as a modeled barrier.
      go("Stop", "command cannot isolate", { ...s, reason: "command cannot isolate" })
    else {
      val boxed = s.request.isolation and isSdk(s.current) and s.request.bwrapAvailable
      val warn = s.request.isolation and not(boxed)
      go(if (isSdk(s.current)) "Jcode attempt" else "Command attempt",
        if (boxed) "isolated" else if (warn) "unconfined with warning" else "fresh attempt",
        { ...s, attempts: s.attempts.append(s.current), sandboxed: s.sandboxed.append(boxed),
          warned: s.warned or warn })
    }
  }
  // Isolation init failure (host has Bubblewrap but setup fails): the agent
  // never starts, so nothing is recorded as an attempt; the step stops with
  // a reason on every path. There is no unconfined fallback for init failure.
  action initFailure = all {
    diagram.state == "Ready",
    s.request.isolation, isSdk(s.current), s.request.bwrapAvailable,
    go("Stop", "isolation init failed", { ...s, reason: "isolation init failed" })
  }
  val running = diagram.state == "Jcode attempt" or diagram.state == "Command attempt"
  action emit = all { running, go(diagram.state, "observe output", { ...s, output: true }) }
  action succeed = all { running, go("Done", "success", s) }
  pure def maySwitch(kind: str, st: State): bool = all {
    st.request.objects, st.request.budget, not(st.output),
    if (isSdk(st.current)) kind == "sdk refused safely" else kind == "command never started" }
  action failWith(kind: str): bool = all {
    running,
    Set("sdk refused safely", "command never started", "unknown").contains(kind),
    kind != "sdk refused safely" or isSdk(s.current),
    kind != "command never started" or not(isSdk(s.current)),
    if (maySwitch(kind, s)) go("Select candidate", "advance in order",
      { ...s, cursor: s.cursor + 1, seen: s.seen.union(Set(s.current)), reason: kind })
    else go("Stop", "unknown outcome, replay barrier, or no budget", { ...s, reason: kind })
  }
  action idle = all { s' = s, diagram' = diagram }
  action step = any { preflight, pick, attempt, initFailure, emit, succeed, idle,
    { nondet kind = Set("sdk refused safely", "command never started", "unknown").oneOf(); failWith(kind) } }

  val attempted = s.attempts.indices().map(i => s.attempts[i])
  val strictVisit = strictPath(s.request) and s.request.isolation
  val safety = all {
    s.attempts.length() == s.sandboxed.length(),
    attempted.intersect(s.request.window.union(s.request.cooldown)) == Set(),
    // Core: on the newly opened strict path, every required attempt is
    // actually isolated. No warning fallback, no unconfined SDK, no command.
    not(strictVisit) or s.sandboxed.indices().forall(i => s.sandboxed[i]),
    not(strictVisit) or attempted.forall(isSdk),
    // Unchanged: required SDK tools never reach a command in a candidate chain.
    not(s.request.objects and s.request.sdkTools) or attempted.forall(isSdk),
    // A command attempt is never isolated anywhere.
    s.attempts.indices().forall(i => not(s.sandboxed[i]) or isSdk(s.attempts[i])),
    // Lenient paths keep the warning contract: an unconfined required attempt
    // must have warned.
    strictVisit or not(s.request.isolation and s.sandboxed.indices().exists(i => not(s.sandboxed[i]))) or s.warned,
    // Preflight rejections start nothing.
    preflightReason(s.request) == "none" or attempted == Set(),
    // Isolation stops start nothing afterwards is covered by reason/Stop flow.
  }

  // Regression: ordinary step in a mixed chain still uses the command (marker path).
  run ordinaryCommandProceedsTest = start(ordinary).then(preflight).then(pick).then(attempt).then(succeed)
    .expect(s.attempts == [command] and diagram.state == "Done" and safety)
  // Strict required step skips the command and runs the isolated SDK candidate.
  run requiredSkipsCommandTest = start(required).then(preflight).then(pick).then(pick).then(attempt)
    .expect(s.attempts == [sdk] and s.sandboxed == [true] and safety)
  // Host without Bubblewrap on the strict path: stop before any agent starts.
  run strictHostUnavailableStopsTest = start({ ...required, bwrapAvailable: false })
    .then(preflight).then(pick).then(pick).then(attempt)
    .expect(s.attempts == [] and s.reason == "isolation unavailable on host" and safety)
  // Isolation init failure: the agent never starts; the step stops.
  run strictInitFailureStopsTest = start(required).then(preflight).then(pick).then(pick).then(initFailure)
    .expect(s.attempts == [] and s.reason == "isolation init failed" and safety)
  // SDK candidate disabled by window/cooldown: stop, never fall to the command.
  run requiredNoSdkAvailableTest = start({ ...required, window: Set(sdk) })
    .then(preflight).then(pick).then(pick).then(pick)
    .expect(s.attempts == [] and s.reason == "no isolatable candidate available" and safety)
  run requiredCooldownTest = start({ ...required, cooldown: Set(sdk) })
    .then(preflight).then(pick).then(pick).then(pick)
    .expect(s.attempts == [] and diagram.state == "Stop" and safety)
  // No SDK candidate at all: rejected before anything starts.
  run requiredCommandOnlyChainTest = start({ ...required, chain: [command] }).then(preflight)
    .expect(s.reason == "configuration: no isolatable candidate" and s.attempts == [] and safety)
  // A safe SDK refusal advances but skips the command, then stops.
  run requiredSdkRefusalNeverReachesCommandTest = start({ ...required, chain: [sdk, command] })
    .then(preflight).then(pick).then(attempt).then(failWith("sdk refused safely"))
    .then(pick).then(pick)
    .expect(s.attempts == [sdk] and s.reason == "no isolatable candidate available" and safety)
  // Unchanged lenient contract: SDK-only object chain warns and runs unconfined.
  run sdkOnlyObjectChainWarnsTest = start({ ...required, chain: [sdk, sdkTail], bwrapAvailable: false })
    .then(preflight).then(pick).then(attempt)
    .expect(s.attempts == [sdk] and s.sandboxed == [false] and s.warned and safety)
  // Unchanged lenient contract: SDK-only object chain isolates when available.
  run sdkOnlyCompatibleTest = start({ ...required, chain: [sdk, sdkTail] }).then(preflight).then(pick).then(attempt)
    .expect(s.attempts == [sdk] and s.sandboxed == [true] and safety)
  // Unchanged lenient contract: legacy single command warns and runs unconfined.
  run legacyCommandCompatibleTest = start({ ...required, objects: false, chain: [command] })
    .then(preflight).then(pick).then(attempt)
    .expect(s.attempts == [command] and s.sandboxed == [false] and s.warned and safety)
  // Unchanged lenient contract: legacy single sdk warns and runs unconfined.
  run legacySdkWarnsTest = start({ ...required, objects: false, chain: [sdk], bwrapAvailable: false })
    .then(preflight).then(pick).then(attempt)
    .expect(s.attempts == [sdk] and s.sandboxed == [false] and s.warned and safety)
  // Unchanged: other required SDK tools still reject command candidates.
  run sdkToolsStillRejectedTest = start({ ...ordinary, sdkTools: true }).then(preflight)
    .expect(s.reason == "configuration: required SDK tools" and s.attempts == [] and safety)
  // Compat (the rev2 counterexample): mixed origin, but the step override
  // narrowed the effective chain to a single jcode model. Lenient: on a host
  // without Bubblewrap the pre-#947 warning path is preserved.
  run narrowedSdkOverrideLenientTest = start({ ...required, chain: [sdk], bwrapAvailable: false })
    .then(preflight).then(pick).then(attempt)
    .expect(s.attempts == [sdk] and s.sandboxed == [false] and s.warned and safety)
  // Same narrowing on a host with Bubblewrap still isolates.
  run narrowedSdkOverrideIsolatesTest = start({ ...required, chain: [sdk] })
    .then(preflight).then(pick).then(attempt)
    .expect(s.attempts == [sdk] and s.sandboxed == [true] and safety)
  // Non-escape: mixed origin narrowed to a single command outcome on a
  // command-default executor stays strict; pre-#947 rejected this outright,
  // so the step stops with a reason instead of running unconfined.
  run narrowedCommandOverrideNoEscapeTest = start({ ...required, chain: [command], objects: true })
    .then(preflight)
    .expect(s.reason == "configuration: no isolatable candidate" and s.attempts == [] and safety)
  // An ordinary (non-required) step may still use a narrowed command.
  run narrowedCommandOrdinaryProceedsTest = start({ ...ordinary, chain: [command], objects: true })
    .then(preflight).then(pick).then(attempt).then(succeed)
    .expect(s.attempts == [command] and diagram.state == "Done" and safety)
  // Counterexample guard: a strict required visit cannot reach Ready on the command.
  run rejectRequiredCommandReadyTest = start(required).then(preflight).then(pick)
    .then(attempt).fail()
  // Counterexample guard: a strict required visit cannot attempt unconfined.
  run rejectStrictUnconfinedTest = start({ ...required, bwrapAvailable: false })
    .then(preflight).then(pick).then(pick).then(attempt)
    .then(emit).fail()
}
