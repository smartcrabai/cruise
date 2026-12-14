// #157: `retry.devin_prompt_limit_resend`, an opt-in that lets a Devin ACP
// `session/prompt` refused for a usage limit move to the next fallback candidate.
//
// Ground truth and observation are kept apart. Truth (`executed`) is what Devin
// did and Cruise cannot see; the decision reads only observations:
//   - `quiet`: a fresh, non-resumed session whose turn showed no activity
//     (output, permission or tool request, other notification, bridge
//     `tools/call`) and no cancel before the error (`devin/mod.rs` run_turn);
//   - `err`: the response error, classified by the existing
//     `retry::classify_retryable` (usage-limit wording = RateLimit; bare -32010
//     `unavailable` / `retryable` is not a limit).
// Notifications can be lost or late, so `executed` with `quiet` is possible:
// the prompt is NEVER recorded as unsent. The opt-in is the workflow's explicit
// acceptance that the request can execute twice; without it every sent prompt
// keeps the replay barrier.
module devin_prompt_limit_resend {
  type Err = UsageLimit | Unavailable32010 | Auth | Cancelled | NoErr
  type Phase = Running | Succeeded | Failed
  type Stop = NoStop | Barrier | GaveUp | NotRetryable
  type Diagram = { state: str, via: str }

  pure val N = 3 // 0 devin/primary, 1 devin/spare, 2 jcode/spare

  type Attempt = { executed: bool, activity: bool, err: Err }

  type State = {
    optIn: bool,
    phase: Phase,
    stop: Stop,
    idx: int,
    budget: int,
    fallbackOn: bool,
    resumed: bool,
    cooling: Set[int],
    prompts: int,
    switches: int,
    sameModelResends: int,
    replayAfterSent: bool,     // truth: a prompt was re-sent after one was sent
    replayAfterActivity: bool, // a prompt was re-sent after observed activity
    resendOnNonLimit: bool,    // a prompt was re-sent for an error that is not a usage limit
    resumedWith: Set[int],     // candidate whose saved session id an attempt resumed
    replayBlocked: bool,       // final error carries PromptReplayBlocked
    realSessions: int,
  }
  var s: State
  var diagram: Diagram

  // Observation consistency: observed activity implies Devin did something.
  pure def consistent(a: Attempt): bool = a.activity implies a.executed

  pure def nextUsable(st: State): int =
    (st.idx + 1).to(N - 1).filter(j => not(st.cooling.contains(j))).fold(N, (m, j) => if (j < m) j else m)

  // StreamChunk::PromptLimit: Devin candidate, usage limit, quiet, fresh.
  pure def promptLimit(st: State, a: Attempt): bool =
    st.idx < 2 and a.err == UsageLimit and not(a.activity) and not(st.resumed)

  pure def node(st: State): str =
    if (st.phase == Running)
      if (st.idx == 0) "devin/primary" else if (st.idx == 1) "devin/spare" else "jcode/spare"
    else if (st.phase == Succeeded)
      if (st.replayAfterSent) "Succeeded after accepted resend" else "Succeeded"
    else if (st.stop == Barrier) "Stop at RetryBarrier (original error)"
    else if (st.stop == GaveUp) "Stop: original error, no same-model resend"
    else "Stop: not retryable"

  pure def via(st: State, a: Attempt): str =
    if (a.err == NoErr) "end_turn"
    else if (a.err == UsageLimit)
      if (not(st.optIn)) "opt-in off: usage limit"
      else if (a.activity) "usage limit after observed activity"
      else if (st.resumed) "usage limit on resumed session"
      else if (a.executed) "quiet usage limit; ran, notice lost"
      else "quiet usage limit; did not run"
    else if (a.err == Unavailable32010) "-32010 unavailable+retryable only"
    else if (a.err == Auth) "auth required"
    else "cancelled"

  pure def initial(optIn: bool, budget: int, fallbackOn: bool, resumed: bool, cooling: Set[int]): State = {
    optIn: optIn, phase: Running, stop: NoStop, idx: 0, budget: budget, fallbackOn: fallbackOn,
    resumed: resumed, cooling: cooling, prompts: 0, switches: 0, sameModelResends: 0,
    replayAfterSent: false, replayAfterActivity: false, resendOnNonLimit: false, resumedWith: Set(), replayBlocked: false,
    realSessions: 0,
  }

