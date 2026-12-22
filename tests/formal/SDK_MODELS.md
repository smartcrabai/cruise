# SDK and mixed-backend model specifications

These executable contracts cover both legacy Jcode model fallback and the approved mixed-backend candidate contract. Plain model strings remain valid in workflow, app, retry-chain, environment-override, and session-snapshot configuration. Existing Jcode scheduling objects with `model` and `disabled_during` remain supported.

## Contract map

| Contract | Scope and concrete coverage |
| --- | --- |
| Ordered plain-string Jcode execution and planning candidates survive compilation, defaults, app config, and session snapshots | `sdk_model_bdd`, `sdk_model_execution_cli`, `model_fallback`, `app_config_cli`, `session_config_contract` |
| Explicit retry fallback strings take precedence; scheduled Jcode candidates preserve their windows | `model_fallback`, `model_schedule_schema` |
| Provider references such as `claude/claude-opus-4-5` remain plain model strings, not SDK selectors | `sdk_model_config_contract`, `config_env_cli` |
| Strict config validation rejects invalid backend objects and role/subagent shape changes | `sdk_model_config_contract`, `app_config_cli` |
| Mixed ordered candidates select by backend/model identity and availability and preflight the whole chain. The baseline model requires positive evidence for replay. The Devin usage-limit model separately covers both proven refusal and the default-off compatibility exception | `mixed_model_backends.qnt`, `devin_prompt_limit_resend.qnt`, `executor::tests::mixed_tests` (`sdk-model-unit-contracts`) |
| Isolation-required mixed chains retain only isolatable Jcode candidates, stop before launch when isolation is unavailable, and preserve legacy SDK-only/single-command fallbacks | `mixed_isolation_selection.qnt`, `executor::tests::mixed_tests` (`sdk-model-unit-contracts`) |

`sdk_models.qnt` and `sdk_models.als` retain their Jcode-only scope: ordered fallback, effort-insensitive identity, and the barrier against fallback after visible output. `mixed_model_backends.qnt` abstracts one resolved prompt visit and a short ordered chain. Its abstract safe Jcode rejection includes a worker spawn `WouldBlock` and a fresh SDK session creation timeout or disconnect followed by confirmed cleanup. Jcode does not prove absence of effects after submission in this path, so provider errors such as `429` stop without replay. A command can switch on Unix spawn `WouldBlock`, not on exit status, empty stdout, or stderr `429`. The model does not cover real time/backoff, persistence, SDK event completeness, or external execution; Rust runner and CLI tests cover the adapter boundary separately.

`mixed_isolation_selection.qnt` is the approved strict/lenient selection model for candidate-object chains whose effective candidates include a command backend. It covers narrowing overrides, command-only degeneration, host-unavailable and initialization-failure stops, window/cooldown or safe-refusal exhaustion, and the unchanged lenient paths. Rust tests cover concrete command markers and error text; the model does not execute external processes.

## Run

From the repository root, with the pinned Node and Rust toolchains available:

```sh
bash scripts/check_sdk_model_specs.sh
```

The existing runner uses the pinned Quint, Apalache, Alloy, and Cucumber tools, retains a fresh report directory under `target/formal-reports/sdk-models.*`, and runs the relevant Rust integration and library contracts. The mixed Quint model is checked on this same route; no GitHub CI or dependency changes are needed. No provider credentials, external agent executable, or paid API call is required.
