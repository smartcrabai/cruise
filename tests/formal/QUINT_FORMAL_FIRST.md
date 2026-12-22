# Formal-first gate and final-check recovery

`quint_formal_first.qnt` models the `formal_methods` gate: draft a Quint model,
show its picture to a person, implement only after approval, then check the
implementation against the approved model before anything is published.

**Status:** the recovery paths below are a design awaiting approval. The Rust code
does not implement them yet. Today a mismatch fails the session, and a rerun
repeats the same final check.

![What happens when the final check finds mismatches](quint_final_recovery.png)

## Recovery design

The final check has two different kinds of failure.

| Result | Model state | What follows |
| --- | --- | --- |
| The check finished and reports mismatches or a failing command | `Mismatches listed` | The list (`final-agent.json`) is saved, then one of the two fixes below starts |
| The check itself could not finish, or was given a model other than the approved one (tool, report or workspace error) | `Final verification blocked` | The same check is retried; there is no list and no fix round is used |

After a mismatch there are two routes:

1. **The code is wrong** (`Fix implementation`). The fix receives the newest list.
   The approved model is untouched, and the final check runs again against it.
2. **The model is wrong** (`Draft Quint model`). The old approval is withdrawn first,
   and the draft receives the newest list. The changed model goes through the usual
   typecheck, tests, picture and human decision. Only a new approval leads to the
   final check. Main workflow steps do not run again: if the code must follow the
   changed model, the next check lists that and the next round fixes the code.

**Bound.** One execution has at most `maxRounds = 3` fix rounds, shared by both
routes, so the final check can report mismatches at most four times. A round is
counted when its fix starts. Resuming an interrupted fix keeps the same round and
list. Asking for changes during model review does not use another round, because a
person drives it.

**Exhaustion.** A mismatch after the third round ends in `Fix rounds used up: stop`.
The session is failed, nothing is published, and the last list stays available. That
execution cannot fix or check again. Only a session reset starts over, with a new
execution, no approval and a new count.

**Rejection.** Rejecting the changed model stops the run, as rejecting the first one
does. It does not fall back to the earlier model.

## Safety properties

`invSafety` combines the existing gate, preview and evidence properties with these:

| Property | Promise |
| --- | --- |
| `invGate` | Implementation, final check, fixes and publication require that the current model revision is the one last approved by a person |
| `invVerified` | A formal run finishes only if the final check compared against the last human-approved model; before that, nothing counts as verified |
| `invRounds` | Never more than `maxRounds` fixes; every fix used the newest list; a new list always needs a new decision |
| `invExhausted` | An exhausted run used every round, verified nothing and published nothing |

`lastApproved` is written only by the human `approve` answer, so `invGate` does not
rely on the workflow's own `approved` field. `step` also offers the final check
older and never-shown models, which must be refused.

## Checks

```sh
bash scripts/setup_formal.sh
bash scripts/check_quint_formal_first.sh
```

The existing CI step runs this script: typecheck, 29 witnesses, 1,000 seeded
executions of up to 16 transitions, and a PNG drawn from the witnesses.
`manager_quint_file.qnt` imports this model, so also run
`bash scripts/check_manager_specs.sh` after changing it.

Reaching exhaustion takes at least 16 transitions, so seeded runs of that length
rarely get there; the `exhausted*` witnesses cover it directly. These extra local
checks go deeper and are not part of CI:

```sh
source target/formal-tools/env.sh
Q=tests/formal/node_modules/.bin/quint
"$Q" run tests/formal/quint_formal_first.qnt --backend typescript --seed 57 \
  --max-samples 20000 --max-steps 40 --invariant invSafety
# From target/, so Apalache's own output stays out of the repository root.
(cd target/formal-reports && ../../"$Q" verify ../../tests/formal/quint_formal_first.qnt \
  --invariant invSafety --max-steps 18 --backend apalache --apalache-version 0.62.1)
```

Quint 0.33.0 and Apalache 0.62.1 found no violation in either. Twelve temporary
one-guard breaks (for example: keep the old approval, accept any model, remove the
bound) each made at least one witness fail.

Regenerate the picture from `quint_final_recovery.dot`:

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

- The model is bounded and is not a proof of the Rust code. It says a person approved
  the changed model, not that the model is strong enough. The review should therefore
  show the mismatch list and the difference from the previous approved model.
- The model allows either route after a mismatch and does not say who chooses. The
  safety properties hold either way. The recommended design asks a person.
- The route, round count and list must survive a restart. Selecting another workflow
  step must not restore used rounds.
- `formal_drift.qnt` (repository models kept in step with code) runs before each final
  check with its own approval and repair limit; it is unchanged. `checkpoint.qnt` and
  `manager_quint_file.qnt` are unchanged too. While a source model is being fixed it
  has no approval, so Manager must not bind it.
- `.cruise/formal-coverage.toml` maps this model to the Rust code. Until the recovery
  is implemented, the model is deliberately ahead of that code.
