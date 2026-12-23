# Devin ACP host model specification

This executable contract covers the `sdk: devin` backend host: one held
`devin acp` child process speaking the Agent Client Protocol v1
(newline-delimited JSON-RPC 2.0 over stdio), serving several sequential Cruise
turns on one ACP session, with a private per-session Cruise MCP tool bridge,
an enforced permission mode, a runtime capability gate before any prompt, and
cross-process resume behavior.

`devin_acp_host.qnt` abstracts one Cruise session's host lifecycle:
spawn (bridge socket bound before launch) → initialize → session establishment
(`session/new`, or `session/resume` / `session/load` across processes) plus
`session/set_mode` → capability gate → held Idle ⇄ Prompting with permission
decisions, mode-escape cancellation, crash teardown and release. The bound is
`MAX_TURNS = 3` prompts on the held session.

## Contract map

| Invariant | Meaning and implementation responsibility |
| --- | --- |
| `promptOnlyAfterGate` | No `session/prompt` is ever sent before initialize/session capabilities are confirmed and, when Cruise tools are required, the bridge is ready: on its authenticated connection, Devin's MCP client got the `initialize` answer and then sent `notifications/initialized`. `tools/list` is not part of readiness. A turn whose only tool is `skip_step` does not require the bridge: it keeps the `NO_CHANGES_INTENTIONAL:` marker fallback. The capability gate and the readiness wait live in `src/backend/devin/mod.rs` (the runner); readiness is reported by the bridge child and recorded in `src/backend/devin/bridge.rs`. A turn that needs Cruise tools completes only with a tool result (`requiredResult`); otherwise it fails. |
| `promptOnlyInSafeMode` | A turn is in flight only while `currentModeId` is a prompting mode (`ask` / `accept-edits`), never `bypass`/`dangerous`/`autonomous`. Mode pinning and the runtime `current_mode_update` watch are runner responsibilities in `src/backend/devin/mod.rs`. |
| `deniedNeverAllowed` | A permission request the policy denies is never answered with an allow. The decision itself is a pure function of kind/locations/rawInput and Cruise configuration in `src/backend/devin/policy.rs`; when Devin redacts the request to an id, the runner first correlates it with the full `tool_call` session update and otherwise treats the call as unidentifiable. |
| `unobservedNeverAllowed` | A permission request whose full tool call was not observed is never allowed; it is unidentifiable and fails closed. Correlation and terminal-update eviction are runner responsibilities in `src/backend/devin/mod.rs`. |
| `neverAllowAlways` | `allow_always` is never selected: it would persist approval into Devin configuration. Enforced by `src/backend/devin/policy.rs` never emitting it and the runner never forwarding it. |
| `noOrphans` | Once the host is exited, neither the `devin acp` process nor the bridge listener survives. Teardown ordering (close bridge socket, kill devin, whose MCP children die with it) is a runner responsibility in `src/backend/devin/mod.rs` and `src/backend/devin/bridge.rs`. |
| `bridgeOnlyWhenNeeded` | The private bridge socket exists only for sessions that actually need Cruise tools. Bridge setup lives in `src/backend/devin/bridge.rs`. |
| `barrierWhileInFlight` | While a prompt is in flight the replay barrier for the current Cruise attempt is up: no fallback or retry may replay the turn on another candidate. Mirrors the mixed-backend replay barrier (`mixed_model_backends.qnt`); enforced by the executor wiring around `src/backend/devin/mod.rs`. |
| `boundedTurns` | Prompts on one held session stay within the model bound (multi-turn reuse is finite). |
| `strictResumeNeverFresh` | A strict conversation-preserving Verify resume is never served by a freshly rebuilt session: when the resume id is not held in-process and neither `session/resume` nor `session/load` is advertised, the strict request fails before any prompt, while a non-strict request may continue on a fresh session rebuilt from Cruise-owned artifacts. Resume selection is a runner responsibility in `src/backend/devin/mod.rs`. |

All ten invariants are checked together as `safety` in simulation and in
bounded verification.

## Witnesses (`run` tests)

