# SDK and mixed-backend model specifications

These executable contracts cover both legacy Jcode model fallback and the approved mixed-backend candidate contract. Plain model strings remain valid in workflow, app, retry-chain, environment-override, and session-snapshot configuration. Existing Jcode scheduling objects with `model` and `disabled_during` remain supported.

## Contract map

| Contract | Scope and concrete coverage |
| --- | --- |
| Ordered plain-string Jcode execution and planning candidates survive compilation, defaults, app config, and session snapshots | `sdk_model_bdd`, `sdk_model_execution_cli`, `model_fallback`, `app_config_cli`, `session_config_contract` |
| Explicit retry fallback strings take precedence; scheduled Jcode candidates preserve their windows | `model_fallback`, `model_schedule_schema` |
| Only Jcode is accepted as an SDK; provider references such as `claude/claude-opus-4-5` remain plain model strings | `sdk_model_config_contract`, `config_env_cli` |
| Strict config validation rejects invalid backend objects and role/subagent shape changes | `sdk_model_config_contract`, `app_config_cli` |
| Mixed ordered candidates select by backend/model identity and availability, preflight the whole chain, and switch only with positive evidence that replay is safe | `mixed_model_backends.qnt` |

`sdk_models.qnt` and `sdk_models.als` intentionally retain their original Jcode-only scope: ordered string fallback, effort-insensitive identity deduplication, and the barrier against fallback after visible output. `mixed_model_backends.qnt` is the separate finite abstraction for one resolved prompt visit and a short ordered chain. It models backend-qualified identity, disabled windows/cooldowns, whole-chain capability preflight, retry budget, resume restrictions, and evidence-gated switching. Its abstract “SDK refused safely” case is narrower in the implementation: only a typed transient SDK `WouldBlock` before the worker thread starts qualifies; provider/transport errors after worker start, including `429`, stop without replay. Command switching requires typed spawn `WouldBlock` proving the child never started; arbitrary exit status, empty output, or stderr `429` is unknown. It does not model Rust/schema/process equivalence, provider event completeness, arbitrary chain lengths, real time/backoff, persistence, or external execution.

## Run

From the repository root, with the pinned Node and Rust toolchains available:

```sh
bash scripts/check_sdk_model_specs.sh
```

The existing runner uses the pinned Quint, Apalache, Alloy, and Cucumber tools, retains a fresh report directory under `target/formal-reports/sdk-models.*`, and runs the relevant Rust integration and library contracts. The mixed Quint model is checked on this same route; no GitHub CI or dependency changes are needed. No provider credentials, external agent executable, or paid API call is required.