  action start(optIn: bool, budget: int, fallbackOn: bool, resumed: bool, cooling: Set[int]): bool = all {
    s' = initial(optIn, budget, fallbackOn, resumed, cooling),
    diagram' = { state: node(initial(optIn, budget, fallbackOn, resumed, cooling)), via: "start" },
  }

  action init = {
    nondet optIn = Bool.oneOf()
    nondet budget = 0.to(2).oneOf()
    nondet fallbackOn = Bool.oneOf()
    nondet resumed = Bool.oneOf()
    nondet cooling = Set(1, 2).powerset().oneOf()
    start(optIn, budget, fallbackOn, resumed, cooling)
  }

  pure def decide(st: State, a: Attempt): State =
    val base = { ...st,
      prompts: st.prompts + 1,
      replayAfterSent: st.replayAfterSent or st.prompts > 0,
      // The input resume id targets the primary only (`resume_for` filters by
      // SDK and a switch never forwards the refused attempt's session id).
      resumedWith: if (st.resumed and st.idx == 0) st.resumedWith.union(Set(0)) else st.resumedWith,
    }
    if (a.err == NoErr) { ...base, phase: Succeeded }
    else if (a.err == Auth or a.err == Cancelled) { ...base, phase: Failed, stop: NotRetryable, replayBlocked: true }
    else if (not(st.optIn and promptLimit(st, a))) { ...base, phase: Failed, stop: Barrier, replayBlocked: true }
    else
      val nxt = nextUsable(st)
      if (st.budget > 0 and st.fallbackOn and nxt < N)
        // Existing RateLimit switch: cool the refused model, fresh budget.
        { ...base, idx: nxt, switches: st.switches + 1, cooling: st.cooling.union(Set(st.idx)),
          replayAfterActivity: st.replayAfterActivity or a.activity,
          resendOnNonLimit: st.resendOnNonLimit or a.err != UsageLimit }
      else
        // No same-model resend for a sent prompt; the error stays replay-blocked.
        { ...base, phase: Failed, stop: GaveUp, replayBlocked: true }

  action respond(a: Attempt): bool = all {
    s.phase == Running,
    consistent(a),
    s.idx < 2 or a.err != UsageLimit,
    val after = decide(s, a)
    all { s' = after, diagram' = { state: node(after), via: via(s, a) } },
  }

  action stutter = all { s.phase != Running, s' = s, diagram' = diagram }

  action step = {
    nondet executed = Bool.oneOf()
    nondet activity = Bool.oneOf()
    nondet err = Set(UsageLimit, Unavailable32010, Auth, Cancelled, NoErr).oneOf()
    any { respond({ executed: executed, activity: activity, err: err }), stutter }
  }

  // --- invariants ------------------------------------------------------------
  // Without the opt-in no sent prompt is ever re-sent (the c2ae966 contract).
  val invDefaultNoResend = not(s.optIn) implies (not(s.replayAfterSent) and s.switches == 0)
  // A resend never follows observed activity.
  val invNoResendAfterActivity = not(s.replayAfterActivity)
  // -32010 / unavailable / retryable alone never resends.
  val invOnlyUsageLimitResends = not(s.resendOnNonLimit)
  val invNoSameModelResend = s.sameModelResends == 0
  val invGated = (not(s.fallbackOn) or s.budget == 0 or s.resumed) implies s.switches == 0
  // Each resend consumed one configured candidate; order only moves forward.
  val invOrder = 0 <= s.idx and s.idx < N and s.switches <= s.idx and s.prompts <= s.switches + 1
  // Only the primary ever resumes, and only the caller's own id.
  val invNoSessionCrossing = s.resumedWith.subseteq(Set(0))
  val invTerminal = (s.phase == Failed) iff (s.stop != NoStop)
  val invFailedBlocksReplay = s.phase == Failed implies s.replayBlocked
  val invNoRealSession = s.realSessions == 0
  val safety = invDefaultNoResend and invNoResendAfterActivity and invOnlyUsageLimitResends and invNoSameModelResend and invGated
    and invOrder and invNoSessionCrossing and invTerminal and invFailedBlocksReplay and invNoRealSession

