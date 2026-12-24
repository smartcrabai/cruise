# Formal-first gate and final-check recovery

`quint_formal_first.qnt` models the `formal_methods` gate: draft a Quint model,
show its picture to a person, implement only after approval, then check the
implementation against the approved model before anything is published.

**Status:** implemented. `src/quint_workflow/recovery.rs` has one method for each recovery
action of the model, and `src/application/quint.rs` runs them.

![Flow when the final check finds mismatches, in Japanese](quint_final_recovery.png)

## Recovery design

The final check has two different kinds of failure.

| Result | Model state | What follows |
| --- | --- | --- |
| The check finished and reports mismatches or a failing command | `Mismatches listed`, or `Paused: fix rounds used up` when no round is left | The list (`final-agent.json`) is saved, then a fix starts or a person decides |
| The check itself could not finish, or was given a model other than the approved one (tool, report or workspace error) | `Final verification blocked` | The same check is retried; there is no list and no fix round is used |

**Default: fix the code, ask nobody.** The approved model is assumed right. The AI
fixes the code from the newest list and the final check runs again against the same
approved model.

**Exception: the AI judges the model wrong.** It drafts a changed model and its reason.
The old approval is withdrawn while the proposal is open. The proposal goes through the
usual typecheck, tests and picture, then waits for a person. When in doubt, the AI must
fix the code.

**A person can choose "fix the model" at any time** after the first mismatch, also while
the AI is fixing code or checking. The same review and approval follow.

After approval of a changed model the final check runs directly; main workflow steps do
not run again. If the code must follow the changed model, that check lists it and the AI
fixes the code.

**Fix rounds.** The AI may start at most `maxRounds = 3` fixes, code fixes and model
proposals together, before a person must decide again. Resuming an interrupted fix keeps
the same round and list. Only these human actions renew the rounds:

- "continue for 3 more rounds" after they are used up;
- "fix the code instead" after rejecting a changed model (this fix is the first of the three);
- approving a changed model.

Choosing "fix the model" does not renew them by itself; approving the result does.

**Repository models first.** Each final check, also after a fix or an approved change,
starts at `Resolve repository maintenance`: covered repository models are brought back in
line before the comparison. The diagram leaves these steps out. A rejected or failed
update blocks the check without using a fix round.

**Pauses instead of dead ends.** Both pauses publish nothing, keep the code and the
newest list, survive a restart and wait for a person. The AI cannot leave them.

| Pause | Human choices |
| --- | --- |
| `Paused: fix rounds used up` | Continue for 3 more rounds, or fix the model |
| `Paused: changed model rejected` | Fix the code instead, against the model approved before, or fix the model again |

A session reset stays possible but is no longer needed. Rejecting the *first* model still
ends the run as today, because no code exists yet.

## Safety properties

`invSafety` combines the existing preview and evidence properties with these:

| Property | Promise |
| --- | --- |
| `invGate` | Implementation, checks, fixes, pauses and publication rest on the model a person last approved |
| `invVerified` | A formal run finishes only if the final check compared against that model |
| `invRounds` | The AI starts at most `maxRounds` fixes without a human action, and a run without rounds is paused, not stuck |
| `invInput` | Every fix uses the newest mismatch list |
| `invStops` | Only `PR created` is published; every stop, pause or block publishes nothing |
| `invCodeKept` | Written code is never lost once a check has found mismatches |

Two fields keep these honest. `lastApproved` is written only by the human `approve`
answer, from the picture that was shown. `unattended` counts AI-started fixes separately
from `rounds` and is cleared only by human actions, so renewing `rounds` anywhere else
breaks `invRounds`. `step` also offers the final check rejected, replaced and never-shown
models, and approvals of revisions that were not shown; all must be refused.

## Checks

```sh
bash scripts/setup_formal.sh
bash scripts/check_quint_formal_first.sh
```

The existing CI step runs this script: typecheck, 45 witnesses, 1,000 seeded
executions of up to 16 transitions, a replay against the Rust code, and a PNG drawn
from the witnesses. The replay applies 300 seeded traces of `replayStep` (up to 40
transitions) to `quint_workflow::Run`: every action calls its method and the saved state
must match, and actions the model does not allow must be refused without a change.
`manager_quint_file.qnt` imports this model, so also run
`bash scripts/check_manager_specs.sh` after changing it.

These extra local checks go deeper and are not part of CI. A person can renew the rounds
again and again, so no depth limit covers every run. `quint_formal_first_inductive.qnt`
closes that gap: the start state satisfies the properties, and one step from *any* state
that satisfies them keeps them, so they hold for runs of any length in this model.

