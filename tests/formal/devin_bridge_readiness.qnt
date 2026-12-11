// #136: readiness of the private Cruise MCP bridge for one Devin ACP session,
// kept as three separate facts:
//   1. connection readiness: the same authenticated bridge connection of THIS
//      session completed MCP `initialize` (server replied) and then received
//      `notifications/initialized` (MCP 2025-11-25 lifecycle);
//   2. listing: a `tools/list` exchange (informational; MCP clients may list
//      lazily, and real Devin 3000.17.16 did not list before the prompt);
//   3. completion: a required Cruise tool ran and its handler returned a result
//      during the prompted turn.
// Only (1) unlocks a prompt that needs Cruise tools; only (3) completes a turn
// whose purpose requires a tool. `server/discover` (-32601), a bare connection,
// a skip-only fallback, a stale generation, or a reply after cancel/close never
// counts as (1).
// Unchanged and abstracted as `gateOk`: ACP version, permission mode pin, and the
// model/thought_level/speed gate.
module devin_bridge_readiness {
  type Phase = Gating | Prompting | Completed | Failed | Exited
  type Need = NoTools | SkipOnly | Required

  pure val MAX_GEN = 2

  type State = {
    phase: Phase,
    need: Need,
    gateOk: bool,          // ACP version + mode + model/thought_level/speed checks passed
    gen: int,              // bridge generation (per-session listener + token)
    bridgeOpen: bool,      // listener of `gen` accepts and serves frames
    connAuth: bool,        // an authenticated connection of `gen` exists
    initAnswered: bool,    // `initialize` answered on that connection
    ready: bool,           // `notifications/initialized` after initialize, same connection, same gen
    listed: bool,          // `tools/list` answered (informational only)
    timedOut: bool,        // probe deadline (unchanged 30 s) elapsed while gating
    readyAtGate: bool,     // gate decided with `ready` true
    markerOnly: bool,      // skip-only fallback: bridge stopped, NO_CHANGES marker only
    prompts: int,          // session/prompt sent
    requiredResult: bool,  // a required tool handler returned a result in this turn
    sessionClosed: bool,   // session/close sent (and the bridge torn down)
  }
  var s: State

  pure def initState(need: Need, gateOk: bool): State = {
    phase: Gating, need: need, gateOk: gateOk, gen: 1, bridgeOpen: need != NoTools,
    connAuth: false, initAnswered: false, ready: false, listed: false, timedOut: false,
    readyAtGate: false, markerOnly: false, prompts: 0, requiredResult: false,
    sessionClosed: false,
  }

  action start(need: Need, gateOk: bool): bool = s' = initState(need, gateOk)
  action init = {
    nondet need = Set(NoTools, SkipOnly, Required).oneOf()
    nondet gateOk = Bool.oneOf()
    start(need, gateOk)
  }

  // Every bridge frame carries the generation it was issued for. Frames of an
  // older generation, or arriving after the bridge closed, are ignored.
  pure def live(st: State, g: int): bool = st.bridgeOpen and g == st.gen

  // The child dials the listener with the per-session token. A wrong token or a
  // stale generation closes the connection without a reply.
  action authConnect(g: int, tokenOk: bool): bool = all {
    live(s, g), tokenOk, not(s.connAuth),
    s' = { ...s, connAuth: true },
  }