- `multiTurnReuseTest` — several sequential Cruise turns reuse one held ACP session.
- `toolTurnAfterProbeTest` — a tool-enabled turn runs after the bridge is ready and completes with a tool result.
- `toolTurnWithoutResultFailsTest` — a tool-enabled turn without a tool result fails instead of completing.
- `deniedRejectedTest` — a denied permission request is answered with reject, never allow.
- `unobservedPermissionRejectedTest` — a redacted permission request without the full tool call is rejected.
- `gateFailureNoPromptTest` — a capability gate failure tears down before any prompt.
- `unprobedBridgeGateFailureTest` — tools needed but the bridge never became ready: gate failure, no prompt.
- `modeEscapeCancelsTest` — a mid-turn escape to a non-prompting mode cancels the turn and tears down the host.
- `crossProcessResumeTest` — strict cross-process resume with an advertised capability prompts on the resumed session.
- `nonStrictFreshRebuildTest` — non-strict cross-process resume without capability rebuilds fresh and prompts.
- `strictResumeNoCapFailsTest` — strict cross-process resume without capability fails before any prompt.
- `rejectPromptBeforeGateTest`, `rejectPromptAfterReleaseTest`, `rejectFourthTurnTest` — counterexamples rejected by the actual transition guards.

## Bridge readiness (`devin_bridge_readiness.qnt`)

The host model abstracts readiness as one flag. `devin_bridge_readiness.qnt`
refines it for one session attempt: connection authentication, `initialize`
answered, `notifications/initialized` after it on the same connection and
bridge generation (`ready`), the informational `tools/list` (`listed`), and the
required tool result (`requiredResult`). Its `safety` checks that a prompt needing
Cruise tools is sent only with `ready` at the gate, that a skip-only fallback is
never recorded as ready, that a required-tool turn never completes without a
result, and that nothing after cancel, close, or on a stale generation changes
readiness. Witnesses cover the observed Devin order without `tools/list`, no
connection, initialize only, skip-only fallback, missing required result, and
cancel while gating; `reject*` runs show the guards refuse the out-of-order
notification, a wrong token, a late ready after cancel, a stale generation, a
tool call after close, and a second prompt.

## What is NOT modelled

- **The permission decision table contents** (which kind/location/command is
  allowed in which mode). The decision is a pure function and is covered by
  table-driven unit tests of `src/backend/devin/policy.rs`; the model only
  tracks that a denied request is never allowed and `allow_always` never occurs.
- **Real Devin capabilities**, unconfirmed points U1–U16 of the rev3 design
  report (`initialize` capabilities, mode ids, `mcpServers` honoring, rule
  matching semantics, usage shapes, session storage). The model treats them as
  nondeterministic environment facts (capability advertisement, probe success,
  mode acceptance); only a live Devin capture can settle them.
- **The MCP bridge wire protocol**, token authentication, and the `CruiseTool`
  handler contract; those are covered by bridge unit and integration tests in
  `src/backend/devin/bridge.rs`.
- Real time (probe timeout, idle reap, cancel timeout), NDJSON transport
  details, streaming chunk mapping, usage/cost recording, and exact process
  teardown ordering beyond the orphan-freedom invariant.

This is a bounded executable specification, not a proof of the Rust
implementation or of Devin's actual behavior.

## Run

[`devin_prompt_limit_resend.qnt`](devin_prompt_limit_resend.qnt) models the
decision after a sent prompt is refused for a usage limit. Recognized
housekeeping alone is not proof: the model requires numeric zero counts in
every `agent_stopped` report, at least one such report, no observed activity,
a fresh session, an unchanged working tree, and confirmed process exit. A
proven refusal can switch without the opt-in, or wait for the full positive
reset delay and retry the same model in a fresh session when no switch is
permitted and the configured cap and budget allow it. The default-off
`retry.devin_prompt_limit_resend` only permits a switch for a settled, quiet
refusal without proof, where silent execution is possible.

Its `safety` invariant covers replay evidence, bounded attempts, dispatch,
shared cooldown on eligible rate limits even when replay is blocked, and
terminal reporting. Witnesses distinguish cooldown-aware selection from an
ordinary no-policy scalar, and cover candidate exhaustion notices with the
last failure when available. The suite typechecks the model, runs its
witnesses (seed 157), and simulates 5,000 traces of up to 8 transitions.

From the repository root, with the pinned toolchain (`bash scripts/setup_formal.sh`):

```sh
bash scripts/check_sdk_model_specs.sh
```

For `devin_acp_host.qnt`, the suite typechecks the model, runs all witnesses (seed 136), simulates 1,000
seeded traces of up to 16 transitions against `safety`, and bounded-verifies
`safety` through 10 transitions with the pinned Apalache via
`scripts/formal/verify_quint.cjs`. Reports are retained under
`target/formal-reports/sdk-models.*` together with the other SDK model checks.
No Devin executable, provider credentials, or paid API call is required.