  pure val QUIET_RAN = { executed: true, activity: false, err: UsageLimit }
  pure val QUIET_IDLE = { executed: false, activity: false, err: UsageLimit }
  pure val AFTER_ACTIVITY = { executed: true, activity: true, err: UsageLimit }
  pure val BARE_32010 = { executed: false, activity: false, err: Unavailable32010 }
  pure val OK = { executed: true, activity: true, err: NoErr }

  // --- witnesses -------------------------------------------------------------
  // Default off: the quiet usage limit stops at the barrier.
  run defaultKeepsBarrierTest = start(false, 2, true, false, Set())
    .then(respond(QUIET_IDLE))
    .expect(s.stop == Barrier and s.switches == 0 and s.prompts == 1 and safety)

  // Opt-in: one switch to the next candidate; the earlier prompt may have run
  // (notice lost), which is the accepted double execution.
  run optInSwitchesOnceTest = start(true, 2, true, false, Set())
    .then(respond(QUIET_RAN)).then(respond(OK))
    .expect(s.phase == Succeeded and s.idx == 1 and s.switches == 1 and s.prompts == 2
      and s.replayAfterSent and s.cooling == Set(0) and s.resumedWith == Set() and safety)

  // Opt-in skips a cooling candidate and keeps order.
  run optInSkipsCoolingTest = start(true, 2, true, false, Set(1))
    .then(respond(QUIET_IDLE)).then(respond(OK))
    .expect(s.phase == Succeeded and s.idx == 2 and s.switches == 1 and safety)

  // Chain end: the jcode spare cannot answer with a Devin prompt limit, and a
  // second Devin refusal without a next candidate stops with the original error.
  run optInExhaustedStopsTest = start(true, 2, true, false, Set(2))
    .then(respond(QUIET_IDLE)).then(respond(QUIET_IDLE))
    .expect(s.stop == GaveUp and s.switches == 1 and s.sameModelResends == 0 and s.replayBlocked and safety)

  // Opt-in, but no candidate / fallback off / budget 0: original error, no resend.
  run optInNoCandidateStopsTest = start(true, 2, true, false, Set(1, 2))
    .then(respond(QUIET_IDLE))
    .expect(s.stop == GaveUp and s.switches == 0 and s.prompts == 1 and safety)
  run optInFallbackDisabledStopsTest = start(true, 2, false, false, Set())
    .then(respond(QUIET_IDLE))
    .expect(s.stop == GaveUp and s.switches == 0 and safety)
  run optInZeroBudgetStopsTest = start(true, 0, true, false, Set())
    .then(respond(QUIET_IDLE))
    .expect(s.stop == GaveUp and s.switches == 0 and safety)

  // Opt-in negatives that keep the barrier.
  run optInAfterActivityKeepsBarrierTest = start(true, 2, true, false, Set())
    .then(respond(AFTER_ACTIVITY))
    .expect(s.stop == Barrier and s.switches == 0 and safety)
  run optInResumedKeepsBarrierTest = start(true, 2, true, true, Set())
    .then(respond(QUIET_IDLE))
    .expect(s.stop == Barrier and s.switches == 0 and s.resumedWith == Set(0) and safety)
  run optInBare32010KeepsBarrierTest = start(true, 2, true, false, Set())
    .then(respond(BARE_32010))
    .expect(s.stop == Barrier and s.switches == 0 and safety)
  run optInAuthStopsTest = start(true, 2, true, false, Set())
    .then(respond({ executed: false, activity: false, err: Auth }))
    .expect(s.stop == NotRetryable and s.switches == 0 and safety)
  run optInCancelStopsTest = start(true, 2, true, false, Set())
    .then(respond({ executed: true, activity: false, err: Cancelled }))
    .expect(s.stop == NotRetryable and s.switches == 0 and safety)
}
