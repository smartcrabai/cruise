// #136: one held `devin acp` process + ACP session serving several sequential
// Cruise turns (Ask/Verify/plan revise within one Cruise process), with a private
// per-session Cruise MCP tool bridge, enforced permission mode, and runtime
// capability gating before any session/prompt. Cross-process resume: when the
// resume id is not held in-process, the host uses session/resume or session/load
// if advertised; without the capability a non-strict request starts a fresh
// session rebuilt from Cruise artifacts, while a strict (conversation-preserving
// Verify) request fails before any prompt.
module devin_acp_host {
  type Phase = Spawning | Initializing | CreatingSession | Gating | Idle | Prompting | Cancelling | Closing | Exited
  type Decision = NoDecision | Allow | Reject

  pure val MAX_TURNS = 3

  type State = {
    phase: Phase,
    devinAlive: bool,
    bridgeListening: bool,   // Cruise-side socket for the private MCP bridge
    bridgeProbed: bool,      // same authenticated bridge connection: initialize answered, then notifications/initialized (tools/list not required)
    requiredResult: bool,    // a required Cruise tool returned a result in the current turn
    needTools: bool,         // this Cruise session needs Cruise tools (skip_step, plan, ask_user, pr metadata)
    capsOk: bool,            // initialize/session/new advertise every capability the request needs
    modeSafe: bool,          // currentModeId is a prompting mode (never bypass)
    turns: int,              // session/prompt calls sent on this session
    barrier: bool,           // replay barrier for the current Cruise attempt
    lastDecision: Decision,
    lastRequestDenied: bool, // policy (config deny rules + kind table) says deny
    pendingToolCall: bool,   // full tool_call update available for correlation
    lastRequestCorrelated: bool, // the last permission request had that full call
    allowAlwaysUsed: bool,
    failed: bool,
    crossProcess: bool,      // resume id exists but is NOT held in-process (daemon restart, later `cruise run`)
    strictResume: bool,      // conversation-preserving Verify requested for that resume
    resumeCap: bool,         // session/resume or session/load advertised by Devin
    freshRebuilt: bool,      // current session was started fresh, rebuilt from Cruise artifacts
  }
  var s: State

  pure def initState(nt: bool, xproc: bool, strict: bool): State = {
    phase: Spawning, devinAlive: false, bridgeListening: false, bridgeProbed: false,
    needTools: nt, capsOk: false, modeSafe: false, turns: 0, barrier: false,
    lastDecision: NoDecision, lastRequestDenied: false, allowAlwaysUsed: false, failed: false,
    pendingToolCall: false, lastRequestCorrelated: false,
    crossProcess: xproc, strictResume: strict, resumeCap: false, freshRebuilt: false,
    requiredResult: false,
  }
  pure def torn(st: State, isFailure: bool): State =
    { ...st, phase: Exited, devinAlive: false, bridgeListening: false, failed: isFailure }

  action start(nt: bool, xproc: bool, strict: bool): bool = s' = initState(nt, xproc, strict)
  action init = {
    nondet nt = Bool.oneOf()
    nondet xproc = Bool.oneOf()
    nondet strict = Bool.oneOf()
    start(nt, xproc, strict)
  }

  // Bridge socket is bound BEFORE devin starts, so session/new can reference it.
  action spawnWith(ok: bool): bool = all {
    s.phase == Spawning,
    if (ok) s' = { ...s, phase: Initializing, devinAlive: true, bridgeListening: s.needTools }
    else s' = torn(s, true),
  }
  action spawn = { nondet ok = Bool.oneOf(); spawnWith(ok) }

  action initializeWith(ok: bool, caps: bool, rcap: bool): bool = all {
    s.phase == Initializing, s.devinAlive,
    if (ok) s' = { ...s, phase: CreatingSession, capsOk: caps, resumeCap: rcap }
    else s' = torn(s, true),
  }
  action initialize = {
    nondet ok = Bool.oneOf()
    nondet caps = Bool.oneOf()
    nondet rcap = Bool.oneOf()
    initializeWith(ok, caps, rcap)
  }

  // A strict resume request without any resume/load capability fails before any
  // prompt. A non-strict one starts a fresh session rebuilt from Cruise artifacts.
  pure def strictNoCap(st: State): bool =
    st.crossProcess and st.strictResume and not(st.resumeCap)