```sh
source target/formal-tools/env.sh
Q=../../tests/formal/node_modules/.bin/quint
A='--backend apalache --apalache-version 0.62.1'
cd target/formal-reports  # keeps Apalache's own output out of the repository root
"$Q" run ../../tests/formal/quint_formal_first.qnt --backend typescript --seed 57 \
  --max-samples 20000 --max-steps 40 --invariant invSafety
"$Q" verify ../../tests/formal/quint_formal_first.qnt --invariant invSafety --max-steps 18 $A
"$Q" verify ../../tests/formal/quint_formal_first_inductive.qnt \
  --init firstState --step oneStep --invariant inductive --max-steps 0 $A
"$Q" verify ../../tests/formal/quint_formal_first_inductive.qnt \
  --init anyState --step oneStep --invariant preserved --max-steps 1 $A
```

Quint 0.33.0 and Apalache 0.62.1 found no violation in any of them. Sixteen temporary
one-guard breaks (for example: accept any model, renew rounds without a person, publish
from a pause, discard code on rejection) each made at least one witness fail. The
inductive check also caught all but one: re-running the main workflow after approval is
wasteful, not unsafe.

The picture is in Japanese for its approver. Regenerate it from
`quint_final_recovery.dot` with the Noto Sans CJK JP font installed (Debian or Ubuntu:
`apt-get install fonts-noto-cjk`). Box sizes and positions are fixed because Graphviz
cannot measure Japanese text, so look at the PNG after changing a label:

```sh
cd tests/formal && node -e '
const { readFileSync, writeFileSync } = require("node:fs");
const { instance } = require("@viz-js/viz");
const { Resvg } = require("@resvg/resvg-js");
instance().then(viz => {
  const svg = viz.renderString(readFileSync("quint_final_recovery.dot", "utf8"), { format: "svg" });
  writeFileSync("quint_final_recovery.png", new Resvg(svg, { fitTo: { mode: "zoom", value: 1.5 } }).render().asPng());
});'
```

## Limits and notes for the implementation

- The replay covers the methods of `Run`. What `application/quint.rs` does around them
  (agent, checks, prompts, repository maintenance, publication) is covered by the model only.
- The model says a person approved the changed
  model, not that the model is strong enough. The review should therefore show the reason,
  the mismatch list and the difference from the previous approved model.
- Whether the AI judges code or model correctly is outside the model. Safety holds either way.
- A model proposal waits for a person, so it stops unattended progress. The AI should
  propose one only when fixing the code cannot satisfy the approved model.
- Approved model, round count, list, reason and pause must survive a restart. Selecting
  another workflow step must not renew the rounds.
- `formal_drift.qnt` (repository models kept in step with code) runs before each final
  check with its own approval and repair limit; it is unchanged. `checkpoint.qnt` and
  `manager_quint_file.qnt` are unchanged too. While a source model is being changed it
  has no approval, so Manager must not bind it.
- `.cruise/formal-coverage.toml` maps this model to the Rust code.

## Where the Rust code does this

| Model | Production |
| --- | --- |
| `Mismatches listed`, `Fix implementation`, the two pauses | Saved `Stage` values; a read-only agent judges code or model in between |
| `Fix interrupted` | `Stage::Fixing` in a stopped session; resuming starts the same fix again |
| `Final verification blocked` | `Stage::Running` in a failed session; resuming starts the same check again |
| `list`, `input` | `Recovery::list` and its digest; a fix reads the digest-named copy of `final-agent.json` |
| `lastApproved`, `rounds`, `unattended`, `reason` | The same fields of `Recovery`, checked before every step and publication |
| `humanFixesModel` during work | The run stops its own agent, saves the choice, then drafts; there is never a second agent |

`tests/webui/quint-recovery.mjs` runs these paths through the real daemon, WebUI and CLI.

**Sessions failed by an older Cruise** have `Running` with `finalizing: true` and no
`Recovery`. Resuming one takes its saved list as list 1. These cases differ:

| Saved session | What happens |
| --- | --- |
| `final-agent.json` is missing, unreadable, or names another model | The same check runs again and writes a new list; no code is changed first |
| The worktree is missing | Refused with the path to restore. A new worktree would silently drop uncommitted code |
| The approved model file is missing or changed | Refused; reset. No one can tell what a person approved |
| Repository models under review by `formal_drift.qnt` stopped the run | Not a mismatch; the run repeats that review |