  // `server/discover` is answered with -32601 and changes nothing.
  action discover(g: int): bool = all { live(s, g), s.connAuth, s' = s }

  action initialize(g: int): bool = all {
    live(s, g), s.connAuth, not(s.initAnswered),
    s' = { ...s, initAnswered: true },
  }

  // The child forwards a `ready` frame only for `notifications/initialized`
  // after it answered `initialize` on the same connection.
  action initialized(g: int): bool = all {
    live(s, g), s.initAnswered, not(s.ready),
    s' = { ...s, ready: true },
  }

  action toolsList(g: int): bool = all {
    live(s, g), s.connAuth, s' = { ...s, listed: true },
  }

  action timeout = all { s.phase == Gating, not(s.timedOut), s' = { ...s, timedOut: true } }

  pure def tornDown(st: State, ph: Phase): State =
    { ...st, phase: ph, bridgeOpen: false, sessionClosed: true }

  // Gate: decides once, when the bridge is ready, when the deadline passed, or at
  // once when no tool is offered. Readiness never waits for `tools/list`.
  action gate = all {
    s.phase == Gating,
    s.need == NoTools or s.ready or s.timedOut,
    if (not(s.gateOk)) s' = tornDown(s, Failed)
    else if (s.need == NoTools or s.ready)
      s' = { ...s, phase: Prompting, readyAtGate: s.ready, prompts: s.prompts + 1 }
    else if (s.need == SkipOnly)
      // Existing plain-text fallback; reported as "bridge not ready", never as ready.
      s' = { ...s, phase: Prompting, bridgeOpen: false, markerOnly: true, prompts: s.prompts + 1 }
    else s' = tornDown(s, Failed),
  }

  // Cancel or close before the turn ends: one bounded session/close, bridge torn
  // down; nothing afterwards can revive readiness.
  action cancel = all {
    s.phase == Gating or s.phase == Prompting,
    s' = tornDown(s, Failed),
  }

  action requiredToolCall(g: int, handlerOk: bool): bool = all {
    s.phase == Prompting, s.need == Required, live(s, g), s.ready,
    s' = { ...s, requiredResult: s.requiredResult or handlerOk },
  }

  action turnEnd = all {
    s.phase == Prompting,
    if (s.need == Required and not(s.requiredResult)) s' = tornDown(s, Failed)
    else s' = { ...s, phase: Completed },
  }

  action close = all {
    s.phase == Completed or s.phase == Failed,
    s' = tornDown(s, Exited),
  }

  // A reconnect would need a new session and a new generation; within one
  // session Cruise never rebinds, so `gen` only grows through `rebind` below,
  // which is allowed only after teardown and leaves this session's phase final.
  action rebind = all {
    s.phase == Exited, s.gen < MAX_GEN,
    s' = { ...s, gen: s.gen + 1 },
  }

  action stutter = all { s' = s }

  action step = {
    nondet g = 1.to(MAX_GEN).oneOf()
    nondet tokenOk = Bool.oneOf()
    nondet handlerOk = Bool.oneOf()
    any {
      authConnect(g, tokenOk), discover(g), initialize(g), initialized(g), toolsList(g),
      timeout, gate, cancel, requiredToolCall(g, handlerOk), turnEnd, close, rebind, stutter,
    }
  }

  // Safety
  val readyNeedsLifecycle = s.ready implies (s.connAuth and s.initAnswered)
  val promptNeedsGate = s.prompts > 0 implies s.gateOk
  val requiredPromptNeedsReady = (s.prompts > 0 and s.need == Required) implies s.readyAtGate
  val readyAtGateIsReal = s.readyAtGate implies s.ready
  val skipFallbackNeverReady = s.markerOnly implies (s.need == SkipOnly and not(s.readyAtGate) and not(s.bridgeOpen))
  val requiredCompletionNeedsResult = (s.phase == Completed and s.need == Required) implies s.requiredResult
  val atMostOnePrompt = s.prompts <= 1
  val closedMeansNoBridge = s.sessionClosed implies not(s.bridgeOpen)
  val noToolsNoBridge = s.need == NoTools implies not(s.connAuth)
  val safety = readyNeedsLifecycle and promptNeedsGate and requiredPromptNeedsReady
    and readyAtGateIsReal and skipFallbackNeverReady and requiredCompletionNeedsResult
    and atMostOnePrompt and closedMeansNoBridge and noToolsNoBridge

  // Witness: the order real Devin used (discover error, initialize, initialized,
  // no tools/list) unlocks a required-tool prompt; the tool result completes it.
  run canonicalOrderWithoutListTest = start(Required, true)
    .then(authConnect(1, true)).then(discover(1)).then(initialize(1)).then(initialized(1))
    .then(gate).then(requiredToolCall(1, true)).then(turnEnd).then(close)
    .expect(s.phase == Exited and s.prompts == 1 and s.readyAtGate and not(s.listed)
      and s.requiredResult and safety)

  // Witness: tools/list after readiness stays informational.
  run listIsInformationalTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(initialized(1)).then(toolsList(1))
    .then(gate)
    .expect(s.phase == Prompting and s.listed and s.readyAtGate and safety)

  // Witness: no connection at all -> required turn fails before any prompt.
  run noConnectionFailsTest = start(Required, true).then(timeout).then(gate)
    .expect(s.phase == Failed and s.prompts == 0 and not(s.bridgeOpen) and safety)

  // Witness: connection + discover + initialize without initialized is not ready.
  run connectedButNotInitializedFailsTest = start(Required, true)
    .then(authConnect(1, true)).then(discover(1)).then(initialize(1)).then(timeout).then(gate)
    .expect(s.phase == Failed and s.prompts == 0 and not(s.ready) and safety)

  // Witness: skip-only keeps the marker fallback, never labelled ready.
  run skipOnlyFallbackTest = start(SkipOnly, true).then(timeout).then(gate).then(turnEnd)
    .expect(s.phase == Completed and s.markerOnly and not(s.readyAtGate) and safety)

  // Witness: skip-only with a ready bridge keeps the bridge (no fallback).
  run skipOnlyReadyKeepsBridgeTest = start(SkipOnly, true)
    .then(authConnect(1, true)).then(initialize(1)).then(initialized(1)).then(gate)
    .expect(s.phase == Prompting and s.bridgeOpen and not(s.markerOnly) and safety)

  // Witness: a required tool without a result never completes the turn.
  run requiredToolWithoutResultFailsTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(initialized(1)).then(gate)
    .then(requiredToolCall(1, false)).then(turnEnd)
    .expect(s.phase == Failed and s.prompts == 1 and not(s.requiredResult) and safety)

  // Witness: the model/mode gate still stops a ready bridge.
  run gateStillAppliesTest = start(Required, false)
    .then(authConnect(1, true)).then(initialize(1)).then(initialized(1)).then(gate)
    .expect(s.phase == Failed and s.prompts == 0 and safety)

  // Witness: cancel while gating closes the session; nothing is prompted.
  run cancelWhileGatingTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(cancel)
    .expect(s.phase == Failed and s.sessionClosed and s.prompts == 0 and safety)

  // Counterexamples rejected by the transition guards.
  run rejectInitializedBeforeInitializeTest = start(Required, true)
    .then(authConnect(1, true)).then(initialized(1)).fail()
  run rejectWrongTokenTest = start(Required, true).then(authConnect(1, false)).fail()
  run rejectRequiredGateWithoutReadyTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(gate).fail()
  run rejectLateInitializedAfterCancelTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(cancel).then(initialized(1)).fail()
  run rejectStaleGenerationTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(cancel).then(close).then(rebind)
    .then(initialized(1)).fail()
  run rejectToolCallAfterCloseTest = start(Required, true)
    .then(authConnect(1, true)).then(initialize(1)).then(initialized(1)).then(gate)
    .then(cancel).then(requiredToolCall(1, true)).fail()
  run rejectSecondPromptTest = start(NoTools, true).then(gate).then(gate).fail()
}