  // session/new {cwd, mcpServers:[cruise bridge?, user stdio servers]} (or
  // session/resume / session/load across processes); then set_mode to a prompting mode.
  action sessionNewWith(ok: bool, modeOk: bool, probed: bool): bool = all {
    s.phase == CreatingSession, s.devinAlive,
    if (strictNoCap(s)) s' = torn(s, true)
    else if (ok) s' = { ...s, phase: Gating, modeSafe: modeOk,
      bridgeProbed: (s.needTools and probed),
      freshRebuilt: (s.crossProcess and not(s.resumeCap)) }
    else s' = torn(s, true),
  }
  action sessionNew = {
    nondet ok = Bool.oneOf()
    nondet modeOk = Bool.oneOf()
    nondet probed = Bool.oneOf()
    sessionNewWith(ok, modeOk, probed)
  }

  // Capability gate: explicit error before any prompt when something required is missing.
  action gate = all {
    s.phase == Gating,
    if (s.capsOk and s.modeSafe and (not(s.needTools) or s.bridgeProbed))
      s' = { ...s, phase: Idle }
    else s' = torn(s, true),
  }

  // A Cruise turn: send one session/prompt on the held session; barrier for this attempt.
  action sendPrompt = all {
    s.phase == Idle, s.devinAlive, s.turns < MAX_TURNS,
    s' = { ...s, phase: Prompting, turns: s.turns + 1, barrier: true },
  }

  // Devin can redact session/request_permission to the tool-call id. The host
  // correlates it with the full tool_call session update; without that input
  // the request is unidentifiable and rejected.
  action observeToolCall = all {
    s.phase == Prompting, not(s.pendingToolCall),
    s' = { ...s, pendingToolCall: true },
  }

  // session/request_permission: never allow a denied request, never allow_always.
  action permissionRequestWith(denied: bool): bool = all {
    s.phase == Prompting, s.pendingToolCall,
    s' = { ...s, lastRequestDenied: denied, pendingToolCall: false,
      lastRequestCorrelated: true,
      lastDecision: if (denied) Reject else Allow },
  }
  action permissionRequest = { nondet denied = Bool.oneOf(); permissionRequestWith(denied) }

  action unobservedPermissionRequest = all {
    s.phase == Prompting, not(s.pendingToolCall),
    s' = { ...s, lastRequestDenied: true, lastRequestCorrelated: false,
      lastDecision: Reject },
  }

  // Agent switches itself to bypass (current_mode_update): treat as policy breach -> cancel turn.
  action modeEscape = all {
    s.phase == Prompting,
    s' = { ...s, modeSafe: false, phase: Cancelling },
  }

  // Turn finished with stopReason; session stays held for the next Cruise turn (if mode still safe).
  action requiredToolResult = all {
    s.phase == Prompting, s.needTools, s.bridgeProbed, s.bridgeListening,
    s' = { ...s, requiredResult: true },
  }

  // A turn that needs Cruise tools completes only with a tool result; otherwise it fails.
  action turnDone = all {
    s.phase == Prompting,
    if (s.needTools and not(s.requiredResult)) s' = torn(s, true)
    else s' = { ...s, phase: Idle, barrier: false, requiredResult: false, pendingToolCall: false },
  }

  action cruiseCancel = all {
    s.phase == Prompting,
    s' = { ...s, phase: Cancelling },
  }

  // session/cancel then settle (stopReason cancelled) or timeout-kill; either way the host is torn down.
  action cancelSettles = all { s.phase == Cancelling, s' = torn(s, true) }

  // Devin crash at any live phase.
  action devinDies = all {
    s.devinAlive, s.phase != Exited, s.phase != Closing,
    s' = torn(s, true),
  }

  // Cruise session ends (or idle reap): session/close iff advertised, close stdin, kill, close bridge.
  action release = all { s.phase == Idle, s' = { ...s, phase: Closing } }
  action closeDone = all { s.phase == Closing, s' = torn(s, s.failed) }

  action stutter = all { s.phase == Exited, s' = s }

  action step = any {
    spawn, initialize, sessionNew, gate, sendPrompt, observeToolCall, permissionRequest,
    unobservedPermissionRequest, modeEscape,
    requiredToolResult, turnDone, cruiseCancel, cancelSettles, devinDies, release, closeDone, stutter,
  }

  // Safety
  val promptOnlyAfterGate = s.turns > 0 implies (s.capsOk and (not(s.needTools) or s.bridgeProbed))
  val promptOnlyInSafeMode = s.phase == Prompting implies s.modeSafe
  val deniedNeverAllowed = s.lastRequestDenied implies s.lastDecision != Allow
  val unobservedNeverAllowed = not(s.lastRequestCorrelated) implies s.lastDecision != Allow
  val neverAllowAlways = not(s.allowAlwaysUsed)
  val noOrphans = s.phase == Exited implies (not(s.devinAlive) and not(s.bridgeListening))
  val bridgeOnlyWhenNeeded = s.bridgeListening implies s.needTools
  val barrierWhileInFlight = (s.phase == Prompting) implies s.barrier
  val boundedTurns = s.turns <= MAX_TURNS
  val strictResumeNeverFresh = not(s.strictResume and s.freshRebuilt)
  val safety = promptOnlyAfterGate and promptOnlyInSafeMode and deniedNeverAllowed
    and unobservedNeverAllowed and neverAllowAlways and noOrphans and bridgeOnlyWhenNeeded
    and barrierWhileInFlight and boundedTurns and strictResumeNeverFresh

  // Composed successful boot: spawn, initialize, session establish, capability gate.
  action bootWith(nt: bool, xproc: bool, strict: bool, caps: bool, rcap: bool): bool =
    start(nt, xproc, strict).then(spawnWith(true)).then(initializeWith(true, caps, rcap))
      .then(sessionNewWith(true, true, true)).then(gate)

  // Witness: several sequential Cruise turns reuse one held ACP session.
  run multiTurnReuseTest = bootWith(false, false, false, true, false)
    .then(sendPrompt).then(turnDone).then(sendPrompt).then(turnDone)
    .expect(s.turns == 2 and s.phase == Idle and not(s.barrier) and safety)

  // Witness: a tool-enabled turn runs after a successful bridge probe.
  run toolTurnAfterProbeTest = bootWith(true, false, false, true, false)
    .then(sendPrompt).then(observeToolCall).then(permissionRequestWith(false)).then(requiredToolResult).then(turnDone)
    .expect(s.turns == 1 and s.needTools and s.bridgeProbed and s.lastDecision == Allow and safety)

  // Witness: a tool-enabled turn without a tool result fails instead of completing.
  run toolTurnWithoutResultFailsTest = bootWith(true, false, false, true, false)
    .then(sendPrompt).then(turnDone)
    .expect(s.phase == Exited and s.failed and s.turns == 1 and safety)

  // Witness: a denied permission request is rejected, never allowed.
  run deniedRejectedTest = bootWith(false, false, false, true, false)
    .then(sendPrompt).then(observeToolCall).then(permissionRequestWith(true)).then(turnDone)
    .expect(s.lastRequestDenied and s.lastDecision == Reject and safety)

  // Witness: a redacted permission request without the full tool call is rejected.
  run unobservedPermissionRejectedTest = bootWith(false, false, false, true, false)
    .then(sendPrompt).then(unobservedPermissionRequest).then(turnDone)
    .expect(not(s.lastRequestCorrelated) and s.lastDecision == Reject and safety)

  // Witness: a capability gate failure tears down before any prompt.
  run gateFailureNoPromptTest = start(false, false, false)
    .then(spawnWith(true)).then(initializeWith(true, false, false))
    .then(sessionNewWith(true, true, true)).then(gate)
    .expect(s.phase == Exited and s.turns == 0 and s.failed and safety)

  // Witness: an unprobed bridge fails the gate when tools are needed.
  run unprobedBridgeGateFailureTest = start(true, false, false)
    .then(spawnWith(true)).then(initializeWith(true, true, false))
    .then(sessionNewWith(true, true, false)).then(gate)
    .expect(s.phase == Exited and s.turns == 0 and s.failed and safety)

  // Witness: a mid-turn escape to a non-prompting mode cancels and tears down.
  run modeEscapeCancelsTest = bootWith(false, false, false, true, false)
    .then(sendPrompt).then(modeEscape).then(cancelSettles)
    .expect(s.phase == Exited and s.failed and s.turns == 1 and safety)

  // Witness: cross-process strict resume with an advertised capability prompts
  // on the resumed session, never on a fresh rebuild.
  run crossProcessResumeTest = start(false, true, true)
    .then(spawnWith(true)).then(initializeWith(true, true, true))
    .then(sessionNewWith(true, true, true)).then(gate)
    .then(sendPrompt).then(turnDone)
    .expect(not(s.freshRebuilt) and s.turns == 1 and safety)

  // Witness: cross-process non-strict resume without capability rebuilds fresh.
  run nonStrictFreshRebuildTest = bootWith(false, true, false, true, false)
    .then(sendPrompt).then(turnDone)
    .expect(s.crossProcess and not(s.resumeCap) and s.freshRebuilt and s.turns == 1 and safety)

  // Witness: cross-process strict resume without capability fails before any prompt.
  run strictResumeNoCapFailsTest = start(false, true, true)
    .then(spawnWith(true)).then(initializeWith(true, true, false))
    .then(sessionNewWith(true, true, true))
    .expect(s.phase == Exited and s.turns == 0 and s.failed and not(s.freshRebuilt) and safety)

  // Counterexamples rejected by the actual transition guards, not alternate implementations.
  run rejectPromptBeforeGateTest = start(false, false, false)
    .then(spawnWith(true)).then(initializeWith(true, true, true))
    .then(sessionNewWith(true, true, true)).then(sendPrompt).fail()
  run rejectPromptAfterReleaseTest = bootWith(false, false, false, true, false)
    .then(release).then(sendPrompt).fail()
  run rejectFourthTurnTest = bootWith(false, false, false, true, false)
    .then(sendPrompt).then(turnDone).then(sendPrompt).then(turnDone)
    .then(sendPrompt).then(turnDone).then(sendPrompt).fail()
}
