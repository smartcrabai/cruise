//! Prompt-execution backend abstraction.
//!
//! Cruise runs prompts through an external `command` or the official jcode
//! Rust SDK (`sdk: jcode`, also the default when neither `sdk` nor `command`
//! is set). [`Executor`] hides that choice behind one [`Executor::run`] call.
//!
//! The `model` / `plan_model` / per-step `model` fields are either a model name
//! substituted into the command line, or a `provider/model[:effort]` reference
//! for jcode; see [`run_sdk`] and [`crate::backend::jcode`].
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt as MapFutureExt;
use opentelemetry::trace::FutureExt as OtelFutureExt;

use crate::backend::devin::{self, DevinRunnerConfig, stream_agent as stream_devin_agent};
use crate::backend::effort::split_thinking_suffix;
use crate::backend::jcode::{
    self, JcodeRunnerConfig, step_conversation, stream_agent as stream_jcode_agent,
};
use crate::backend::stream::{
    ChunkOutcome, ChunkReducer, DevinRefusal, Folded, LineBuffer, StreamChunk,
};
use crate::backend::tool::CruiseTool;
use crate::cancellation::CancellationToken;
use crate::config::ModelSpec;
use crate::error::{CruiseError, Result};
use crate::file_tracker::{Snapshot, take_current_snapshot};
use crate::model_selection::{
    ModelCandidates, PromptBackend, Sdk, SdkSessionId, resolve_candidates, resolve_entry,
};
use crate::retry::{self, Failure, FallbackEngine, RetryAction, RetryPolicy, Unavailable};
use crate::step::prompt::{
    PromptResult, StreamCallbacks, run_prompt_once, run_prompt_with_attempt_model,
};
use crate::usage::{UsageAccumulator, UsageField, UsageScope, record_attempt};

/// Callback invoked when the jcode SDK reports its session identifier.
pub type SessionIdCallback<'a> = dyn Fn(&SdkSessionId) -> Result<()> + Send + Sync + 'a;
type StreamSessionIdCallback<'a> = dyn Fn(&str) -> Result<()> + Send + Sync + 'a;

/// A single prompt execution request, backend-agnostic.
///
/// Built by the caller and handed to [`Executor::run`]. `model` retains the
/// complete candidate list (select it with [`Executor::step_model`] or
/// [`Executor::plan_model`]).
/// `tools` and `resume` are honored by the jcode SDK and ignored in command
/// mode.
pub struct PromptRun<'a> {
    /// Optional context for recording provider usage for each attempt.
    pub usage: Option<UsageScope<'a>>,
    /// The fully-resolved prompt text to send.
    pub prompt: &'a str,
    /// Model name (command mode) or jcode model reference.
    pub model: Option<&'a ModelSpec>,
    /// Applies only to the jcode SDK. Rejected in command mode.
    pub subagent_model: Option<&'a crate::config::ModelEntry>,
    /// Jcode fallback policies also use this budget for 4xx (except 429), 5xx
    /// and network failures and fallback switching.
    pub max_retries: usize,
    /// Environment variables applied to the prompt run.
    ///
    /// Command mode passes these to the spawned process; jcode passes them to
    /// the jcode child process.
    pub env: &'a HashMap<String, String>,
    /// MCP servers for the jcode SDK; ignored in command mode, which
    /// `validate_mcp_servers` rejects.
    pub mcp_servers: &'a crate::config::McpServers,
    /// Callback invoked with human-readable progress notices: selected models,
    /// rate-limit retries, and model fallbacks.
    pub on_notice: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    /// Cooperative cancellation token.
    pub cancel_token: Option<&'a CancellationToken>,
    /// Working directory for the command / agent.
    pub working_dir: Option<&'a Path>,
    /// Streaming stdout/stderr callbacks.
    pub stream: Option<&'a StreamCallbacks<'a>>,
    /// Custom tools to inject (jcode SDK only).
    pub tools: Vec<CruiseTool>,
    /// Called as soon as the jcode backend reports its session ID, before tools
    /// can block waiting for user input.
    pub on_session_id: Option<&'a SessionIdCallback<'a>>,
    /// Prior session id to resume (jcode mode only).
    pub resume: Option<SdkSessionId>,
    /// Allow jcode's macOS desktop-control tool for this turn. This is jcode
    /// backend only and is validated by [`crate::config::validate_computer_use`].
    pub computer_use: bool,
    /// Agent permission mode for this run.
    pub permission: crate::config::PermissionMode,
    /// `resume` must continue the exact conversation: a backend that cannot
    /// resume it fails instead of starting a fresh session.
    pub strict_resume: bool,
    /// Jcode SDK tool restrictions. Command mode rejects explicit restrictions and
    /// ignores implicit `allow_commit` rules, retaining the commit guard.
    pub tool_policy: crate::tool_policy::ToolPolicy,
}

/// Outcome of [`Executor::run`]: the prompt result plus, in jcode mode, the
/// backend session id (for a follow-up `resume`). `session_id` is `None` in
/// command mode.
#[derive(Debug, Clone)]
pub struct PromptOutcome {
    pub result: PromptResult,
    /// The last assistant message, when `result.output` joins several messages
    /// of an SDK turn.
    pub(crate) final_message: Option<String>,
    pub session_id: Option<SdkSessionId>,
}

impl PromptOutcome {
    /// The agent's last message, for callers that parse the whole reply as one
    /// document and cannot skip narration before it. Everything else should
    /// read `result.output`, which has all messages of the turn.
    pub(crate) fn into_final_message(self) -> String {
        self.final_message.unwrap_or(self.result.output)
    }
}

fn resume_for(req: &PromptRun<'_>, sdk: Sdk) -> Option<String> {
    req.resume
        .as_ref()
        .filter(|session| session.sdk == sdk)
        .map(|session| session.id.clone())
}

fn transition_notice(
    from_backend: &PromptBackend,
    from: Option<&str>,
    to_backend: &PromptBackend,
    to: &str,
) -> String {
    let from = from.unwrap_or("default model");
    if from_backend == to_backend {
        format!("{from} -> {to}")
    } else if from_backend.label() == to_backend.label() {
        format!(
            "{}:{from} -> {}:{to} (different command)",
            from_backend.label(),
            to_backend.label()
        )
    } else {
        format!(
            "{}:{from} -> {}:{to}",
            from_backend.label(),
            to_backend.label()
        )
    }
}

fn validate_candidate(req: &PromptRun<'_>) -> Result<()> {
    if req
        .mcp_servers
        .values()
        .any(|server| server.transport() != crate::config::McpTransport::Stdio)
    {
        return Err(CruiseError::InvalidStepConfig(
            "jcode MCP servers support only stdio transport".to_owned(),
        ));
    }
    Ok(())
}

pub(crate) enum PromptAttemptError {
    Safe(CruiseError),
    Stop(CruiseError),
}

#[derive(Clone, Copy)]
enum CommandAlternative<'a> {
    None,
    Prompt(&'a str),
    Authoring,
}

impl<'a> CommandAlternative<'a> {
    fn prompt(self) -> Option<&'a str> {
        match self {
            Self::Prompt(prompt) => Some(prompt),
            _ => None,
        }
    }
}

fn no_isolatable_candidate_error() -> CruiseError {
    CruiseError::InvalidStepConfig(
        "no isolatable candidate available: require_bubblewrap removes command and devin candidates from a mixed candidate chain".to_owned(),
    )
}

/// Refuse a request that a run without host tools cannot serve, before any
/// backend starts. Only jcode can send its tools elsewhere; every other backend
/// would run them on this host.
fn ensure_leaves_host_alone(req: &PromptRun<'_>, candidates: &ModelCandidates) -> Result<()> {
    let refuse = |what: &str| {
        Err(CruiseError::InvalidStepConfig(format!(
            "{what} cannot be used by a prompt of a microVM run"
        )))
    };
    if candidates
        .iter()
        .any(|candidate| candidate.backend != Sdk::Jcode.into())
    {
        return refuse("a model that does not run through jcode");
    }
    if !req.env.is_empty() {
        return refuse("a step's or workflow's `env`");
    }
    if !req.mcp_servers.is_empty() {
        return refuse("`mcp_servers`");
    }
    if req.computer_use {
        return refuse("`computer_use`");
    }
    if req.resume.is_some() || step_conversation::current().is_some_and(|c| c.is_pending()) {
        return refuse(
            "a saved jcode conversation from this host (reset the session to start the step over)",
        );
    }
    Ok(())
}

/// Under strict isolation keep only candidates Bubblewrap can confine, after
/// checking the original chain; otherwise return the chain unchanged.
fn isolatable_candidates(candidates: ModelCandidates, strict: bool) -> Result<ModelCandidates> {
    if !strict {
        return Ok(candidates);
    }
    if let Some(policy) = retry::active_policy() {
        // Validate the chain before command candidates are removed; otherwise a
        // fallback chain that names only those candidates would disappear with them.
        policy.validate_strict_isolation_candidates(&candidates)?;
    }
    let isolatable = candidates
        .into_iter()
        .filter(|candidate| candidate.backend.supports_bubblewrap())
        .collect::<ModelCandidates>();
    if isolatable.is_empty() {
        return Err(no_isolatable_candidate_error());
    }
    Ok(isolatable)
}

/// A strict visit has no unconfined fallback: stop before any backend starts.
fn require_isolation(bubblewrap_probe: impl FnOnce() -> bool) -> Result<bool> {
    if bubblewrap_probe() {
        Ok(true)
    } else {
        Err(CruiseError::InvalidStepConfig(
            "isolation unavailable on host: require_bubblewrap cannot run a mixed command/SDK candidate chain unconfined".to_owned(),
        ))
    }
}

struct PreparedCandidates {
    runnable: ModelCandidates,
    permission_rejected: retry::PermissionRejections,
}

/// The first request feature a command candidate cannot honor, if any.
fn unsupported_command_feature(
    req: &PromptRun<'_>,
    command_alternative: CommandAlternative<'_>,
) -> Option<&'static str> {
    if req.tool_policy.has_explicit() {
        Some("disallowed_tools")
    } else if !req.mcp_servers.is_empty() {
        Some("mcp_servers")
    } else if req.computer_use {
        Some("computer_use")
    } else if req.subagent_model.is_some() {
        Some("subagent_model")
    } else if req.resume.is_some() || req.on_session_id.is_some() {
        Some("an SDK conversation")
    } else if command_alternative.prompt().is_none()
        && req
            .tools
            .iter()
            .any(|tool| tool.name != crate::sdk_tools::SKIP_STEP_TOOL)
    {
        // `skip_step` has the plain-text NO_CHANGES_INTENTIONAL fallback,
        // so command candidates may ignore it. Other custom tools are required.
        Some("required SDK tools")
    } else {
        None
    }
}

/// Validate the chain and return the candidates this request may run.
///
/// A command CLI manages its own tools, so a read-only/edit request skips
/// command candidates and uses the remaining SDK candidates in order.
fn runnable_candidates(
    candidates: ModelCandidates,
    req: &PromptRun<'_>,
    command_alternative: CommandAlternative<'_>,
) -> Result<PreparedCandidates> {
    use crate::config::PermissionMode;
    let invalid = |index: usize, feature| {
        CruiseError::InvalidStepConfig(format!(
            "model candidate #{} uses command, which cannot honor {feature}",
            index + 1
        ))
    };
    let skips_command = req.permission != PermissionMode::Full
        && !matches!(
            (req.permission, command_alternative),
            (PermissionMode::ReadOnly, CommandAlternative::Authoring)
        );
    let mut skipped = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        match &candidate.backend {
            PromptBackend::Command(_) if skips_command => skipped.push(index + 1),
            PromptBackend::Command(argv) => {
                let unsupported = unsupported_command_feature(req, command_alternative);
                if let Some(feature) = unsupported {
                    return Err(invalid(index, feature));
                }
                crate::engine::resolve_command_with_model(argv, candidate.model.as_deref())
                    .map_err(|_| CruiseError::InvalidStepConfig(format!(
                        "model candidate #{} has an invalid command template; check `{{model}}` escaping",
                        index + 1,
                    )))?;
            }
            PromptBackend::Sdk(Sdk::Jcode) => {
                let (_, model, _) = jcode::parse_model_ref(candidate.model.as_deref())?;
                if model.is_none_or(|model| model.trim().is_empty()) {
                    return Err(crate::workflow_defaults::missing_jcode_model_error());
                }
            }
            PromptBackend::Sdk(Sdk::Devin) => {
                validate_devin_request(req, index)?;
                if let Some(model) = candidate.model.as_deref() {
                    devin::validate_model(model)?;
                }
            }
        }
    }
    if skipped.is_empty() {
        return Ok(PreparedCandidates {
            runnable: candidates,
            permission_rejected: Vec::new(),
        });
    }
    let numbers = skipped
        .iter()
        .map(|number| format!("#{number}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mode = match req.permission {
        PermissionMode::ReadOnly => "read-only",
        _ => "edit",
    };
    if skipped.len() == candidates.len() {
        let step = req.usage.and_then(|usage| usage.step).unwrap_or("prompt");
        return Err(CruiseError::InvalidStepConfig(format!(
            "step '{step}' requires {mode} permission, but every model candidate ({numbers}) uses command, which cannot honor it; add a jcode candidate"
        )));
    }
    if let Some(notice) = req.on_notice {
        notice(&format!(
            "skipping command model candidate(s) {numbers}: command cannot honor {mode} permission"
        ));
    }
    let rejection = if req.permission == PermissionMode::ReadOnly {
        "command cannot honor read-only permission"
    } else {
        "command cannot honor edit permission"
    };
    let mut runnable = Vec::new();
    let mut permission_rejected = Vec::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        if !candidate.backend.is_command() {
            runnable.push(candidate);
        } else if candidate.model.is_some() {
            permission_rejected.push((index, candidate, rejection));
        }
    }
    Ok(PreparedCandidates {
        runnable,
        permission_rejected,
    })
}

/// Prompt-execution backend.
///
/// The jcode SDK's tools (which capture the [`AskHandler`]) are built by the
/// caller and passed via [`PromptRun::tools`], so the executor itself holds no
/// handler.
pub enum Executor {
    /// Spawn an external command, such as `claude -p`.
    Command { command: Vec<String> },
    /// Drive prompts through the official jcode Rust SDK (`sdk: jcode`).
    Jcode,
    /// Drive prompts through the Devin CLI over ACP (`sdk: devin`).
    Devin,
    /// An unsupported `sdk:` value. [`Executor::run`] reports it without
    /// executing a prompt.
    Unsupported { sdk: String },
}

impl Executor {
    /// Select an ordinary step model.
    #[must_use]
    pub fn step_model(&self, step: Option<&str>, global: Option<&ModelSpec>) -> Option<ModelSpec> {
        crate::model_selection::step_model_spec(global, step, self.default_backend())
    }

    /// Prefer planning candidates, falling back to the ordinary model list.
    #[must_use]
    pub fn plan_model(plan: Option<&ModelSpec>, global: Option<&ModelSpec>) -> Option<ModelSpec> {
        crate::model_selection::planning_spec(plan, global).cloned()
    }

    /// Build an executor from the workflow's backend selection.
    ///
    /// `sdk: jcode` selects [`Executor::Jcode`]; a `command` with no `sdk`
    /// selects [`Executor::Command`]; neither selects jcode by default.
    /// Any other `sdk` value selects [`Executor::Unsupported`].
    ///
    /// Mutual exclusivity between `sdk` and `command` is enforced earlier by
    /// [`crate::config::validate_sdk`].
    #[must_use]
    pub fn new(sdk: Option<&str>, command: &[String]) -> Self {
        match sdk {
            Some("jcode") => Executor::Jcode,
            Some("devin") => Executor::Devin,
            Some(other) => Executor::Unsupported {
                sdk: other.to_string(),
            },
            None if command.is_empty() => Executor::Jcode,
            None => Executor::Command {
                command: command.to_vec(),
            },
        }
    }

    /// Whether this executor drives prompts through an SDK backend.
    #[must_use]
    pub fn is_sdk(&self) -> bool {
        matches!(self, Executor::Jcode | Executor::Devin)
    }

    pub(crate) fn default_backend(&self) -> PromptBackend {
        match self {
            Self::Command { command } => PromptBackend::Command(Arc::from(command.as_slice())),
            Self::Devin => Sdk::Devin.into(),
            Self::Jcode | Self::Unsupported { .. } => Sdk::Jcode.into(),
        }
    }

    /// Whether any effective candidate of `model` (after an optional step
    /// override) runs on `sdk: devin`.
    pub(crate) fn step_includes_devin(
        &self,
        step: Option<&str>,
        model: Option<&ModelSpec>,
    ) -> bool {
        let base = self.default_backend();
        let spec = crate::model_selection::step_model_spec(model, step, base.clone());
        resolve_candidates(spec.as_ref().or(model), base)
            .iter()
            .any(|candidate| candidate.backend == Sdk::Devin.into())
    }

    pub(crate) fn uses_candidate_backends(&self, model: Option<&ModelSpec>) -> bool {
        model.is_some_and(|model| {
            model.uses_candidate_backends(matches!(self, Self::Command { .. }))
        })
    }

    pub(crate) fn includes_command(&self, model: Option<&ModelSpec>) -> bool {
        let command = matches!(self, Self::Command { .. });
        model.map_or(command, |model| model.includes_command(command))
    }

    pub(crate) fn step_includes_command(
        &self,
        step: Option<&str>,
        model: Option<&ModelSpec>,
    ) -> bool {
        if let Some(step) = step
            && !crate::model_selection::step_keeps_chain(model, step, &self.default_backend())
        {
            return matches!(self, Self::Command { .. });
        }
        self.includes_command(model)
    }

    /// Whether the chain came from candidate-object syntax and its effective
    /// candidates still include a command backend after applying the step override.
    pub(crate) fn candidate_object_command_chain(
        &self,
        step: Option<&str>,
        model: Option<&ModelSpec>,
    ) -> bool {
        self.uses_candidate_backends(model) && self.step_includes_command(step, model)
    }

    /// Execute one prompt on the selected backend.
    ///
    /// # Errors
    ///
    /// Returns an error if the command fails to spawn or exits non-zero, the
    /// jcode run fails, or `sdk` names an unsupported backend. A jcode request
    /// with no effective Cruise model returns [`CruiseError::MissingJcodeModel`].
    pub fn run(&self, req: PromptRun<'_>) -> impl Future<Output = Result<PromptOutcome>> + Send {
        self.run_with_jcode_access(req, crate::backend::jcode::SandboxAccess::default())
    }

    /// Execute one prompt with host-trusted file access for the jcode sandbox.
    ///
    /// Requested Bubblewrap isolation warns and runs unconfined when unavailable.
    pub(crate) fn run_with_jcode_access(
        &self,
        req: PromptRun<'_>,
        sandbox_access: crate::backend::jcode::SandboxAccess,
    ) -> impl Future<Output = Result<PromptOutcome>> + Send {
        self.run_with_candidate_origin(req, sandbox_access, false)
    }

    /// Execute one prompt, preserving candidate-chain semantics when a
    /// candidate-object chain narrowed to a scalar effective spec.
    pub(crate) fn run_with_candidate_origin(
        &self,
        req: PromptRun<'_>,
        sandbox_access: crate::backend::jcode::SandboxAccess,
        candidate_object_command: bool,
    ) -> impl Future<Output = Result<PromptOutcome>> + Send {
        self.run_with_options(
            req,
            sandbox_access,
            CommandAlternative::None,
            candidate_object_command,
        )
        .map(|result| result.map(|(output, _)| output))
    }

    // PR metadata has distinct valid protocols, unlike a request that requires SDK tools.
    pub(crate) async fn run_with_command_prompt(
        &self,
        req: PromptRun<'_>,
        sandbox_access: jcode::SandboxAccess,
        command_prompt: &str,
    ) -> Result<(PromptOutcome, bool)> {
        self.run_with_options(
            req,
            sandbox_access,
            CommandAlternative::Prompt(command_prompt),
            false,
        )
        .await
    }

    // Workflow authoring already checks the workspace around both backends.
    pub(crate) async fn run_authoring(
        &self,
        req: PromptRun<'_>,
        sandbox_access: jcode::SandboxAccess,
    ) -> Result<PromptOutcome> {
        self.run_with_options(req, sandbox_access, CommandAlternative::Authoring, false)
            .await
            .map(|(output, _)| output)
    }

    fn run_with_options(
        &self,
        req: PromptRun<'_>,
        sandbox_access: jcode::SandboxAccess,
        command_alternative: CommandAlternative<'_>,
        candidate_object_command: bool,
    ) -> impl Future<Output = Result<(PromptOutcome, bool)>> + Send {
        let operation = match self {
            Executor::Command { .. } if !self.uses_candidate_backends(req.model) => {
                crate::telemetry::Operation::start("agent", &[("cruise.agent.backend", "command")])
            }
            Executor::Unsupported { .. } => crate::telemetry::Operation::start(
                "agent",
                &[("cruise.agent.backend", "unsupported")],
            ),
            _ => crate::telemetry::Operation::start("agent", &[]),
        };
        self.run_inner(
            req,
            sandbox_access,
            command_alternative,
            candidate_object_command,
            crate::backend::jcode::bubblewrap_available,
        )
        .with_context(operation.context())
        .map(move |result| {
            operation.finish_result(&result);
            result
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "backend validation, isolation, and the read-only guard share one preflight"
    )]
    async fn run_inner(
        &self,
        req: PromptRun<'_>,
        sandbox_access: crate::backend::jcode::SandboxAccess,
        command_alternative: CommandAlternative<'_>,
        candidate_object_command: bool,
        bubblewrap_probe: impl FnOnce() -> bool + Send,
    ) -> Result<(PromptOutcome, bool)> {
        const GUARD: &str = "read-only";

        let on_host = sandbox_access.tools.on_host();
        // Bubblewrap confines host tools. Without any there is nothing to confine.
        let isolation_requested = on_host
            && (sandbox_access.require_bubblewrap || crate::backend::jcode::bubblewrap_requested());
        let strict_isolation = candidate_object_command && sandbox_access.require_bubblewrap;
        if (isolation_requested || self.is_sdk() || self.uses_candidate_backends(req.model))
            && req
                .cancel_token
                .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CruiseError::Interrupted);
        }

        if let Some(model) = req.model {
            model.validate("model")?;
        }
        if !on_host && !matches!(self, Self::Unsupported { .. }) {
            let candidates = resolve_candidates(req.model, self.default_backend());
            ensure_leaves_host_alone(&req, &candidates)?;
        }
        let has_candidate_backends = (self.uses_candidate_backends(req.model)
            || candidate_object_command)
            && !matches!(self, Self::Unsupported { .. });
        let candidates = has_candidate_backends
            .then(|| resolve_candidates(req.model, self.default_backend()))
            .map(|candidates| {
                let mut candidates = runnable_candidates(candidates, &req, command_alternative)?;
                candidates.runnable = isolatable_candidates(candidates.runnable, strict_isolation)?;
                Ok::<_, CruiseError>(candidates)
            })
            .transpose()?;
        if candidates.is_none() && matches!(self, Self::Command { .. }) && req.resume.is_some() {
            return Err(CruiseError::InvalidStepConfig(
                "command cannot resume an SDK conversation".into(),
            ));
        }

        if !has_candidate_backends && matches!(self, Self::Devin) {
            validate_devin_request(&req, 0)?;
            if let Some(model) = req.model.and_then(ModelSpec::primary) {
                devin::validate_model(model)?;
            }
        }
        if let Some(entry) = req.subagent_model {
            if !has_candidate_backends && matches!(self, Self::Command { .. }) {
                return Err(CruiseError::InvalidStepConfig(
                    "`command` cannot be combined with `subagent_model`".to_owned(),
                ));
            }
            crate::config::validate_subagent_model_entry(entry, Sdk::Jcode, "subagent_model")?;
        }

        let has_sdk = candidates.as_ref().map_or(self.is_sdk(), |candidates| {
            candidates
                .runnable
                .iter()
                .any(|candidate| !candidate.backend.is_command())
        });
        if has_sdk {
            if !has_candidate_backends
                && matches!(self, Self::Jcode)
                && let Ok((_, model, _)) =
                    jcode::parse_model_ref(req.model.and_then(ModelSpec::primary))
                && model.is_none()
            {
                return Err(crate::workflow_defaults::missing_jcode_model_error());
            }
            validate_candidate(&req)?;
        }
        let has_jcode = candidates
            .as_ref()
            .map_or(matches!(self, Self::Jcode), |candidates| {
                candidates
                    .runnable
                    .iter()
                    .any(|candidate| candidate.backend.supports_bubblewrap())
            });
        if let Some(conversation) = step_conversation::current() {
            if let Some(error) = conversation.stop_error() {
                return Err(error);
            }
            let jcode_only =
                candidates
                    .as_ref()
                    .map_or(matches!(self, Self::Jcode), |candidates| {
                        candidates
                            .runnable
                            .iter()
                            .all(|candidate| candidate.backend == Sdk::Jcode.into())
                    });
            if !jcode_only && conversation.is_pending() {
                return Err(conversation.stopped("the step's models are no longer all jcode"));
            }
        }
        let isolated_jcode = if strict_isolation {
            require_isolation(bubblewrap_probe)?
        } else {
            let unconfined = if has_sdk {
                Some(Unconfined::Devin)
            } else if self.includes_command(req.model) {
                Some(Unconfined::Command)
            } else {
                None
            };
            resolve_run_isolation(
                isolation_requested,
                has_jcode,
                bubblewrap_probe,
                unconfined,
                req.on_notice,
            )
        };
        let mut sandbox_access = sandbox_access;
        sandbox_access.isolate = isolated_jcode;

        let command_prompt = command_alternative.prompt();
        let guarded_workspace = sandbox_access.tools.workspace();
        let guard_root = (req.permission == crate::config::PermissionMode::ReadOnly).then(|| {
            req.working_dir
                .map_or_else(|| std::path::PathBuf::from("."), Path::to_path_buf)
        });
        let dispatch = async {
            if let Some(candidates) = candidates {
                return run_sdk(
                    req,
                    sandbox_access,
                    self.default_backend(),
                    Some(candidates),
                    command_prompt,
                    strict_isolation,
                )
                .await;
            }
            self.dispatch(req, sandbox_access, command_prompt).await
        };

        let Some(root) = guard_root else {
            return dispatch.await;
        };
        // Detection only (not a sandbox or rollback).
        let mut tracker = crate::file_tracker::FileTracker::with_workspace(root, guarded_workspace);
        tracker.snapshot_workspace(GUARD).await.map_err(|error| {
            CruiseError::ReadOnlyVerificationFailed(format!("before execution: {error}"))
        })?;
        let result = dispatch.await;
        // A cancelled run closes the guest, so its files cannot be read again,
        // and they are not kept either.
        if !on_host && matches!(result, Err(CruiseError::Interrupted)) {
            return result;
        }
        if tracker.files_changed_since(GUARD).await.map_err(|error| {
            CruiseError::ReadOnlyVerificationFailed(format!("after execution: {error}"))
        })? {
            return Err(CruiseError::ReadOnlyWorkspaceChanged);
        }
        result
    }

    async fn dispatch(
        &self,
        req: PromptRun<'_>,
        sandbox_access: crate::backend::jcode::SandboxAccess,
        command_prompt: Option<&str>,
    ) -> Result<(PromptOutcome, bool)> {
        // Refuse here so a mixed chain reports this instead of trying the next
        // backend. Each launch checks again.
        crate::trust::check(req.working_dir)?;
        match self {
            Executor::Command { .. } if req.computer_use => {
                Err(CruiseError::InvalidStepConfig(
                    "computer use requires the jcode backend because a command CLI manages its own tools"
                        .to_string(),
                ))
            }
            Executor::Command { .. } if req.tool_policy.has_explicit() => {
                Err(CruiseError::InvalidStepConfig(
                    "disallowed_tools requires the jcode SDK backend because a command CLI manages its own tools"
                        .to_string(),
                ))
            }
            Executor::Command { command } => run_command(command, PromptRun {
                prompt: command_prompt.unwrap_or(req.prompt),
                ..req
            }).await.map(|output| (output, true)),
            Executor::Jcode => {
                run_sdk(req, sandbox_access, Sdk::Jcode.into(), None, None, false).await
            }
            Executor::Devin => {
                run_sdk(req, sandbox_access, Sdk::Devin.into(), None, None, false).await
            }
            Executor::Unsupported { sdk } => Err(CruiseError::InvalidStepConfig(format!(
                "unsupported SDK \"{sdk}\"; only \"jcode\" and \"devin\" are supported"
            ))),
        }
    }
}

/// Resolves when the token is cancelled, or waits forever if no token is given.
async fn maybe_cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(t) => t.cancelled().await,
        None => std::future::pending().await,
    }
}

fn notify_model_notice(
    on_notice: Option<&(dyn Fn(&str) + Send + Sync)>,
    model: Option<&str>,
    backend: &str,
) {
    let Some(cb) = on_notice else {
        return;
    };
    match model.filter(|model| !model.is_empty()) {
        Some(selected) => cb(&format!("Model: {selected}")),
        None => cb(&format!("Model: default model ({backend})")),
    }
}
fn emit_bubblewrap_warning(on_notice: Option<&(dyn Fn(&str) + Send + Sync)>, message: &str) {
    if let Some(cb) = on_notice {
        cb(&format!("Warning: Fallback: {message}"));
    } else {
        eprintln!("cruise: warning: {message}");
    }
}

/// A backend that cannot run inside Cruise's Bubblewrap sandbox.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Unconfined {
    Command,
    Devin,
}

fn resolve_bubblewrap_isolation(
    requested: bool,
    available: bool,
    unconfined: Option<Unconfined>,
    on_notice: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> bool {
    if !requested {
        return false;
    }
    match unconfined {
        Some(Unconfined::Command) => {
            emit_bubblewrap_warning(
                on_notice,
                "Bubblewrap isolation unavailable; running command backend without isolation",
            );
            false
        }
        Some(Unconfined::Devin) => {
            emit_bubblewrap_warning(
                on_notice,
                "Bubblewrap isolation unavailable; running devin backend without isolation",
            );
            false
        }
        None if available => true,
        None => {
            emit_bubblewrap_warning(
                on_notice,
                "Bubblewrap isolation unavailable; running without isolation",
            );
            false
        }
    }
}

/// Decides Bubblewrap isolation for one run. A jcode candidate in a mixed
/// chain keeps isolation; a run without one takes the unconfined backend's
/// path. The availability probe runs only when a jcode attempt could use it.
fn resolve_run_isolation(
    requested: bool,
    has_jcode: bool,
    bubblewrap_present: impl FnOnce() -> bool,
    unconfined: Option<Unconfined>,
    on_notice: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> bool {
    let available = requested && has_jcode && bubblewrap_present();
    resolve_bubblewrap_isolation(
        requested,
        available,
        unconfined.filter(|_| !has_jcode),
        on_notice,
    )
}

/// Command-backend execution: resolve the `{model}` placeholder then delegate to
/// the command prompt runner.
async fn run_command(command: &[String], req: PromptRun<'_>) -> Result<PromptOutcome> {
    let model = req.model.and_then(ModelSpec::primary);
    let resolved = crate::engine::resolve_command_with_model(command, model)?;
    let model_arg = model.filter(|_| !resolved.consumed_model_placeholder);
    let resolved_command = resolved.command;

    notify_model_notice(req.on_notice, model, "command");

    let retry = |msg: &str| {
        if let Some(cb) = req.on_notice {
            cb(msg);
        }
    };
    let result = run_prompt_with_attempt_model(
        &resolved_command,
        model_arg,
        model,
        req.prompt,
        req.max_retries,
        req.env,
        Some(&retry),
        req.cancel_token,
        req.working_dir,
        req.stream,
    )
    .await;
    if let Some(scope) = req.usage {
        let outcome = match &result {
            Ok(_) => "success",
            Err(CruiseError::Interrupted) => "interrupted",
            Err(_) => "error",
        };
        record_attempt(
            scope,
            "command",
            model,
            1,
            outcome,
            &UsageField::Unavailable {
                reason: "command_backend",
            },
        );
    }
    let result = result?;
    Ok(PromptOutcome {
        result,
        final_message: None,
        session_id: None,
    })
}

/// Bridge a blocking `std::sync::mpsc::Receiver` of backend chunks (as returned
/// by [`stream_jcode_agent`]) into a
/// [`ChunkOutcome`], forwarding text deltas to `on_delta` line-buffered (the
/// The jcode SDK emits token-level deltas; `StreamCallbacks::on_stdout` is
/// line-oriented like the command backend). Cancellation returns
/// `Err(Interrupted)` only after the backend worker closes its stream following
/// runtime shutdown, so a successor cannot overlap an interrupted attempt.
async fn stream_to_outcome(
    rx_std: std::sync::mpsc::Receiver<StreamChunk>,
    on_delta: Option<&(dyn Fn(&str) + Send + Sync)>,
    on_session_id: Option<&StreamSessionIdCallback<'_>>,
    cancel_token: Option<&CancellationToken>,
    usage: &mut UsageAccumulator,
) -> Result<Folded> {
    // Bridge the blocking std channel to an async one so we can stream deltas
    // through the borrowed `on_delta` callback without moving it onto the
    // backend's worker thread.
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamChunk>();
    std::thread::spawn(move || {
        while let Ok(chunk) = rx_std.recv() {
            if tx.send(chunk).is_err() {
                break;
            }
        }
    });

    let mut line_buf = LineBuffer::new();
    let mut reducer = ChunkReducer::new();
    // "Streamed" means text actually reached the caller's sink: a turn with no
    // sink shows the user nothing, and a line buffer holds a fragment back
    // until its newline arrives, so neither may block a retry.
    let mut streamed = false;
    let outcome = loop {
        tokio::select! {
            biased;
            () = maybe_cancelled(cancel_token) => {
                // The backend receives the same token. Keep the receiver alive
                // until its worker finishes cleanup; dropping it or returning
                // here would let detached CLI processes outlive this request.
                let mut limit = None;
                while let Some(chunk) = rx.recv().await {
                    match chunk {
                        StreamChunk::Usage(round) => usage.add(round),
                        StreamChunk::Limit(_) | StreamChunk::PromptLimit(_) | StreamChunk::DevinLimit(..) => {
                            limit = reducer.step(chunk, &mut |_| {});
                        }
                        _ => {}
                    }
                }
                // Preserve a confirmed limit so its cooldown is not lost.
                break limit.ok_or(CruiseError::Interrupted)?;
            },
            maybe = rx.recv() => match maybe {
                Some(chunk) => {
                    if let StreamChunk::Usage(round) = chunk {
                        usage.add(round);
                        continue;
                    }
                    if let StreamChunk::SessionReady { id, ready } = &chunk
                        && let Some(callback) = on_session_id
                        && let Err(error) = callback(id)
                    {
                        let _ = ready.send(false);
                        while let Some(chunk) = rx.recv().await {
                            if let StreamChunk::Usage(round) = chunk {
                                usage.add(round);
                            }
                        }
                        return Err(error);
                    }
                    if let StreamChunk::Session(id) = &chunk
                        && let Some(callback) = on_session_id
                    {
                        callback(id)?;
                    }
                    let mut sink = |d: &str| {
                        if let Some(cb) = on_delta {
                            line_buf.push(d, |line| {
                                streamed = true;
                                cb(line);
                            });
                        }
                    };
                    if let Some(out) = reducer.step(chunk, &mut sink) {
                        break out;
                    }
                }
                None if cancel_token.is_some_and(CancellationToken::is_cancelled) => {
                    return Err(CruiseError::Interrupted);
                }
                None => break reducer.finish(),
            }
        }
    };
    if let Some(cb) = on_delta
        && !cancel_token.is_some_and(CancellationToken::is_cancelled)
    {
        line_buf.flush(|line| {
            streamed = true;
            cb(line);
        });
    }
    Ok(Folded {
        outcome,
        streamed,
        retry_barrier: reducer.retry_barrier(),
    })
}

/// Resolve a provider installation using the workflow's environment and cwd.
fn resolve_for_request(
    provider: crate::provider_install::Provider,
    req: &PromptRun<'_>,
) -> Result<crate::provider_install::Resolved> {
    let path = req
        .env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    crate::provider_install::resolve::resolve_with_path(provider, path.as_deref(), req.working_dir)
}

/// How one attempt of [`run_with_candidates`] failed. Keeps the failure text
/// owned, so the borrowed [`Failure`] handed to the engine can be taken after
/// the attempt's outcome is destructured, and keeps the original error of a
/// model reference the backend refused, to surface unchanged if no fallback
/// remains.
enum AttemptFailure {
    Limited {
        message: String,
        streamed: bool,
        replay: LimitReplay,
    },
    Failed {
        message: String,
        streamed: bool,
    },
    Unusable {
        error: CruiseError,
        message: String,
    },
    Unstarted {
        error: CruiseError,
        message: String,
    },
}

#[derive(Clone, Copy)]
enum LimitReplay {
    Classified,
    Blocked(&'static str),
    LegacyOptIn,
    EffectFree,
}

#[cfg(test)]
tokio::task_local! {
    static DEVIN_SCAN_HOOK: Arc<dyn Fn() + Send + Sync>;
    pub(crate) static DEVIN_TEST_BINARY: std::path::PathBuf;
}

async fn scan_devin_tree(req: &PromptRun<'_>) -> Result<Option<Snapshot>> {
    let root = req
        .working_dir
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    #[cfg(test)]
    let hook = DEVIN_SCAN_HOOK.try_with(Clone::clone).ok();
    let scan = tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        if let Some(hook) = hook {
            hook();
        }
        take_current_snapshot(&root)
    });
    tokio::select! {
        biased;
        () = maybe_cancelled(req.cancel_token) => Err(CruiseError::Interrupted),
        result = scan => Ok(result.ok().and_then(std::result::Result::ok)),
    }
}

async fn devin_limit_replay(
    req: &PromptRun<'_>,
    before: Option<Snapshot>,
    streamed: bool,
    refusal: Option<DevinRefusal>,
    opt_in: bool,
) -> LimitReplay {
    if req.resume.is_some() {
        return LimitReplay::Blocked("resumed session");
    }
    if req
        .cancel_token
        .is_some_and(CancellationToken::is_cancelled)
    {
        return LimitReplay::Blocked("cancelled");
    }
    if streamed {
        return LimitReplay::Blocked("output/tool activity");
    }
    if refusal == Some(DevinRefusal::CleanupFailed) {
        return LimitReplay::Blocked("session cleanup failed");
    }
    let changed = if let Some(before) = before {
        match scan_devin_tree(req).await {
            Err(_) => return LimitReplay::Blocked("cancelled"),
            Ok(after) => after.map(|after| before != after),
        }
    } else {
        None
    };
    if req
        .cancel_token
        .is_some_and(CancellationToken::is_cancelled)
    {
        return LimitReplay::Blocked("cancelled");
    }
    match changed {
        Some(false) if refusal == Some(DevinRefusal::ZeroEffectReport) => LimitReplay::EffectFree,
        Some(false) if opt_in => LimitReplay::LegacyOptIn,
        Some(false) => LimitReplay::Blocked("no zero-effect report"),
        Some(true) => LimitReplay::Blocked("working tree changed"),
        None => LimitReplay::Blocked("working tree comparison unavailable"),
    }
}

fn limit_reset_notice(message: &str) -> String {
    retry::parse_usage_reset(message).map_or_else(
        || "no usable provider reset delay is available".to_owned(),
        |delay| format!("provider reset in {delay:?}"),
    )
}

fn notify_limit_stop(
    on_notice: Option<&(dyn Fn(&str) + Send + Sync)>,
    backend: &str,
    model: Option<&str>,
    reason: &str,
    cooling: bool,
    message: &str,
) {
    if let Some(cb) = on_notice {
        let model = model.unwrap_or("(default)");
        let cooldown = if cooling {
            "; cooling down for 30 minutes"
        } else {
            ""
        };
        let reset = limit_reset_notice(message);
        cb(&format!(
            "Warning: {backend} model {model} hit a usage limit; not switching: {reason}{cooldown}; {reset}\n  Error: {message}"
        ));
    }
}

fn notify_candidate_exhaustion(
    on_notice: Option<&(dyn Fn(&str) + Send + Sync)>,
    engine: &FallbackEngine,
    message: &str,
) {
    if let Some(cb) = on_notice
        && let Some(detail) = engine.exhaustion_detail()
    {
        cb(&format!(
            "Warning: all configured models are unavailable: {detail}\n  Last error: {message}"
        ));
    }
}

impl AttemptFailure {
    /// The failure as the engine sees it, plus whether the turn's text reached
    /// the user.
    fn failure(&self) -> (Failure<'_>, bool) {
        match self {
            AttemptFailure::Limited {
                message,
                streamed,
                replay,
            } => (
                match replay {
                    LimitReplay::LegacyOptIn => Failure::PromptLimited(message),
                    LimitReplay::EffectFree => Failure::EffectFreeLimit(message),
                    LimitReplay::Classified | LimitReplay::Blocked(_) => Failure::Limited(message),
                },
                *streamed,
            ),
            AttemptFailure::Failed { message, streamed } => (Failure::Failed(message), *streamed),
            // Nothing was sent, so nothing was streamed.
            AttemptFailure::Unusable { message, .. } => (Failure::Unusable(message), false),
            AttemptFailure::Unstarted { message, .. } => (Failure::Unstarted(message), false),
        }
    }

    /// The original failure detail, shared with the final error.
    fn message(&self) -> &str {
        match self {
            AttemptFailure::Limited { message, .. }
            | AttemptFailure::Failed { message, .. }
            | AttemptFailure::Unusable { message, .. }
            | AttemptFailure::Unstarted { message, .. } => message,
        }
    }

    /// The error to surface once the engine gives up.
    fn into_error(self) -> CruiseError {
        match self {
            AttemptFailure::Limited { message, .. } | AttemptFailure::Failed { message, .. } => {
                CruiseError::CommandError(message)
            }
            AttemptFailure::Unusable { error, .. } | AttemptFailure::Unstarted { error, .. } => {
                error
            }
        }
    }

    /// Safe fixed category when no retry class is available.
    fn error_type(&self) -> &'static str {
        match self {
            AttemptFailure::Unusable { error, .. } | AttemptFailure::Unstarted { error, .. } => {
                error.telemetry_type()
            }
            AttemptFailure::Limited { .. } | AttemptFailure::Failed { .. } => "command_error",
        }
    }
}

enum AttemptCompletion {
    Done(PromptOutcome),
    Retry(AttemptFailure),
    Barrier(AttemptFailure),
}
// SDK-only configurations keep the historical classified retry path.
// New backend candidates additionally require positive replay-safety evidence.
#[cfg(test)]
async fn run_with_fallback(
    req: &PromptRun<'_>,
    label: &'static str,
    policy: Option<Arc<RetryPolicy>>,
    mut start: impl FnMut(Option<&str>) -> Result<std::sync::mpsc::Receiver<StreamChunk>>,
) -> Result<PromptOutcome> {
    run_with_candidates(
        req,
        Sdk::from_name(label).unwrap_or(Sdk::Jcode).into(),
        policy,
        None,
        None,
        |_, model| start(model).map_err(PromptAttemptError::Stop),
    )
    .await
    .map(|(output, _)| output)
}

#[cfg(test)]
async fn run_with_candidates(
    req: &PromptRun<'_>,
    base: PromptBackend,
    policy: Option<Arc<RetryPolicy>>,
    candidates: Option<ModelCandidates>,
    command_prompt: Option<&str>,
    start: impl FnMut(
        Sdk,
        Option<&str>,
    )
        -> std::result::Result<std::sync::mpsc::Receiver<StreamChunk>, PromptAttemptError>,
) -> Result<(PromptOutcome, bool)> {
    let candidates = candidates.map(|runnable| PreparedCandidates {
        runnable,
        permission_rejected: Vec::new(),
    });
    let mut start = start;
    run_with_candidates_inner(
        req,
        base,
        policy,
        candidates,
        command_prompt,
        (false, true),
        |sdk, model, _| start(sdk, model),
    )
    .await
}

#[expect(
    clippy::too_many_lines,
    reason = "Keep attempt completion and retry decisions in one lifecycle loop"
)]
async fn run_with_candidates_inner(
    req: &PromptRun<'_>,
    base: PromptBackend,
    policy: Option<Arc<RetryPolicy>>,
    candidates: Option<PreparedCandidates>,
    command_prompt: Option<&str>,
    (strict_isolation, on_host): (bool, bool),
    mut start: impl FnMut(
        Sdk,
        Option<&str>,
        Option<String>,
    ) -> std::result::Result<
        std::sync::mpsc::Receiver<StreamChunk>,
        PromptAttemptError,
    >,
) -> Result<(PromptOutcome, bool)> {
    let explicit_backends = candidates.is_some();
    let availability = crate::model_selection::availability(req.model, base.clone())?;
    let on_delta = req.stream.and_then(|s| s.on_stdout);
    let PreparedCandidates {
        runnable: candidates,
        permission_rejected,
    } = candidates.unwrap_or_else(|| PreparedCandidates {
        runnable: resolve_candidates(req.model, base.clone()),
        permission_rejected: Vec::new(),
    });
    // Mixed chains (a command or Devin candidate) require typed replay
    // evidence, not a retry classification based on error text alone.
    let typed_replay = candidates
        .iter()
        .any(|candidate| candidate.backend != Sdk::Jcode.into());
    let primary = &candidates[0];
    let conversation = step_conversation::current().filter(|_| !typed_replay);
    if explicit_backends && let Some(policy) = &policy {
        policy.validate_candidates(&candidates)?;
    }
    let mut engine = FallbackEngine::from_candidates(
        availability,
        policy,
        base,
        &candidates,
        req.max_retries,
        explicit_backends,
    );
    engine.set_permission_rejections(permission_rejected);
    let mut model_reported = false;
    let startup_reason = engine.startup_reason().cloned();
    if engine.startup_blocked() {
        let mut message = "all configured models are unavailable".to_owned();
        if let Some(detail) = engine.exhaustion_detail() {
            message.push_str(": ");
            message.push_str(&detail);
        }
        if let Some(cb) = req.on_notice {
            cb(&format!("Warning: {message}"));
        }
        return Err(if strict_isolation {
            no_isolatable_candidate_error()
        } else {
            CruiseError::Other(message)
        });
    }
    let mut startup_switch = engine.take_startup_switch();
    if let Some((from, to)) = &startup_switch
        && let Some(cb) = req.on_notice
    {
        let transition = transition_notice(&primary.backend, Some(from), engine.backend(), to);
        let reason = match &startup_reason {
            Some(Unavailable::TimeWindow(window)) => format!("disabled during `{window}`"),
            Some(Unavailable::CoolingDown(remaining)) => format!(
                "still cooling down from an earlier failure, {}s remaining",
                remaining
                    .as_secs()
                    .saturating_add(u64::from(remaining.subsec_nanos() > 0))
            ),
            None => "unusable".to_owned(),
        };
        cb(&format!("Warning: Fallback: {transition} ({reason})"));
    }

    let mut attempt_number = 0;
    // A legacy opt-in refusal has uncertain effects, so later terminal errors
    // must retain replay protection even if the final attempt never started.
    let mut sent_prompt_refused = false;
    loop {
        if req
            .cancel_token
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CruiseError::Interrupted);
        }
        attempt_number += 1;
        let backend = engine.backend().clone();
        // The candidates were checked already. This holds for whatever a
        // fallback chain adds to them.
        if !on_host && backend != Sdk::Jcode.into() {
            return Err(CruiseError::InvalidStepConfig(
                "a prompt of a microVM run can only fall back to models that run through jcode"
                    .into(),
            ));
        }
        let label = backend.label();
        let model = engine.model().map(str::to_string);
        let attempt = crate::telemetry::Operation::attempt(attempt_number, label, model.as_deref());
        if let Some((from, to)) = startup_switch.take() {
            let _guard = attempt.context().attach();
            let reason = match &startup_reason {
                Some(Unavailable::TimeWindow(_)) => "model_time_window",
                _ => "model_cooldown",
            };
            crate::telemetry::record_retry("fallback", reason, 1, Some(&from), Some(&to));
        }
        let mut usage = UsageAccumulator::default();
        let completion = async {
            let sdk = match &backend {
                PromptBackend::Command(command) => {
                    if !model_reported {
                        notify_model_notice(req.on_notice, model.as_deref(), label);
                        model_reported = true;
                    }
                    let resolved = crate::engine::resolve_command_with_model(command, model.as_deref())
                        .map_err(|_| CruiseError::InvalidStepConfig(
                            "model candidate command has an invalid template; check `{model}` escaping".to_owned(),
                        ))?;
                    let model_arg = model.as_deref().filter(|_| !resolved.consumed_model_placeholder);
                    return match run_prompt_once(
                        &resolved.command, model_arg, command_prompt.unwrap_or(req.prompt),
                        req.env, req.cancel_token, req.working_dir, req.stream,
                    ).await {
                        Ok(result) => Ok(AttemptCompletion::Done(PromptOutcome { result, final_message: None, session_id: None })),
                        Err(PromptAttemptError::Safe(error)) => Ok(AttemptCompletion::Retry(AttemptFailure::Unstarted {
                            message: error.to_string(), error,
                        })),
                        Err(PromptAttemptError::Stop(error)) => Err(error),
                    };
                }
                PromptBackend::Sdk(sdk) => *sdk,
            };
            let snapshot = if sdk == Sdk::Devin {
                scan_devin_tree(req).await?
            } else {
                None
            };
            let cooldown_model = if sdk == Sdk::Devin
                && engine.cooldown_applies(jcode_fallback::RetryClass::RateLimit, model.as_deref())
            {
                model.clone()
            } else {
                None
            };
            if req.cancel_token.is_some_and(CancellationToken::is_cancelled) {
                return Err(CruiseError::Interrupted);
            }
            if let Some(cb) = req.on_notice
                && conversation.as_ref().is_some_and(|c| c.ran_commands())
            {
                cb("Warning: commands detached by an earlier attempt (`&`, `nohup`) may still be running; check for leftover processes.");
            }
            let rx_std = match start(sdk, model.as_deref(), cooldown_model) {
                Ok(rx_std) => rx_std,
                Err(PromptAttemptError::Safe(error)) if req.resume.is_none() => {
                    return Ok(AttemptCompletion::Retry(AttemptFailure::Unstarted { message: error.to_string(), error }));
                }
                Err(PromptAttemptError::Stop(error)) if !typed_replay && req.resume.is_none() => {
                    return Ok(AttemptCompletion::Retry(AttemptFailure::Unusable {
                        message: error.to_string(),
                        error,
                    }));
                }
                Err(PromptAttemptError::Safe(error) | PromptAttemptError::Stop(error)) => return Err(error),
            };
            if !model_reported {
                notify_model_notice(req.on_notice, model.as_deref(), label);
                model_reported = true;
            }
            let session_callback = |id: &str| {
                req.on_session_id.map_or(Ok(()), |callback| {
                    callback(&SdkSessionId {
                        sdk,
                        id: id.to_owned(),
                    })
                })
            };
            let folded = stream_to_outcome(
                rx_std,
                on_delta,
                Some(&session_callback),
                req.cancel_token,
                &mut usage,
            )
            .await?;
            let streamed = folded.streamed;
            // Unless Devin supplies separate proof, do not replay a sent
            // prompt in a typed chain or a resumed session.
            let cancelled = req.cancel_token.is_some_and(CancellationToken::is_cancelled);
            let retry_barrier = folded.retry_barrier || req.resume.is_some() || typed_replay;
            match folded.outcome {
                ChunkOutcome::Done {
                    output,
                    final_message,
                    session,
                } => {
                    Ok(AttemptCompletion::Done(PromptOutcome {
                        result: PromptResult {
                            output,
                            stderr: String::new(),
                        },
                        final_message,
                        session_id: session.map(|id| SdkSessionId { sdk, id }),
                    }))
                }
                ChunkOutcome::Closed { .. } => Err(CruiseError::Other(format!(
                    "{label} stream closed before completion"
                ))),
                ChunkOutcome::Limited { message, .. } => {
                    Ok(if retry_barrier || cancelled {
                        let reason = if req.resume.is_some() {
                            "resumed session"
                        } else if cancelled {
                            "cancelled"
                        } else if sdk == Sdk::Devin || streamed {
                            "output/tool activity"
                        } else {
                            "no zero-effect report"
                        };
                        AttemptCompletion::Barrier(AttemptFailure::Limited {
                            message, streamed, replay: LimitReplay::Blocked(reason),
                        })
                    } else {
                        AttemptCompletion::Retry(AttemptFailure::Limited {
                            message, streamed, replay: LimitReplay::Classified,
                        })
                    })
                }
                ChunkOutcome::DevinLimited(message, refusal) => {
                    let replay = devin_limit_replay(req, snapshot, streamed, refusal,
                        engine.resends_after_prompt_limit()).await;
                    let failed = AttemptFailure::Limited { message, streamed, replay };
                    Ok(match replay {
                        LimitReplay::LegacyOptIn | LimitReplay::EffectFree => AttemptCompletion::Retry(failed),
                        _ => AttemptCompletion::Barrier(failed),
                    })
                }
                ChunkOutcome::Unstarted(message)
                    if typed_replay && !folded.retry_barrier && req.resume.is_none() =>
                {
                    Ok(AttemptCompletion::Retry(AttemptFailure::Unstarted {
                        error: CruiseError::CommandError(message.clone()),
                        message,
                    }))
                }
                ChunkOutcome::Unstarted(message) | ChunkOutcome::Failed { message, .. } => {
                    let failed = AttemptFailure::Failed { message, streamed };
                    Ok(if retry_barrier {
                        AttemptCompletion::Barrier(failed)
                    } else {
                        AttemptCompletion::Retry(failed)
                    })
                }
            }
        }
        .with_context(attempt.context())
        .await;

        let outcome = match &completion {
            Ok(AttemptCompletion::Done(_)) => Some("success"),
            Ok(AttemptCompletion::Retry(AttemptFailure::Unusable { .. })) => None,
            Ok(
                AttemptCompletion::Retry(AttemptFailure::Limited { .. })
                | AttemptCompletion::Barrier(AttemptFailure::Limited { .. }),
            ) => Some("limited"),
            Err(CruiseError::Interrupted) => Some("interrupted"),
            Ok(_) | Err(_) => Some("error"),
        };
        if let (Some(scope), Some(outcome)) = (req.usage, outcome) {
            record_attempt(
                scope,
                label,
                model.as_deref(),
                u64::try_from(attempt_number).unwrap_or(u64::MAX),
                outcome,
                &if backend.is_command() {
                    UsageField::Unavailable {
                        reason: "command_backend",
                    }
                } else {
                    usage.into_field("not_reported")
                },
            );
        }

        let failed = match completion {
            Err(error) => {
                let failed: Result<(PromptOutcome, bool)> = Err(if typed_replay {
                    error.forbid_prompt_replay()
                } else {
                    error
                });
                attempt.finish_result(&failed);
                return failed;
            }
            Ok(AttemptCompletion::Done(outcome)) => {
                attempt.finish("success");
                return Ok((outcome, backend.is_command()));
            }
            Ok(AttemptCompletion::Barrier(failed)) => {
                let (failure, _) = failed.failure();
                let class = engine.classify_failure(failure);
                if let AttemptFailure::Limited {
                    replay: LimitReplay::Blocked(reason),
                    ..
                } = &failed
                {
                    if let Some(class) = class {
                        let cooling = if backend == Sdk::Devin.into() {
                            engine.cooldown_applies(class, model.as_deref())
                        } else {
                            engine.cool_down(class)
                        };
                        notify_limit_stop(
                            req.on_notice,
                            label,
                            model.as_deref(),
                            reason,
                            cooling,
                            failed.message(),
                        );
                    }
                    // A confirmed Devin refusal keeps its original error and
                    // replay barrier even if cancellation invalidated proof.
                    // Cancellation before a limit or during a retry is still
                    // reported as Interrupted.
                    if backend != Sdk::Devin.into()
                        && req
                            .cancel_token
                            .is_some_and(CancellationToken::is_cancelled)
                    {
                        attempt.finish("interrupted");
                        return Err(CruiseError::Interrupted);
                    }
                    notify_candidate_exhaustion(req.on_notice, &engine, failed.message());
                }
                let error_type = class.map_or_else(|| failed.error_type(), retry::telemetry_type);
                attempt.set_error_type(error_type);
                attempt.finish("error");
                let error = failed.into_error();
                return Err(if typed_replay {
                    error.forbid_prompt_replay()
                } else {
                    error
                });
            }
            Ok(AttemptCompletion::Retry(failed)) => {
                sent_prompt_refused |= matches!(
                    failed,
                    AttemptFailure::Limited {
                        replay: LimitReplay::LegacyOptIn,
                        ..
                    }
                );
                failed
            }
        };

        if let Some(error) = conversation.as_ref().and_then(|c| c.stop_error()) {
            attempt.set_error_type(failed.error_type());
            attempt.finish("error");
            return Err(error);
        }
        let (failure, streamed) = failed.failure();
        let (action, retry_class) = {
            let _guard = attempt.context().attach();
            let (action, retry_class) = engine.next_with_class(failure, streamed);
            if let Some(class) = retry_class {
                match &action {
                    RetryAction::Switch {
                        from,
                        to,
                        attempt: retry_attempt,
                        ..
                    } => crate::telemetry::record_retry(
                        "fallback",
                        retry::telemetry_type(class),
                        *retry_attempt,
                        from.as_deref(),
                        Some(to.as_str()),
                    ),
                    RetryAction::Backoff {
                        attempt: retry_attempt,
                        ..
                    } => {
                        crate::telemetry::record_retry(
                            "backoff",
                            retry::telemetry_type(class),
                            *retry_attempt,
                            model.as_deref(),
                            model.as_deref(),
                        );
                    }
                    RetryAction::GiveUp => {}
                }
            }
            (action, retry_class)
        };
        attempt
            .set_error_type(retry_class.map_or_else(|| failed.error_type(), retry::telemetry_type));
        attempt.finish("error");
        let delay = match action {
            RetryAction::GiveUp => {
                // A refused Devin prompt was already sent, so its error keeps
                // replay protection only if its effects were uncertain.
                if matches!(
                    failure,
                    Failure::PromptLimited(_) | Failure::EffectFreeLimit(_)
                ) {
                    let cooling = retry_class
                        .is_some_and(|class| engine.cooldown_applies(class, model.as_deref()));
                    notify_limit_stop(
                        req.on_notice,
                        label,
                        model.as_deref(),
                        engine.limit_stop_reason(failure),
                        cooling,
                        failed.message(),
                    );
                }
                notify_candidate_exhaustion(req.on_notice, &engine, failed.message());
                if let Some(cb) = req.on_notice
                    && let Some(notice) = conversation.as_ref().and_then(|c| c.kept_notice())
                {
                    cb(&notice);
                }
                let error = if strict_isolation
                    && matches!(
                        retry_class,
                        Some(
                            jcode_fallback::RetryClass::ModelUnusable
                                | jcode_fallback::RetryClass::LaunchUnavailable
                        )
                    ) {
                    no_isolatable_candidate_error()
                } else {
                    failed.into_error()
                };
                return Err(if sent_prompt_refused {
                    error.forbid_prompt_replay()
                } else {
                    error
                });
            }
            RetryAction::Switch {
                from,
                to,
                detail,
                attempt,
                of,
            } => {
                if let Some(cb) = req.on_notice {
                    let transition =
                        transition_notice(&backend, from.as_deref(), engine.backend(), &to);
                    let detail = if matches!(failed, AttemptFailure::Limited { .. }) {
                        let reset = limit_reset_notice(failed.message());
                        let cooldown = if retry_class
                            .is_some_and(|class| engine.cooldown_applies(class, from.as_deref()))
                        {
                            format!(
                                "; {} excluded for 30 minutes",
                                from.as_deref().unwrap_or_default()
                            )
                        } else {
                            String::new()
                        };
                        let replay_reason = match failure {
                            Failure::EffectFreeLimit(_) => "; effect-free refusal",
                            Failure::PromptLimited(_) => "; legacy opt-in for an unproven refusal",
                            _ => "",
                        };
                        format!("{detail}{replay_reason}; {reset}{cooldown}")
                    } else {
                        detail
                    };
                    cb(&format!(
                        "Warning: Fallback: {transition} ({detail}, attempt {attempt}/{of})\n  Error: {}",
                        failed.message(),
                    ));
                }
                model_reported = false;
                // A switch runs immediately; the wait below is still the
                // cancellation checkpoint every retry passes through.
                Duration::ZERO
            }
            RetryAction::Backoff {
                delay,
                class,
                attempt,
                of,
            } => {
                if let Some(cb) = req.on_notice {
                    if matches!(failure, Failure::EffectFreeLimit(_)) {
                        let cooldown = if engine.cooldown_applies(class, model.as_deref()) {
                            "; cooling down for 30 minutes from refusal"
                        } else {
                            ""
                        };
                        let model = model.as_deref().unwrap_or("(default)");
                        cb(&format!(
                            "Effect-free usage limit for {label} model {model}. Retrying in {delay:?} after provider reset ({attempt}/{of}){cooldown}\n  Error: {}",
                            failed.message(),
                        ));
                    } else {
                        cb(&format!(
                            "{} detected. Retrying in {:.1}s... ({attempt}/{of})",
                            class.label(),
                            delay.as_secs_f64(),
                        ));
                    }
                }
                delay
            }
        };
        tokio::select! {
            biased;
            () = maybe_cancelled(req.cancel_token) => return Err(CruiseError::Interrupted),
            () = tokio::time::sleep(delay) => {}
        }
    }
}

/// Cancels the owned attempt when its caller drops the execution future. The
/// worker remains responsible for stopping and reaping its process tree.
struct SdkAttemptGuard(CancellationToken);

impl Drop for SdkAttemptGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

async fn run_sdk(
    req: PromptRun<'_>,
    sandbox_access: crate::backend::jcode::SandboxAccess,
    base: PromptBackend,
    candidates: Option<PreparedCandidates>,
    command_prompt: Option<&str>,
    strict_isolation: bool,
) -> Result<(PromptOutcome, bool)> {
    let cancel = req
        .cancel_token
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    if cancel.is_cancelled() {
        return Err(CruiseError::Interrupted);
    }
    let _guard = SdkAttemptGuard(cancel.clone());
    let req = PromptRun {
        cancel_token: Some(&cancel),
        ..req
    };
    let subagent = req
        .subagent_model
        .map(|entry| resolve_entry(entry, Sdk::Jcode));
    // Only a chain made of jcode alone continues a conversation.
    let jcode_only = candidates
        .as_ref()
        .map_or(base == Sdk::Jcode.into(), |candidates| {
            candidates
                .runnable
                .iter()
                .all(|candidate| candidate.backend == Sdk::Jcode.into())
        });
    // A guest's conversation is never saved: `ensure_leaves_host_alone` refused
    // one that already exists.
    let on_host = sandbox_access.tools.on_host();
    let conversation = step_conversation::current().filter(|_| jcode_only && on_host);
    // Boxed: the retry state machine is large and `run_sdk` is nested in many futures.
    Box::pin(run_with_candidates_inner(
        &req,
        base,
        retry::active_policy(),
        candidates,
        command_prompt,
        (strict_isolation, on_host),
        |sdk, model_ref, cooldown_model| {
            if sandbox_access.require_bubblewrap
                && req
                    .cancel_token
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(PromptAttemptError::Stop(CruiseError::Interrupted));
            }
            if req.strict_resume
                && let Some(saved) = req.resume.as_ref().filter(|saved| saved.sdk != sdk)
            {
                return Err(PromptAttemptError::Stop(CruiseError::InvalidStepConfig(format!(
                    "cannot continue a {} conversation on {sdk}; verification needs the saved conversation",
                    saved.sdk
                ))));
            }
            if sdk == Sdk::Devin {
                return stream_devin_agent(
                    build_devin_config(&req, model_ref)?,
                    req.prompt.to_string(),
                    cooldown_model,
                );
            }
            let subagent_model = subagent
                .as_ref()
                .and_then(|candidate| candidate.model.as_deref());
            let mut config = build_jcode_config_with_access(
                &req,
                model_ref,
                subagent_model,
                &sandbox_access,
                |provider, req| {
                    if on_host {
                        return resolve_for_request(provider, req);
                    }
                    // The placement names the pinned release. Nothing that the
                    // environment or `PATH` offers may replace it.
                    Ok(crate::provider_install::Resolved {
                        program: std::path::PathBuf::new(),
                        source: crate::provider_install::Source::Override,
                    })
                },
            )
            .map_err(PromptAttemptError::Stop)?;
            config.conversation.clone_from(&conversation);
            stream_jcode_agent(config, req.prompt.to_string())
        },
    ))
    .await
}

/// Reject requests `sdk: devin` cannot honor before any process starts.
fn validate_devin_request(req: &PromptRun<'_>, index: usize) -> Result<()> {
    let unsupported = if req.computer_use {
        Some("computer_use (desktop control is a jcode tool)")
    } else if req.subagent_model.is_some() {
        Some("subagent_model")
    } else {
        None
    };
    match unsupported {
        Some(feature) => Err(CruiseError::InvalidStepConfig(format!(
            "model candidate #{} uses `sdk: devin`, which cannot honor {feature}",
            index + 1
        ))),
        None => Ok(()),
    }
}

/// A missing Devin CLI proves no prompt was sent, so a mixed chain may fall
/// back; every other setup error stops the request.
fn build_devin_config(
    req: &PromptRun<'_>,
    model_ref: Option<&str>,
) -> std::result::Result<DevinRunnerConfig, PromptAttemptError> {
    let stop = PromptAttemptError::Stop;
    let path = req
        .env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    let current_dir = || std::env::current_dir().map_err(|error| stop(error.into()));
    let cwd = match req.working_dir {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => current_dir()?.join(dir),
        None => current_dir()?,
    };
    let model = model_ref
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    if let Some(model) = &model {
        devin::validate_model(model).map_err(stop)?;
    }
    let resolve = || {
        devin::resolve_binary(path.as_deref(), Some(&cwd)).map_err(|error| match error {
            devin::ResolveError::NotFound(error) => PromptAttemptError::Safe(error),
            devin::ResolveError::Invalid(error) => stop(error),
        })
    };
    #[cfg(test)]
    let binary = DEVIN_TEST_BINARY
        .try_with(Clone::clone)
        .map_or_else(|_| resolve(), Ok)?;
    #[cfg(not(test))]
    let binary = resolve()?;
    Ok(DevinRunnerConfig {
        trust_workspace: crate::trust::trust_workspace(),
        binary,
        model,
        cwd,
        env: req.env.clone(),
        permission: req.permission,
        tool_policy: req.tool_policy.clone(),
        tools: req.tools.clone(),
        mcp_servers: req.mcp_servers.clone(),
        resume_session_id: resume_for(req, Sdk::Devin),
        strict_resume: req.strict_resume,
        keep_session: keeps_conversation(req),
        cancel: req.cancel_token.cloned(),
    })
}

/// Whether the caller may continue this conversation in a later turn.
fn keeps_conversation(req: &PromptRun<'_>) -> bool {
    req.resume.is_some()
        || req.on_session_id.is_some()
        || req.tools.iter().any(|tool| {
            matches!(
                tool.name.as_str(),
                crate::sdk_tools::SUBMIT_PLAN_TOOL | crate::sdk_tools::UPDATE_PLAN_TOOL
            )
        })
}

#[cfg(test)]
fn build_jcode_config_with(
    req: &PromptRun<'_>,
    model_ref: Option<&str>,
    subagent_model: Option<&str>,
    resolver: impl FnOnce(
        crate::provider_install::Provider,
        &PromptRun<'_>,
    ) -> Result<crate::provider_install::Resolved>,
) -> Result<JcodeRunnerConfig> {
    build_jcode_config_with_access(
        req,
        model_ref,
        subagent_model,
        &crate::backend::jcode::SandboxAccess::default(),
        resolver,
    )
}

fn build_jcode_config_with_access(
    req: &PromptRun<'_>,
    model_ref: Option<&str>,
    subagent_model: Option<&str>,
    sandbox_access: &crate::backend::jcode::SandboxAccess,
    resolver: impl FnOnce(
        crate::provider_install::Provider,
        &PromptRun<'_>,
    ) -> Result<crate::provider_install::Resolved>,
) -> Result<JcodeRunnerConfig> {
    let (provider, model, effort) = jcode::parse_model_ref(model_ref)?;
    if model.is_none() {
        return Err(CruiseError::InvalidStepConfig(format!(
            "model reference '{}' for `sdk: jcode` does not identify a model",
            model_ref.unwrap_or("<unset>")
        )));
    }
    let has_subagent_model = subagent_model.is_some();
    let has_subagent_effort =
        subagent_model.is_some_and(|model| split_thinking_suffix(model.trim()).1.is_some());
    let (subagent_provider, worker_model, _) = jcode::parse_model_ref(subagent_model)?;
    if has_subagent_effort || (has_subagent_model && worker_model.is_none()) {
        return Err(CruiseError::InvalidStepConfig(
            "subagent_model for `sdk: jcode` must identify a model without an effort suffix"
                .to_owned(),
        ));
    }
    let provider_installation = resolver(crate::provider_install::Provider::Jcode, req)?;
    #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
    let binary = Some(provider_installation.program);
    #[cfg(not(all(target_os = "linux", feature = "jcode-bubblewrap")))]
    let binary = provider_installation.explicit_path();
    Ok(JcodeRunnerConfig {
        trust_workspace: crate::trust::trust_workspace(),
        binary,
        sandbox_access: sandbox_access.clone(),
        model,
        provider,
        effort,
        subagent_provider,
        subagent_model: worker_model,
        cwd: req.working_dir.map(Path::to_path_buf),
        resume_session_id: resume_for(req, Sdk::Jcode),
        tools: req.tools.clone(),
        env: req.env.clone(),
        mcp_servers: req.mcp_servers.clone(),
        computer_use: req.computer_use,
        permission: req.permission,
        tool_policy: req.tool_policy.clone(),
        cancel: req.cancel_token.cloned(),
        keep_session_home: keeps_conversation(req),
        // Set by `run_sdk`, which knows whether the whole chain is jcode.
        conversation: None,
    })
}

#[cfg(test)]
mod tests {
    mod mixed_tests;

    use super::*;

    fn fixture_resolver(
        provider: crate::provider_install::Provider,
    ) -> crate::provider_install::Resolved {
        crate::provider_install::Resolved {
            program: provider.binary_name().into(),
            source: crate::provider_install::Source::Path,
        }
    }

    fn build_jcode_config(
        req: &PromptRun<'_>,
        model: Option<&str>,
        subagent: Option<&str>,
    ) -> Result<JcodeRunnerConfig> {
        super::build_jcode_config_with(req, model, subagent, |provider, _| {
            Ok(fixture_resolver(provider))
        })
    }
    use std::sync::{LazyLock, Mutex};

    use crate::backend::effort::EffortLevel;
    use crate::backend::stream::LimitError;
    use crate::test_support::{EnvGuard, lock_process, prepend_to_path, set_fake_home};

    static EMPTY_MCP_SERVERS: LazyLock<crate::config::McpServers> =
        LazyLock::new(crate::config::McpServers::new);

    fn fixture_model(model: Option<&str>) -> Option<&'static ModelSpec> {
        model.map(|model| &*Box::leak(Box::new(ModelSpec::Single(model.to_owned()))))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn require_bubblewrap_runs_command_backend_unconfined_with_warning() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let marker = temp.path().join("command-ran");
        let env = HashMap::new();
        let notices = Mutex::new(Vec::new());
        let notice = |message: &str| {
            notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        };
        let mut req = base_req(&env);
        req.on_notice = Some(&notice);
        let outcome = Executor::Command {
            command: vec!["touch".to_owned(), marker.to_string_lossy().into_owned()],
        }
        .run_with_jcode_access(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|error| panic!("command backend must run unconfined: {error}"));
        assert!(marker.exists());
        assert_eq!(outcome.result.output, "");
        assert!(
            notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .any(|message| message.contains(
                    "Warning: Fallback: Bubblewrap isolation unavailable; running command backend without isolation"
                ))
        );
    }

    #[cfg(not(all(target_os = "linux", feature = "jcode-bubblewrap")))]
    #[test]
    fn bubblewrap_availability_is_false_without_linux_feature() {
        assert!(!crate::backend::jcode::bubblewrap_available());
    }
    #[test]
    fn unavailable_bubblewrap_runs_unconfined_with_warning() {
        let notices = Mutex::new(Vec::new());
        let notice = |message: &str| {
            notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        };
        assert!(!super::resolve_bubblewrap_isolation(
            true,
            false,
            None,
            Some(&notice)
        ));
        assert!(super::resolve_bubblewrap_isolation(
            true,
            true,
            None,
            Some(&notice)
        ));
        assert_eq!(
            *notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ["Warning: Fallback: Bubblewrap isolation unavailable; running without isolation"]
        );
    }

    #[test]
    fn bubblewrap_isolation_follows_sdk_presence_in_mixed_chains() {
        let notices = Mutex::new(Vec::new());
        let notice = |message: &str| {
            notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(message.to_owned());
        };
        // A mixed chain isolates its SDK candidates even though a command candidate is present.
        assert!(super::resolve_run_isolation(
            true,
            true,
            || true,
            Some(super::Unconfined::Command),
            Some(&notice)
        ));
        assert!(
            notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        // Pure command execution never isolates and warns on the command path.
        assert!(!super::resolve_run_isolation(
            true,
            false,
            || true,
            Some(super::Unconfined::Command),
            Some(&notice)
        ));
        // Devin never runs inside Cruise's Bubblewrap sandbox.
        assert!(!super::resolve_run_isolation(
            true,
            false,
            || true,
            Some(super::Unconfined::Devin),
            Some(&notice)
        ));
        assert_eq!(
            *notices
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [
                "Warning: Fallback: Bubblewrap isolation unavailable; running command backend without isolation",
                "Warning: Fallback: Bubblewrap isolation unavailable; running devin backend without isolation"
            ]
        );
    }

    #[tokio::test]
    async fn resumed_jcode_failure_keeps_its_checkpoint_without_replaying() {
        let model: ModelSpec = serde_yaml::from_str(
            "[runtime/order-first:high, runtime/order-middle:medium, runtime/order-last:low]",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let env = HashMap::from([("SDK_ENV".to_owned(), "preserved".to_owned())]);
        let checkpoints = Mutex::new(Vec::new());
        let callback = |session: &SdkSessionId| {
            checkpoints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(session.clone());
            Ok(())
        };
        let mut req = base_req(&env);
        req.model = Some(&model);
        req.max_retries = 1;
        req.resume = Some(SdkSessionId {
            sdk: Sdk::Jcode,
            id: "caller-session".to_owned(),
        });
        req.on_session_id = Some(&callback);
        let mut attempts = Vec::new();
        let outcome = run_with_candidates(
            &req,
            Sdk::Jcode.into(),
            Some(fast_policy(&[])),
            None,
            None,
            |sdk, model| {
                attempts.push((sdk, model.map(str::to_owned), resume_for(&req, sdk)));
                let (ready, _rx) = std::sync::mpsc::channel();
                Ok(canned(vec![
                    StreamChunk::SessionReady {
                        id: "caller-session".into(),
                        ready,
                    },
                    StreamChunk::Error("API Error: 404 model not found".into()),
                ]))
            },
        )
        .await;
        assert!(
            matches!(outcome, Err(CruiseError::CommandError(message)) if message.contains("model not found"))
        );
        assert_eq!(
            attempts,
            [(
                Sdk::Jcode,
                Some("runtime/order-first:high".into()),
                Some("caller-session".into())
            )]
        );
        assert_eq!(
            *checkpoints
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            [SdkSessionId {
                sdk: Sdk::Jcode,
                id: "caller-session".into()
            }],
        );
    }

    #[tokio::test]
    async fn command_candidate_rejects_an_sdk_resume_before_spawning() {
        let env = HashMap::new();
        let model: ModelSpec = serde_yaml::from_str("[legacy, {sdk: jcode, model: fallback}]")
            .unwrap_or_else(|error| panic!("{error}"));
        let mut req = base_req(&env);
        req.model = Some(&model);
        req.resume = Some(SdkSessionId {
            sdk: Sdk::Jcode,
            id: "must-not-forward".into(),
        });
        let result = Executor::Command {
            command: vec!["must-not-start".to_owned()],
        }
        .run(req)
        .await;
        assert!(matches!(result, Err(CruiseError::InvalidStepConfig(_))));
    }

    #[tokio::test]
    async fn direct_request_rejects_unknown_sdk_qualified_model_before_spawning() {
        let env = HashMap::new();
        let model: ModelSpec = serde_yaml::from_str("[{sdk: unsupported, model: fallback}]")
            .unwrap_or_else(|error| panic!("{error}"));
        let mut req = base_req(&env);
        req.model = Some(&model);
        assert!(matches!(
            Executor::Jcode.run(req).await,
            Err(CruiseError::InvalidStepConfig(_))
        ));
    }

    fn command_executor() -> Executor {
        Executor::Command {
            command: vec!["claude".to_string(), "-p".to_string()],
        }
    }

    fn jcode_executor() -> Executor {
        Executor::Jcode
    }

    #[test]
    fn normalized_step_overrides_match_capability_selection() {
        for (global, step, expected_len) in [
            ("[provider/main:high, fallback]", "provider/main:low", 2),
            ("[provider/main:high, fallback]", "provider/other:low", 1),
        ] {
            let global: ModelSpec = serde_yaml::from_str(global)
                .unwrap_or_else(|error| panic!("invalid step model fixture: {error}"));
            let executor = Executor::new(Some("jcode"), &[]);
            let selected = executor
                .step_model(Some(step), Some(&global))
                .unwrap_or_else(|| panic!("step override must select a model"));
            let execution = resolve_candidates(Some(&selected), Sdk::Jcode);
            let capability =
                crate::model_selection::select_step_model(Some(&global), Some(step), Sdk::Jcode);
            assert_eq!(execution, capability);
            assert_eq!(execution.len(), expected_len);
            assert_eq!(execution[0].model.as_deref(), Some(step));
        }
    }

    #[test]
    fn candidate_object_command_chain_follows_origin_and_effective_command() {
        let mixed: ModelSpec =
            serde_yaml::from_str("[{model: main, sdk: jcode}, {model: cli, command: [cli]}]")
                .unwrap_or_else(|error| panic!("mixed fixture: {error}"));
        let sdk_only: ModelSpec =
            serde_yaml::from_str("[{model: main, sdk: jcode}, {model: spare, sdk: jcode}]")
                .unwrap_or_else(|error| panic!("SDK fixture: {error}"));
        let scalar: ModelSpec =
            serde_yaml::from_str("cli").unwrap_or_else(|error| panic!("scalar fixture: {error}"));
        let jcode = Executor::new(None, &[]);
        let command = Executor::new(None, &["cli".to_string()]);

        assert!(jcode.candidate_object_command_chain(None, Some(&mixed)));
        assert!(
            !jcode.candidate_object_command_chain(Some("other"), Some(&mixed)),
            "a non-matching override narrows to the single-SDK compatibility path"
        );
        assert!(
            command.candidate_object_command_chain(Some("other"), Some(&mixed)),
            "the same override narrows to a command under a command default and must not escape"
        );
        assert!(!jcode.candidate_object_command_chain(None, Some(&sdk_only)));
        assert!(!command.candidate_object_command_chain(None, Some(&scalar)));
    }

    #[test]
    fn new_picks_command_when_sdk_unset() {
        let e = Executor::new(None, &["claude".to_string()]);
        assert!(!e.is_sdk());
        assert!(matches!(e, Executor::Command { .. }));
    }

    /// Neither `sdk` nor `command` set: the workflow runs on the default
    /// backend, which is what makes that combination valid at all (see
    /// [`crate::config::validate_sdk`]).
    #[test]
    fn new_picks_jcode_when_neither_sdk_nor_command_is_set() {
        let e = Executor::new(None, &[]);
        assert!(e.is_sdk());
        assert!(matches!(e, Executor::Jcode));
    }

    /// Unsupported SDK values never resolve to a working backend.
    #[tokio::test]
    async fn new_refuses_an_unsupported_sdk_value_instead_of_defaulting_to_jcode() {
        let e = Executor::new(Some("unsupported"), &[]);
        assert!(!e.is_sdk());
        assert!(matches!(e, Executor::Unsupported { .. }));

        let env = std::collections::HashMap::new();
        let result = e
            .run(PromptRun {
                usage: None,
                prompt: "hi",
                model: None,
                subagent_model: None,
                max_retries: 0,
                env: &env,
                mcp_servers: &EMPTY_MCP_SERVERS,
                on_notice: None,
                cancel_token: None,
                working_dir: None,
                stream: None,
                tools: Vec::new(),
                on_session_id: None,
                resume: None,
                computer_use: false,
                permission: crate::config::PermissionMode::Full,
                strict_resume: false,
                tool_policy: crate::tool_policy::ToolPolicy::default(),
            })
            .await;
        let Err(err) = result else {
            panic!("an unsupported sdk must not execute a prompt");
        };
        assert!(
            err.to_string().contains("unsupported"),
            "error should name the rejected value: {err}"
        );
    }

    #[test]
    fn command_step_model_passes_through_model_name() {
        let e = command_executor();
        assert_eq!(
            e.step_model(Some("sonnet"), fixture_model(Some("opus"))),
            Some(ModelSpec::Single("sonnet".to_string()))
        );
        assert_eq!(e.step_model(None, None), None);
    }

    #[test]
    fn new_picks_jcode_when_sdk_is_jcode() {
        let e = Executor::new(Some("jcode"), &[]);
        assert!(e.is_sdk());
        assert!(matches!(e, Executor::Jcode));
    }

    #[test]
    fn jcode_model_passes_through_model_reference() {
        // Jcode mode passes model_or_mode straight through as a
        // `provider/model[:effort]` reference in jcode's own namespace.
        let e = jcode_executor();
        assert_eq!(
            e.step_model(
                Some("claude/claude-opus-5:high"),
                fixture_model(Some("openai/gpt-5.6"))
            ),
            Some(ModelSpec::Single("claude/claude-opus-5:high".to_string()))
        );
        assert_eq!(e.step_model(None, None), None);
        assert_eq!(
            Executor::plan_model(
                fixture_model(Some("openai/gpt-5.6")),
                fixture_model(Some("claude/claude-opus-5"))
            ),
            Some(ModelSpec::Single("openai/gpt-5.6".to_string()))
        );
        assert_eq!(Executor::plan_model(None, None), None);
    }

    #[cfg(unix)]
    mod usage_recording_tests {
        use super::*;
        use crate::usage::{UsageCounts, UsagePurpose, UsageRound, UsageScope};

        // A subprocess gives every case a private XDG state directory without
        // changing process-global environment variables in parallel tests.
        fn isolated(name: &str, run: impl FnOnce()) {
            if std::env::var_os("CRUISE_EXECUTOR_USAGE_TEST_CHILD").is_some() {
                run();
                return;
            }
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
            let output = std::process::Command::new(
                std::env::current_exe().unwrap_or_else(|error| panic!("{error}")),
            )
            .arg("--exact")
            .arg(format!("executor::tests::usage_recording_tests::{name}"))
            .arg("--nocapture")
            .env("CRUISE_EXECUTOR_USAGE_TEST_CHILD", "1")
            .env("CRUISE_USAGE_RECORDING", "1")
            .env("XDG_STATE_HOME", dir.path())
            .output()
            .unwrap_or_else(|error| panic!("{error}"));
            assert!(
                output.status.success(),
                "child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
                "isolated test was not selected"
            );
        }

        fn runtime() -> tokio::runtime::Runtime {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|error| panic!("{error}"))
        }

        fn scope() -> UsageScope<'static> {
            UsageScope {
                session_id: Some("test-session"),
                step: Some("test-step"),
                purpose: UsagePurpose::WorkflowStep,
            }
        }

        fn usage() -> StreamChunk {
            StreamChunk::Usage(UsageRound {
                model: None,
                counts: UsageCounts {
                    input_tokens: Some(12),
                    output_tokens: Some(3),
                    ..Default::default()
                },
            })
        }

        fn records() -> Vec<serde_json::Value> {
            let path = crate::usage::usage_path().unwrap_or_else(|error| panic!("{error}"));
            match std::fs::read_to_string(path) {
                Ok(text) => text
                    .lines()
                    .map(|line| {
                        serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}"))
                    })
                    .collect(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(error) => panic!("reading usage records: {error}"),
            }
        }

        #[test]
        fn sdk_attempts_record_one_line_per_provider_attempt() {
            isolated("sdk_attempts_record_one_line_per_provider_attempt", || {
                runtime().block_on(async {
                    let env = HashMap::new();
                    let mut req = base_req(&env);
                    req.usage = Some(scope());
                    req.max_retries = 1;
                    let mut starts = 0;
                    let result = run_with_fallback(&req, "jcode", None, |_| {
                        starts += 1;
                        let (tx, rx) = std::sync::mpsc::channel();
                        tx.send(usage()).unwrap_or_else(|error| panic!("{error}"));
                        if starts == 1 {
                            tx.send(StreamChunk::Limit(crate::backend::stream::LimitError {
                                provider: "test".into(),
                                detail: String::new(),
                            }))
                            .unwrap_or_else(|error| panic!("{error}"));
                        } else {
                            tx.send(StreamChunk::Done("ok".into()))
                                .unwrap_or_else(|error| panic!("{error}"));
                        }
                        Ok(rx)
                    })
                    .await;
                    assert!(result.is_ok());
                    let rows = records();
                    assert_eq!(rows.len(), 2);
                    assert_eq!(rows[0]["attempt"], 1);
                    assert_eq!(rows[0]["outcome"], "limited");
                    assert_eq!(rows[1]["attempt"], 2);
                    assert_eq!(rows[1]["outcome"], "success");
                    assert_eq!(rows[0]["usage"]["input_tokens"], 12);
                    assert_eq!(rows[1]["usage"]["input_tokens"], 12);
                });
            });
        }

        #[test]
        fn start_failure_writes_no_record() {
            isolated("start_failure_writes_no_record", || {
                runtime().block_on(async {
                    let env = HashMap::new();
                    let mut req = base_req(&env);
                    req.usage = Some(scope());
                    let result = run_with_fallback(&req, "jcode", None, |_| {
                        Err(CruiseError::Other("startup failed".into()))
                    })
                    .await;
                    assert!(result.is_err());
                    assert_eq!(records(), Vec::<serde_json::Value>::new());
                });
            });
        }

        #[test]
        fn interrupted_attempt_keeps_usage_collected_before_cancel() {
            isolated(
                "interrupted_attempt_keeps_usage_collected_before_cancel",
                || {
                    runtime().block_on(async {
                        let env = HashMap::new();
                        let cancel = CancellationToken::new();
                        let mut req = base_req(&env);
                        req.usage = Some(scope());
                        req.cancel_token = Some(&cancel);
                        let result = run_with_fallback(&req, "jcode", None, |_| {
                            let (tx, rx) = std::sync::mpsc::channel();
                            let cancel = cancel.clone();
                            std::thread::spawn(move || {
                                tx.send(usage()).unwrap_or_else(|error| panic!("{error}"));
                                std::thread::sleep(std::time::Duration::from_millis(50));
                                cancel.cancel();
                            });
                            Ok(rx)
                        })
                        .await;
                        assert!(matches!(result, Err(CruiseError::Interrupted)));
                        let rows = records();
                        assert_eq!(rows.len(), 1);
                        assert_eq!(rows[0]["outcome"], "interrupted");
                        assert_eq!(rows[0]["usage"]["status"], "reported");
                        assert_eq!(rows[0]["usage"]["input_tokens"], 12);
                    });
                },
            );
        }

        #[test]
        fn usage_scope_none_writes_nothing() {
            isolated("usage_scope_none_writes_nothing", || {
                runtime().block_on(async {
                    let env = HashMap::new();
                    let req = base_req(&env);
                    let result = run_with_fallback(&req, "jcode", None, |_| {
                        let (tx, rx) = std::sync::mpsc::channel();
                        tx.send(usage()).unwrap_or_else(|error| panic!("{error}"));
                        tx.send(StreamChunk::Done("ok".into()))
                            .unwrap_or_else(|error| panic!("{error}"));
                        Ok(rx)
                    })
                    .await;
                    assert!(result.is_ok());
                    assert_eq!(records(), Vec::<serde_json::Value>::new());
                });
            });
        }

        #[test]
        fn command_backend_writes_unavailable_record() {
            isolated("command_backend_writes_unavailable_record", || {
                runtime().block_on(async {
                    let env = HashMap::new();
                    for (script, expected) in [
                        ("cat >/dev/null; printf ok", "success"),
                        ("cat >/dev/null; exit 3", "error"),
                    ] {
                        let mut req = base_req(&env);
                        req.usage = Some(scope());
                        let result = sh_executor(script).run(req).await;
                        assert_eq!(result.is_ok(), expected == "success");
                    }
                    let rows = records();
                    assert_eq!(rows.len(), 2);
                    for (row, expected) in rows.iter().zip(["success", "error"]) {
                        assert_eq!(row["backend"], "command");
                        assert_eq!(row["outcome"], expected);
                        assert_eq!(row["usage"]["status"], "unavailable");
                        assert_eq!(row["usage"]["reason"], "command_backend");
                        assert!(row["usage"].get("input_tokens").is_none());
                    }
                });
            });
        }
    }

    fn base_req(env: &HashMap<String, String>) -> PromptRun<'_> {
        PromptRun {
            usage: None,
            prompt: "hi",
            model: None,
            subagent_model: None,
            max_retries: 0,
            env,
            mcp_servers: &EMPTY_MCP_SERVERS,
            on_notice: None,
            cancel_token: None,
            working_dir: None,
            stream: None,
            tools: Vec::new(),
            on_session_id: None,
            resume: None,
            computer_use: false,
            permission: crate::config::PermissionMode::Full,
            strict_resume: false,
            tool_policy: crate::tool_policy::ToolPolicy::default(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_backend_rejects_computer_use_without_spawning_the_command() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let marker = temp.path().join("command-was-spawned");
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.computer_use = true;
        let executor = Executor::Command {
            command: vec!["touch".to_string(), marker.to_string_lossy().into_owned()],
        };

        let Err(error) = executor.run(req).await else {
            panic!("command backend must reject computer use");
        };
        assert!(matches!(error, CruiseError::InvalidStepConfig(_)));
        assert!(error.to_string().contains("jcode backend"));
        assert!(!marker.exists(), "the command must not be spawned");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_backend_rejects_subagent_model_without_spawning() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let marker = temp.path().join("spawned");
        let env = HashMap::new();
        let entry = crate::config::ModelEntry::String("haiku".to_owned());
        let mut req = base_req(&env);
        req.subagent_model = Some(&entry);
        let executor = Executor::Command {
            command: vec!["touch".to_owned(), marker.to_string_lossy().into_owned()],
        };
        let Err(error) = executor.run(req).await else {
            panic!("command backend must reject subagent_model");
        };
        assert!(matches!(error, CruiseError::InvalidStepConfig(_)));
        assert!(!marker.exists());
    }

    #[test]
    fn provider_resolution_uses_child_path_and_working_directory() {
        let _lock = lock_process();
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let process_bin = temp.path().join("process");
        let child_bin = temp.path().join("child/bin");
        std::fs::create_dir_all(&process_bin).unwrap_or_else(|error| panic!("{error}"));
        std::fs::create_dir_all(&child_bin).unwrap_or_else(|error| panic!("{error}"));
        let _path = prepend_to_path(&process_bin);
        let _data = EnvGuard::set("XDG_DATA_HOME", temp.path().join("data"));
        let _jcode = EnvGuard::remove("CRUISE_JCODE_CLI_PATH");
        let env = HashMap::from([("PATH".to_string(), "bin".to_string())]);
        let mut req = base_req(&env);
        let cwd = temp.path().join("child");
        req.working_dir = Some(&cwd);
        let provider = crate::provider_install::Provider::Jcode;
        let binary = child_bin.join(provider.binary_name());
        std::fs::write(&binary, b"fixture").unwrap_or_else(|error| panic!("{error}"));
        let resolved =
            resolve_for_request(provider, &req).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(resolved.source, crate::provider_install::Source::Path);
        assert_eq!(resolved.program, binary);
    }

    #[test]
    fn jcode_config_receives_host_trusted_sandbox_access() {
        let env = HashMap::new();
        let req = base_req(&env);
        let access = crate::backend::jcode::SandboxAccess {
            read_only: true,
            require_bubblewrap: true,
            isolate: true,
            inputs: vec![Path::new("/trusted/input").to_path_buf()],
            output_file: Some(Path::new("/trusted/output").to_path_buf()),
            ..Default::default()
        };
        let config = super::build_jcode_config_with_access(
            &req,
            Some("openai/model"),
            None,
            &access,
            |provider, _| Ok(fixture_resolver(provider)),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        assert!(config.sandbox_access.read_only);
        assert!(config.sandbox_access.require_bubblewrap);
        assert!(config.sandbox_access.isolate);
        assert_eq!(
            config.sandbox_access.inputs,
            vec![Path::new("/trusted/input").to_path_buf()]
        );
        assert_eq!(
            config.sandbox_access.output_file.as_deref(),
            Some(Path::new("/trusted/output"))
        );
    }

    #[test]
    fn jcode_resolved_source_wires_binary() {
        use crate::provider_install::{Provider, Resolved, Source};
        let env = HashMap::new();
        let req = base_req(&env);
        for source in [Source::Override, Source::Managed, Source::Path] {
            let config =
                super::build_jcode_config_with(&req, Some("openai/model"), None, |provider, _| {
                    assert_eq!(provider, Provider::Jcode);
                    Ok(Resolved {
                        program: "/fixture/jcode".into(),
                        source,
                    })
                })
                .unwrap_or_else(|error| panic!("{error}"));
            #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
            let expected = Some(Path::new("/fixture/jcode"));
            #[cfg(not(all(target_os = "linux", feature = "jcode-bubblewrap")))]
            let expected = if source == Source::Path {
                None
            } else {
                Some(Path::new("/fixture/jcode"))
            };
            assert_eq!(config.binary.as_deref(), expected);
        }
    }

    #[test]
    fn subagent_model_builder_forwards_jcode_settings() {
        let env = HashMap::new();
        let req = base_req(&env);
        let jcode = build_jcode_config(&req, Some("openai/main"), Some("openai/worker"))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(jcode.subagent_provider.as_deref(), Some("openai"));
        assert_eq!(jcode.subagent_model.as_deref(), Some("worker"));
    }

    #[test]
    fn subagent_model_jcode_builder_rejects_missing_model_and_effort() {
        let env = HashMap::new();
        let req = base_req(&env);
        for model in ["", "   ", "provider/", "worker:high", "worker:none"] {
            assert!(build_jcode_config(&req, Some("openai/main"), Some(model)).is_err());
        }
        let omitted = build_jcode_config(&req, Some("openai/main"), None)
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(omitted.subagent_provider.is_none());
        assert!(omitted.subagent_model.is_none());
        let error = build_jcode_config(&req, Some("openai/main"), Some("provider/:high"))
            .err()
            .unwrap_or_else(|| panic!("malformed subagent reference must fail"))
            .to_string();
        assert!(error.contains("invalid model reference"), "{error}");
        assert!(!error.contains("subagent_model"), "{error}");
        let config = build_jcode_config(&req, Some("openai/main"), Some("openai/worker:free"))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(config.subagent_model.as_deref(), Some("worker:free"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_backend_rejects_explicit_tool_policy_without_spawning() {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let marker = temp.path().join("command-was-spawned");
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.tool_policy.deny_web = true;
        let executor = Executor::Command {
            command: vec!["touch".to_string(), marker.to_string_lossy().into_owned()],
        };
        assert!(matches!(
            executor.run(req).await,
            Err(CruiseError::InvalidStepConfig(_))
        ));
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_backend_ignores_only_implicit_tool_policy() {
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.tool_policy = crate::tool_policy::ToolPolicy::for_prompt_step(
            &[],
            &[],
            false,
            crate::config::PermissionMode::Full,
        );
        let executor = sh_executor("cat >/dev/null; printf allowed");
        let outcome = executor
            .run(req)
            .await
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(outcome.result.output, "allowed");
    }

    #[test]
    fn runner_configs_preserve_effective_tool_policy() {
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.tool_policy = crate::tool_policy::ToolPolicy::for_prompt_step(
            &[crate::tool_policy::ToolRestriction::Web],
            &[crate::tool_policy::ToolRestriction::Subagent],
            false,
            crate::config::PermissionMode::Full,
        );
        let jcode = build_jcode_config(&req, Some("test-provider/test-model"), None)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(jcode.tool_policy, req.tool_policy);
    }

    #[test]
    fn build_jcode_config_forwards_mcp_servers() {
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-provider/test-model"));
        let mut mcp_servers = crate::config::McpServers::new();
        mcp_servers.insert(
            "local_tool".to_string(),
            crate::config::McpServerConfig {
                command: Some("node".to_string()),
                ..Default::default()
            },
        );
        req.mcp_servers = &mcp_servers;

        let config = build_jcode_config(&req, req.model.and_then(ModelSpec::primary), None)
            .unwrap_or_else(|error| panic!("{error}"));

        assert_eq!(config.mcp_servers, mcp_servers);
        assert_eq!(config.provider.as_deref(), Some("test-provider"));
        assert_eq!(config.model.as_deref(), Some("test-model"));
    }

    #[test]
    fn build_jcode_config_rejects_references_without_a_model() {
        let env = HashMap::new();
        let req = base_req(&env);

        for model in [None, Some(""), Some("  \t"), Some(":high"), Some(":none")] {
            let result = build_jcode_config(&req, model, None);
            assert!(
                matches!(result, Err(CruiseError::InvalidStepConfig(_))),
                "model reference {model:?} must not produce a runner config"
            );
        }
    }

    #[test]
    fn build_jcode_config_keeps_real_models_with_effort_and_free_suffixes() {
        let env = HashMap::new();
        let req = base_req(&env);

        let effort = build_jcode_config(&req, Some("test-provider/test-model:high"), None)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(effort.provider.as_deref(), Some("test-provider"));
        assert_eq!(effort.model.as_deref(), Some("test-model"));
        assert_eq!(effort.effort, Some(EffortLevel::High));

        let free = build_jcode_config(&req, Some("test-provider/free-model:free"), None)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(free.provider.as_deref(), Some("test-provider"));
        assert_eq!(free.model.as_deref(), Some("free-model:free"));
        assert_eq!(free.effort, None);
    }

    #[tokio::test]
    async fn missing_jcode_model_ignores_backend_default_and_resume_and_creates_user_file() {
        let _process = lock_process();
        let home = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = set_fake_home(home.path());
        #[cfg(unix)]
        {
            let bin = home.path().join("bin");
            guards.push(crate::test_support::install_exiting_jcode_stub(&bin));
        }
        guards.push(EnvGuard::set("JCODE_HOME", home.path().join("jcode-home")));
        guards.push(EnvGuard::set("JCODE_MODEL", "backend/default-model"));
        guards.extend(crate::test_support::clear_config_override_envs());
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.resume = Some(SdkSessionId {
            sdk: Sdk::Jcode,
            id: "existing-session-id".to_string(),
        });

        let result =
            crate::retry::with_active_policy(Some(fast_policy(&[])), jcode_executor().run(req))
                .await;
        assert!(
            matches!(result, Err(CruiseError::MissingJcodeModel(_))),
            "backend defaults and a resume id must not replace a missing Cruise model: {result:?}"
        );
        let user_file = home.path().join(".config/cruise/default.yaml");
        assert!(
            user_file.is_file(),
            "expected user defaults at {}",
            user_file.display()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_jcode_model_reports_user_defaults_creation_failure() {
        let _process = lock_process();
        let home = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = set_fake_home(home.path());
        let bin = home.path().join("bin");
        guards.push(crate::test_support::install_exiting_jcode_stub(&bin));
        let config_root = home.path().join("config");
        guards.push(EnvGuard::set("XDG_CONFIG_HOME", &config_root));
        guards.push(EnvGuard::set("JCODE_HOME", home.path().join("jcode-home")));
        guards.push(EnvGuard::remove("JCODE_MODEL"));
        guards.extend(crate::test_support::clear_config_override_envs());
        std::fs::write(&config_root, "not a directory").unwrap_or_else(|error| panic!("{error}"));
        let user_file = config_root.join("cruise/default.yaml");
        let env = HashMap::new();

        let result = jcode_executor().run(base_req(&env)).await;
        let Err(error @ CruiseError::MissingJcodeModel(_)) = result else {
            panic!("settings creation failure must preserve the missing-model error: {result:?}");
        };
        let diagnostic = error.to_string().to_ascii_lowercase();
        assert!(
            diagnostic.contains(&user_file.display().to_string().to_ascii_lowercase()),
            "missing-model diagnostic must identify the intended settings path: {diagnostic}"
        );
        assert!(
            diagnostic.contains("not a directory"),
            "missing-model diagnostic must include the file-system cause: {diagnostic}"
        );
        assert!(config_root.is_file());
        assert!(!user_file.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pre_cancelled_missing_jcode_request_has_no_initialization_or_backend_side_effect() {
        use std::os::unix::fs::PermissionsExt as _;

        let _process = lock_process();
        let home = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = set_fake_home(home.path());
        let bin = home.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("{error}"));
        let marker = home.path().join("jcode-started");
        let executable = bin.join("jcode");
        std::fs::write(
            &executable,
            format!(
                "#!/bin/sh\nprintf started >> '{}'\nexit 0\n",
                marker.display()
            ),
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let mut permissions = std::fs::metadata(&executable)
            .unwrap_or_else(|error| panic!("{error}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&executable, permissions)
            .unwrap_or_else(|error| panic!("{error}"));
        guards.push(prepend_to_path(&bin));
        for key in ["JCODE_MODEL", "JCODE_HOME"] {
            guards.push(EnvGuard::remove(key));
        }
        guards.extend(crate::test_support::clear_config_override_envs());

        let token = CancellationToken::new();
        token.cancel();
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.cancel_token = Some(&token);

        let result = jcode_executor().run(req).await;

        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "got {result:?}"
        );
        assert!(
            !home.path().join(".config/cruise/default.yaml").exists(),
            "a cancelled request must not create user defaults"
        );
        assert!(!marker.exists(), "a cancelled request must not start jcode");
    }

    #[tokio::test]
    async fn missing_jcode_model_is_not_replaced_by_read_only_file_tracker_error() {
        let _process = lock_process();
        let root = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = set_fake_home(root.path());
        #[cfg(unix)]
        {
            let bin = root.path().join("bin");
            guards.push(crate::test_support::install_exiting_jcode_stub(&bin));
        }
        guards.push(EnvGuard::set("JCODE_HOME", root.path().join("jcode-home")));
        let xdg = root.path().join("workspace-config");
        guards.push(EnvGuard::set("XDG_CONFIG_HOME", xdg.as_os_str()));
        guards.push(EnvGuard::remove("JCODE_MODEL"));
        guards.extend(crate::test_support::clear_config_override_envs());
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.working_dir = Some(root.path());
        req.permission = crate::config::PermissionMode::ReadOnly;

        let result = jcode_executor().run(req).await;

        assert!(
            matches!(result, Err(CruiseError::MissingJcodeModel(_))),
            "missing model must be reported before read-only tracking sees template creation: {result:?}"
        );
        assert!(xdg.join("cruise/default.yaml").is_file());
    }

    // -- run_with_fallback wiring ---------------------------------------------

    /// A retry policy whose backoff is short enough not to slow the tests.
    fn fast_policy(chains: &[(&str, &[&str])]) -> Arc<RetryPolicy> {
        Arc::new(RetryPolicy::new(crate::config::RetryConfig {
            base_delay_ms: 1,
            max_delay_ms: 300_000,
            model_fallback: true,
            devin_prompt_limit_resend: false,
            fallback_chains: chains
                .iter()
                .map(|(key, entries)| {
                    (
                        (*key).to_string(),
                        entries.iter().map(|e| (*e).to_string()).collect(),
                    )
                })
                .collect(),
        }))
    }

    /// A backend stub: hands the caller a receiver already holding `chunks`.
    fn canned(chunks: Vec<StreamChunk>) -> std::sync::mpsc::Receiver<StreamChunk> {
        let (tx, rx) = std::sync::mpsc::channel();
        for chunk in chunks {
            let _ = tx.send(chunk);
        }
        rx
    }

    fn limit_chunk() -> StreamChunk {
        StreamChunk::Limit(LimitError {
            provider: "test".to_string(),
            detail: "HTTP status 429 slow down".to_string(),
        })
    }

    #[tokio::test]
    async fn retry_barrier_prevents_replay_without_an_output_sink() {
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("barrier/model:high"));
        req.max_retries = 3;
        let mut attempts = 0;
        let result = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[("default", &["barrier/spare"])])),
            |_| {
                attempts += 1;
                Ok(canned(vec![StreamChunk::RetryBarrier, limit_chunk()]))
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }

    #[tokio::test]
    async fn durable_checkpoint_acknowledgement_follows_callback() {
        let checkpointed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saved = Arc::clone(&checkpointed);
        let callback = move |id: &str| {
            assert_eq!(id, "ses_checkpoint");
            saved.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, ack) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            tx.send(StreamChunk::SessionReady {
                id: "ses_checkpoint".to_string(),
                ready,
            })
            .unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(ack.recv_timeout(Duration::from_secs(2)), Ok(true));
            assert!(checkpointed.load(std::sync::atomic::Ordering::Acquire));
            let _ = tx.send(StreamChunk::Done("answer".to_string()));
        });
        let result = stream_to_outcome(
            rx,
            None,
            Some(&callback),
            None,
            &mut UsageAccumulator::default(),
        )
        .await
        .unwrap_or_else(|error| panic!("{error}"));
        assert!(matches!(result.outcome, ChunkOutcome::Done { .. }));
        worker.join().unwrap_or_else(|_| panic!("worker panicked"));
    }

    #[tokio::test]
    async fn refused_checkpoint_waits_for_worker_cleanup() {
        let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = Arc::clone(&cleaned);
        let callback = |_: &str| Err(CruiseError::Other("checkpoint refused".to_string()));
        let (tx, rx) = std::sync::mpsc::channel();
        let (ready, ack) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let _ = tx.send(StreamChunk::SessionReady {
                id: "ses_checkpoint".to_string(),
                ready,
            });
            assert_eq!(ack.recv_timeout(Duration::from_secs(2)), Ok(false));
            done.store(true, std::sync::atomic::Ordering::Release);
        });
        let result = stream_to_outcome(
            rx,
            None,
            Some(&callback),
            None,
            &mut UsageAccumulator::default(),
        )
        .await;
        assert!(result.is_err());
        assert!(cleaned.load(std::sync::atomic::Ordering::Acquire));
        worker.join().unwrap_or_else(|_| panic!("worker panicked"));
    }

    /// Collects strings a callback under test was handed.
    type Recorder = Arc<Mutex<Vec<String>>>;

    fn recorder() -> Recorder {
        Arc::new(Mutex::new(Vec::new()))
    }

    fn recorded(items: &Recorder) -> Vec<String> {
        items
            .lock()
            .unwrap_or_else(|e| panic!("recorder lock: {e}"))
            .clone()
    }

    fn record(items: &Recorder, value: &str) {
        items
            .lock()
            .unwrap_or_else(|e| panic!("recorder lock: {e}"))
            .push(value.to_string());
    }

    #[tokio::test]
    async fn selected_model_notice_precedes_assistant_output_without_mutating_the_outcome() {
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let events = recorder();
        let events_sink = Arc::clone(&events);
        let on_notice = move |msg: &str| {
            record(&notices_sink, msg);
            record(&events_sink, msg);
        };
        let output_sink = Arc::clone(&events);
        let on_stdout = move |line: &str| record(&output_sink, &format!("assistant:{line}"));
        let stream = StreamCallbacks {
            on_stdout: Some(&on_stdout),
            on_stderr: None,
        };
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-notice/model:xhigh"));
        req.on_notice = Some(&on_notice);
        req.stream = Some(&stream);

        let start_events = Arc::clone(&events);
        let outcome = run_with_fallback(&req, "jcode", None, |model| {
            assert_eq!(model, req.model.and_then(ModelSpec::primary));
            record(&start_events, "backend-start");
            Ok(canned(vec![
                StreamChunk::Session("session-1".to_string()),
                StreamChunk::Delta("assistant output\n".to_string()),
                StreamChunk::Done("assistant result".to_string()),
            ]))
        })
        .await
        .unwrap_or_else(|e| panic!("expected a successful prompt: {e}"));

        assert_eq!(outcome.result.output, "assistant result");
        assert_eq!(outcome.result.stderr, "");
        assert_eq!(
            outcome
                .session_id
                .as_ref()
                .map(|session| session.id.as_str()),
            Some("session-1")
        );
        assert_eq!(recorded(&notices), ["Model: test-notice/model:xhigh"]);
        assert_eq!(
            recorded(&events),
            [
                "backend-start",
                "Model: test-notice/model:xhigh",
                "assistant:assistant output"
            ]
        );
    }

    #[tokio::test]
    async fn default_model_notice_names_the_selected_sdk_backend() {
        for backend in ["jcode"] {
            let notices = recorder();
            let notices_sink = Arc::clone(&notices);
            let on_notice = move |msg: &str| record(&notices_sink, msg);
            let env = HashMap::new();
            let mut req = base_req(&env);
            req.on_notice = Some(&on_notice);

            run_with_fallback(&req, backend, None, |_| {
                Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
            })
            .await
            .unwrap_or_else(|e| panic!("{backend} default run failed: {e}"));

            assert_eq!(
                recorded(&notices),
                [format!("Model: default model ({backend})")]
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn command_backend_reports_selected_or_default_model_without_mixing_into_output() {
        let _process_lock = crate::test_support::lock_process();

        for (model, expected_notice) in [
            (
                Some("command/provider/model:free:xhigh"),
                "Model: command/provider/model:free:xhigh",
            ),
            (None, "Model: default model (command)"),
        ] {
            let notices = recorder();
            let notices_sink = Arc::clone(&notices);
            let on_notice = move |msg: &str| record(&notices_sink, msg);
            let env = HashMap::new();
            let executor = Executor::Command {
                command: vec!["sh".to_string(), "-c".to_string(), "cat".to_string()],
            };
            let outcome = executor
                .run(PromptRun {
                    usage: None,
                    prompt: "assistant output",
                    model: fixture_model(model),
                    subagent_model: None,
                    max_retries: 0,
                    env: &env,
                    mcp_servers: &EMPTY_MCP_SERVERS,
                    on_notice: Some(&on_notice),
                    cancel_token: None,
                    working_dir: None,
                    stream: None,
                    tools: Vec::new(),
                    on_session_id: None,
                    resume: None,
                    computer_use: false,
                    permission: crate::config::PermissionMode::Full,
                    strict_resume: false,
                    tool_policy: crate::tool_policy::ToolPolicy::default(),
                })
                .await
                .unwrap_or_else(|e| panic!("command run failed: {e}"));

            assert_eq!(recorded(&notices), [expected_notice]);
            assert_eq!(outcome.result.output, "assistant output");
            assert_eq!(outcome.result.stderr, "");
            assert!(!outcome.result.output.contains("Model:"));
            assert!(outcome.session_id.is_none());
        }
    }

    #[tokio::test]
    async fn resolved_step_and_plan_overrides_are_the_model_notice_source() {
        let executor = jcode_executor();
        let selected_models = [
            executor.step_model(
                Some("step/provider/model:free:xhigh"),
                fixture_model(Some("global/model")),
            ),
            Executor::plan_model(
                fixture_model(Some("plan/provider/model:free:xhigh")),
                fixture_model(Some("global/model")),
            ),
        ];

        for selected in selected_models {
            let selected = selected.unwrap_or_else(|| panic!("an override should be selected"));
            let notices = recorder();
            let notices_sink = Arc::clone(&notices);
            let on_notice = move |msg: &str| record(&notices_sink, msg);
            let env = HashMap::new();
            let mut req = base_req(&env);
            req.model = Some(&selected);
            req.on_notice = Some(&on_notice);

            run_with_fallback(&req, "jcode", None, |_| {
                Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
            })
            .await
            .unwrap_or_else(|e| panic!("override run failed: {e}"));

            assert_eq!(
                recorded(&notices),
                [format!(
                    "Model: {}",
                    selected
                        .primary()
                        .unwrap_or_else(|| panic!("selected model must be present"))
                )]
            );
        }
    }

    #[tokio::test]
    async fn same_model_retry_reports_one_model_line_and_keeps_the_retry_notice() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-same-retry/model"));
        req.max_retries = 1;
        req.on_notice = Some(&on_notice);

        let outcome = run_with_fallback(&req, "jcode", Some(fast_policy(&[])), |model| {
            record(&models_sink, model.unwrap_or_default());
            if recorded(&models).len() == 1 {
                Ok(canned(vec![limit_chunk()]))
            } else {
                Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
            }
        })
        .await
        .unwrap_or_else(|e| panic!("same-model retry should succeed: {e}"));

        assert_eq!(outcome.result.output, "ok");
        assert_eq!(
            recorded(&models),
            [
                "test-executor-same-retry/model",
                "test-executor-same-retry/model"
            ]
        );
        let notices = recorded(&notices);
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.starts_with("Model:"))
                .count(),
            1
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice.starts_with("Rate limit detected")),
            "retry notice missing: {notices:?}"
        );
        assert!(
            !notices
                .iter()
                .any(|notice| notice.starts_with("Warning: Fallback:")),
            "same-model retry must not report fallback: {notices:?}"
        );
    }

    #[tokio::test]
    async fn multiple_fallbacks_report_full_references_once_in_transition_order() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-fallback/primary:xhigh"));
        req.max_retries = 1;
        req.on_notice = Some(&on_notice);

        let policy = fast_policy(&[(
            "test-fallback/primary:xhigh",
            &["test-fallback/secondary:xhigh", "test-fallback/final:xhigh"],
        )]);
        let outcome = run_with_fallback(&req, "jcode", Some(policy), |model| {
            let model = model.unwrap_or_default();
            record(&models_sink, model);
            if model == "test-fallback/final:xhigh" {
                Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
            } else {
                Ok(canned(vec![limit_chunk()]))
            }
        })
        .await
        .unwrap_or_else(|e| panic!("fallback chain should reach its final model: {e}"));

        assert_eq!(outcome.result.output, "ok");
        let lifecycle = recorded(&notices)
            .into_iter()
            .filter(|notice| {
                notice.starts_with("Model:") || notice.starts_with("Warning: Fallback:")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            lifecycle.len(),
            5,
            "unexpected model lifecycle notices: {lifecycle:?}"
        );
        assert_eq!(lifecycle[0], "Model: test-fallback/primary:xhigh");
        assert!(lifecycle[1].starts_with(
            "Warning: Fallback: test-fallback/primary:xhigh -> \
             test-fallback/secondary:xhigh ("
        ));
        assert_eq!(lifecycle[2], "Model: test-fallback/secondary:xhigh");
        assert!(lifecycle[3].starts_with(
            "Warning: Fallback: test-fallback/secondary:xhigh -> test-fallback/final:xhigh ("
        ));
        assert_eq!(lifecycle[4], "Model: test-fallback/final:xhigh");
    }

    #[tokio::test]
    async fn client_error_switches_models_without_resending_the_same_request() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-smoke-400/primary"));
        req.max_retries = 2;
        req.on_notice = Some(&on_notice);

        let policy = fast_policy(&[("test-smoke-400/primary", &["test-smoke-400/spare"])]);
        let diagnostic = "jcode: provider error: API Error: 400 invalid_request: unsupported parameter\nrequest_id: req-test";
        let outcome = run_with_fallback(&req, "jcode", Some(policy), |model| {
            let model = model.unwrap_or_default();
            record(&models_sink, model);
            if model == "test-smoke-400/spare" {
                Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
            } else {
                Ok(canned(vec![StreamChunk::Error(diagnostic.to_string())]))
            }
        })
        .await
        .unwrap_or_else(|e| panic!("400 should switch to the fallback model: {e}"));

        assert_eq!(outcome.result.output, "ok");
        assert_eq!(
            recorded(&models),
            ["test-smoke-400/primary", "test-smoke-400/spare"],
            "400 must not be resent to the same model"
        );
        let fallback = recorded(&notices)
            .into_iter()
            .find(|n| n.starts_with("Warning: Fallback:"))
            .unwrap_or_else(|| panic!("no fallback notice: {:?}", recorded(&notices)));
        assert!(
            fallback.contains(diagnostic),
            "fallback notice lost the original multiline backend error: {fallback}"
        );
    }

    #[tokio::test]
    async fn startup_cooldown_reports_only_the_selected_replacement_model() {
        let primary = "test-executor-startup/primary";
        let spare = "test-executor-startup/spare";
        let policy = fast_policy(&[(primary, &[spare])]);
        let env = HashMap::new();
        let mut first = base_req(&env);
        first.model = fixture_model(Some(primary));
        first.max_retries = 1;

        run_with_fallback(&first, "jcode", Some(Arc::clone(&policy)), |model| {
            if model == Some(spare) {
                Ok(canned(vec![StreamChunk::Done("first".to_string())]))
            } else {
                Ok(canned(vec![limit_chunk()]))
            }
        })
        .await
        .unwrap_or_else(|e| panic!("initial fallback run failed: {e}"));

        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let mut second = base_req(&env);
        second.model = fixture_model(Some(primary));
        second.on_notice = Some(&on_notice);

        run_with_fallback(&second, "jcode", Some(policy), |model| {
            record(&models_sink, model.unwrap_or_default());
            Ok(canned(vec![StreamChunk::Done("second".to_string())]))
        })
        .await
        .unwrap_or_else(|e| panic!("cooldown replacement run failed: {e}"));

        assert_eq!(recorded(&models), [spare]);
        let notices = recorded(&notices);
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.starts_with("Model:"))
                .collect::<Vec<_>>(),
            ["Model: test-executor-startup/spare"]
        );
        assert!(
            notices.iter().any(|notice| {
                notice.starts_with(
                    "Warning: Fallback: test-executor-startup/primary -> test-executor-startup/spare (still cooling down"
                )
            }),
            "startup fallback notice missing: {notices:?}"
        );
        assert!(
            !notices
                .iter()
                .any(|notice| notice == "Model: test-executor-startup/primary"),
            "a cooling primary must not be reported as started: {notices:?}"
        );
    }

    #[tokio::test]
    async fn all_models_cooling_down_stops_before_any_model_notice_or_backend_start() {
        let primary = "test-executor-all-cooling/primary";
        let spare = "test-executor-all-cooling/spare";
        for model in [primary, spare] {
            let env = HashMap::new();
            let mut cooling_run = base_req(&env);
            cooling_run.model = fixture_model(Some(model));
            let _ = run_with_fallback(&cooling_run, "jcode", Some(fast_policy(&[])), |_| {
                Ok(canned(vec![limit_chunk()]))
            })
            .await;
        }
        let policy = fast_policy(&[(primary, &[spare])]);
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some(primary));
        req.on_notice = Some(&on_notice);

        let Err(error) = run_with_fallback(&req, "jcode", Some(policy), |_| {
            panic!("a fully cooling-down policy must not start a backend")
        })
        .await
        else {
            panic!("all cooling-down models must prevent execution")
        };

        assert!(
            error
                .to_string()
                .contains("all configured models are unavailable"),
            "unexpected error: {error}"
        );
        let notices = recorded(&notices);
        assert!(!notices.iter().any(|notice| notice.starts_with("Model:")));
        assert!(notices.iter().any(|notice| {
            notice.contains(primary) && notice.contains(spare) && notice.contains("remaining")
        }));
    }

    #[tokio::test]
    async fn transient_transport_errors_switch_to_the_next_model() {
        for (sdk, primary, spare, message) in [(
            "jcode",
            "test-transient-http2/primary",
            "test-transient-http2/spare",
            "Error: command error: Internal: Failed to send request to OpenAI API: error sending request for url (https://chatgpt.com/backend-api/codex/responses): client error (SendRequest): http2 error: stream error received: unspecific protocol error detected",
        )] {
            let models = recorder();
            let models_sink = Arc::clone(&models);
            let env = HashMap::new();
            let mut req = base_req(&env);
            req.model = fixture_model(Some(primary));
            req.max_retries = 1;

            let outcome = run_with_fallback(
                &req,
                sdk,
                Some(fast_policy(&[(primary, &[spare])])),
                |model| {
                    let model = model.unwrap_or_default();
                    record(&models_sink, model);
                    Ok(if model == primary {
                        canned(vec![StreamChunk::Error(message.to_owned())])
                    } else {
                        canned(vec![StreamChunk::Done("fallback answered".to_owned())])
                    })
                },
            )
            .await
            .unwrap_or_else(|error| panic!("{sdk} fallback should answer: {error}"));

            assert_eq!(outcome.result.output, "fallback answered");
            assert_eq!(recorded(&models), [primary, spare], "{sdk}");
        }
    }

    #[tokio::test]
    async fn fallback_switches_immediately_on_rate_limit_without_retrying_the_primary() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-budget/primary"));
        req.max_retries = 1;
        req.on_notice = Some(&on_notice);

        let outcome = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-budget/primary",
                &["test-executor-budget/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                Ok(if model == Some("test-executor-budget/spare") {
                    canned(vec![StreamChunk::Done("ok".to_string())])
                } else {
                    canned(vec![limit_chunk()])
                })
            },
        )
        .await
        .unwrap_or_else(|e| panic!("expected the fallback model to answer: {e}"));

        assert_eq!(outcome.result.output, "ok");
        // The rate-limited primary is not re-sent: the spare answers at once.
        assert_eq!(
            recorded(&models),
            ["test-executor-budget/primary", "test-executor-budget/spare"]
        );
        let notices = recorded(&notices);
        let fallback = notices
            .iter()
            .find(|notice| notice.starts_with("Warning: Fallback:"))
            .unwrap_or_else(|| panic!("no fallback notice: {notices:?}"));
        assert!(
            fallback.contains("HTTP status 429 slow down"),
            "fallback notice lost the original rate-limit detail: {fallback}"
        );
        assert_eq!(
            notices
                .iter()
                .filter(|notice| notice.starts_with("Model:"))
                .collect::<Vec<_>>(),
            [
                &"Model: test-executor-budget/primary".to_string(),
                &"Model: test-executor-budget/spare".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn fallback_is_disabled_by_a_zero_retry_budget() {
        // `--rate-limit-retries 0` means no retry: a fallback chain must not
        // become a second retry count.
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-zero/primary"));

        let Err(error) = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-zero/primary",
                &["test-executor-zero/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                Ok(canned(vec![limit_chunk()]))
            },
        )
        .await
        else {
            panic!("a spent budget must surface the failure");
        };

        assert!(error.to_string().contains("429"), "got: {error}");
        assert_eq!(recorded(&models), ["test-executor-zero/primary"]);
    }

    #[tokio::test]
    async fn text_the_user_saw_blocks_a_switch_but_not_a_same_model_retry() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let lines = recorder();
        let lines_sink = Arc::clone(&lines);
        let on_stdout = move |line: &str| record(&lines_sink, line);
        let stream = StreamCallbacks {
            on_stdout: Some(&on_stdout),
            on_stderr: None,
        };
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-streamed/primary"));
        req.max_retries = 1;
        req.stream = Some(&stream);

        let Err(error) = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-streamed/primary",
                &["test-executor-streamed/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                Ok(canned(vec![
                    StreamChunk::Delta("partial answer\n".to_string()),
                    limit_chunk(),
                ]))
            },
        )
        .await
        else {
            panic!("a streamed turn must not be replayed on another model");
        };

        assert!(error.to_string().contains("429"), "got: {error}");
        // Retried on the same model (historical behavior), never on the spare.
        assert_eq!(
            recorded(&models),
            [
                "test-executor-streamed/primary",
                "test-executor-streamed/primary"
            ]
        );
        assert_eq!(recorded(&lines), ["partial answer", "partial answer"]);
    }

    #[tokio::test]
    async fn text_no_sink_received_does_not_block_a_switch() {
        // `stream: None` (title generation, PR metadata) shows the user
        // nothing, so a delta must not count as replayed output.
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-no-sink/primary"));
        req.max_retries = 1;

        let outcome = run_with_fallback(
            &req,
            "claude",
            Some(fast_policy(&[(
                "test-executor-no-sink/primary",
                &["test-executor-no-sink/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                Ok(if model == Some("test-executor-no-sink/spare") {
                    canned(vec![StreamChunk::Done("ok".to_string())])
                } else {
                    canned(vec![
                        StreamChunk::Delta("partial answer\n".to_string()),
                        limit_chunk(),
                    ])
                })
            },
        )
        .await
        .unwrap_or_else(|e| panic!("expected the fallback model to answer: {e}"));

        assert_eq!(outcome.result.output, "ok");
        assert_eq!(
            recorded(&models),
            [
                "test-executor-no-sink/primary",
                "test-executor-no-sink/spare"
            ]
        );
    }

    #[tokio::test]
    async fn an_undispatchable_model_reference_moves_to_the_next_candidate() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let notices = recorder();
        let notices_sink = Arc::clone(&notices);
        let on_notice = move |msg: &str| record(&notices_sink, msg);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-unusable/primary"));
        req.on_notice = Some(&on_notice);

        let outcome = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-unusable/primary",
                &["test-executor-unusable/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                if model == Some("test-executor-unusable/spare") {
                    Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
                } else {
                    Err(CruiseError::Other("invalid model reference".to_string()))
                }
            },
        )
        .await
        .unwrap_or_else(|e| panic!("expected the fallback model to answer: {e}"));

        assert_eq!(outcome.result.output, "ok");
        assert_eq!(
            recorded(&models),
            [
                "test-executor-unusable/primary",
                "test-executor-unusable/spare"
            ]
        );
        let notices = recorded(&notices);
        let fallback = notices
            .iter()
            .find(|notice| notice.starts_with("Warning: Fallback:"))
            .unwrap_or_else(|| panic!("no fallback notice: {notices:?}"));
        assert!(
            fallback.contains("invalid model reference"),
            "fallback notice lost the original setup error: {fallback}"
        );
        assert!(
            !notices
                .iter()
                .any(|notice| notice == "Model: test-executor-unusable/primary"),
            "an unusable candidate must not be reported as started: {notices:?}"
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice == "Model: test-executor-unusable/spare"),
            "the usable fallback must be reported: {notices:?}"
        );
    }

    #[tokio::test]
    async fn effort_only_fallback_candidate_is_skipped_before_runner_start() {
        let attempts = recorder();
        let attempts_sink = Arc::clone(&attempts);
        let started = recorder();
        let started_sink = Arc::clone(&started);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-primary/model"));
        req.max_retries = 1;

        let policy = fast_policy(&[("test-primary/model", &[":high", "test-next/model"])]);
        let outcome = run_with_fallback(&req, "jcode", Some(policy), |model| {
            let model = model.unwrap_or_default();
            record(&attempts_sink, model);
            let config = build_jcode_config(&req, Some(model), None)?;
            record(&started_sink, model);
            if model == "test-primary/model" {
                Ok(canned(vec![limit_chunk()]))
            } else if config.model.is_none() {
                Ok(canned(vec![StreamChunk::Done(
                    "effort-only model".to_string(),
                )]))
            } else {
                Ok(canned(vec![StreamChunk::Done("next model".to_string())]))
            }
        })
        .await
        .unwrap_or_else(|error| {
            panic!("the valid model after the empty candidate should run: {error}")
        });

        assert_eq!(outcome.result.output, "next model");
        assert_eq!(
            recorded(&attempts),
            ["test-primary/model", ":high", "test-next/model",]
        );
        assert_eq!(
            recorded(&started),
            ["test-primary/model", "test-next/model",],
            "the effort-only fallback must not start a runner"
        );
    }

    #[tokio::test]
    async fn malformed_model_reference_keeps_existing_fallback_error_path_without_initializing_defaults()
     {
        let _process = lock_process();
        let home = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = set_fake_home(home.path());
        guards.push(EnvGuard::remove("JCODE_MODEL"));
        guards.extend(crate::test_support::clear_config_override_envs());
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("provider/"));

        let result = jcode_executor().run(req).await;

        assert!(
            matches!(result, Err(CruiseError::InvalidStepConfig(_))),
            "an invalid reference must retain its existing parse/fallback error: {result:?}"
        );
        assert!(
            !home.path().join(".config/cruise/default.yaml").exists(),
            "an invalid reference is not an omitted model"
        );
    }

    #[tokio::test]
    async fn an_undispatchable_model_reference_without_a_chain_surfaces_its_error() {
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-no-chain/primary"));

        let Err(error) = run_with_fallback(&req, "jcode", None, |_| {
            Err(CruiseError::Other("invalid model reference".to_string()))
        })
        .await
        else {
            panic!("an undispatchable model reference must fail the run");
        };

        assert!(
            error.to_string().contains("invalid model reference"),
            "got: {error}"
        );
    }

    #[tokio::test]
    async fn a_switch_still_observes_cancellation_before_the_next_attempt() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let token = CancellationToken::new();
        let cancel_on_switch = token.clone();
        let on_notice = move |msg: &str| {
            if msg.starts_with("Warning: Fallback:") {
                cancel_on_switch.cancel();
            }
        };
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-cancel/primary"));
        req.on_notice = Some(&on_notice);
        req.cancel_token = Some(&token);

        let Err(error) = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-cancel/primary",
                &["test-executor-cancel/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                Err(CruiseError::Other("invalid model reference".to_string()))
            },
        )
        .await
        else {
            panic!("a cancelled run must not start another attempt");
        };

        assert!(
            matches!(error, CruiseError::Interrupted),
            "expected Interrupted, got: {error}"
        );
        // The spare was decided on but never spawned.
        assert_eq!(recorded(&models), ["test-executor-cancel/primary"]);
    }

    #[tokio::test]
    async fn no_notice_callback_preserves_fallback_result_without_direct_executor_output() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-no-callback/primary"));
        req.max_retries = 1;

        let outcome = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-no-callback/primary",
                &["test-executor-no-callback/spare"],
            )])),
            |model| {
                let model = model.unwrap_or_default();
                record(&models_sink, model);
                if model.ends_with("/spare") {
                    Ok(canned(vec![StreamChunk::Done("ok".to_string())]))
                } else {
                    Ok(canned(vec![limit_chunk()]))
                }
            },
        )
        .await
        .unwrap_or_else(|e| panic!("fallback without a notice callback should succeed: {e}"));

        assert_eq!(outcome.result.output, "ok");
        assert_eq!(
            recorded(&models),
            [
                "test-executor-no-callback/primary",
                "test-executor-no-callback/spare"
            ]
        );
    }

    #[tokio::test]
    async fn a_stream_that_closes_without_a_terminal_chunk_is_not_retried() {
        let models = recorder();
        let models_sink = Arc::clone(&models);
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = fixture_model(Some("test-executor-closed/primary"));
        req.max_retries = 3;

        let Err(error) = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                "test-executor-closed/primary",
                &["test-executor-closed/spare"],
            )])),
            |model| {
                record(&models_sink, model.unwrap_or_default());
                Ok(canned(Vec::new()))
            },
        )
        .await
        else {
            panic!("a closed stream is not a retryable failure");
        };

        assert!(
            error
                .to_string()
                .contains("jcode stream closed before completion"),
            "got: {error}"
        );
        assert_eq!(recorded(&models), ["test-executor-closed/primary"]);
    }

    // Time-window contracts use existing executor entrypoints and full-day fixtures.
    fn disabled_window_spec(value: serde_json::Value) -> ModelSpec {
        serde_json::from_value(value)
            .unwrap_or_else(|error| panic!("disabled_during fixture must deserialize: {error}"))
    }

    #[tokio::test]
    async fn disabled_window_startup_skips_without_cooldown_poisoning() {
        let primary = "test-window-startup/primary";
        let spare = "test-window-startup/spare";
        let spec = disabled_window_spec(serde_json::json!([
            {"model": primary, "disabled_during": ["00:00-24:00"]}, spare
        ]));
        let env = HashMap::new();
        let notices = recorder();
        let sink = Arc::clone(&notices);
        let on_notice = move |message: &str| record(&sink, message);
        let mut req = base_req(&env);
        req.model = Some(&spec);
        req.on_notice = Some(&on_notice);
        let mut attempts = Vec::new();
        run_with_fallback(&req, "jcode", Some(fast_policy(&[])), |model| {
            attempts.push(model.map(str::to_owned));
            Ok(canned(vec![StreamChunk::Done("ok".to_owned())]))
        })
        .await
        .unwrap_or_else(|error| panic!("startup skip failed: {error}"));
        assert_eq!(attempts, [Some(spare.to_owned())]);
        let notices = recorded(&notices);
        assert!(
            notices
                .iter()
                .any(|notice| notice.contains("disabled during `00:00-24:00`")),
            "{notices:?}"
        );
        assert!(
            !notices
                .iter()
                .any(|notice| notice == &format!("Model: {primary}"))
        );
        assert!(
            notices
                .iter()
                .any(|notice| notice == &format!("Model: {spare}"))
        );
        let unrestricted = ModelSpec::Single(primary.to_owned());
        req.model = Some(&unrestricted);
        attempts.clear();
        run_with_fallback(&req, "jcode", Some(fast_policy(&[])), |model| {
            attempts.push(model.map(str::to_owned));
            Ok(canned(vec![StreamChunk::Done("restored".to_owned())]))
        })
        .await
        .unwrap_or_else(|error| panic!("window must not register cooldown: {error}"));
        assert_eq!(attempts, [Some(primary.to_owned())]);
    }

    #[tokio::test]
    async fn disabled_window_mixed_cooldown_and_disabled_candidates_never_start() {
        let primary = "test-window-mixed/primary";
        let spare = "test-window-mixed/spare";
        let env = HashMap::new();
        let mut cooling_run = base_req(&env);
        cooling_run.model = fixture_model(Some(primary));
        let _ = run_with_fallback(&cooling_run, "jcode", Some(fast_policy(&[])), |_| {
            Ok(canned(vec![limit_chunk()]))
        })
        .await;

        let spec = disabled_window_spec(serde_json::json!([
            primary, {"model": spare, "disabled_during": ["00:00-24:00"]}
        ]));
        let notices = recorder();
        let sink = Arc::clone(&notices);
        let on_notice = move |message: &str| record(&sink, message);
        let mut req = base_req(&env);
        req.model = Some(&spec);
        req.on_notice = Some(&on_notice);
        let result = run_with_fallback(&req, "jcode", Some(fast_policy(&[])), |_| {
            panic!("mixed unavailable candidates must never launch a backend")
        })
        .await;
        let error = match result {
            Err(error) => error.to_string(),
            Ok(_) => panic!("mixed unavailable candidates must fail"),
        };
        assert!(
            error.contains("all configured models are unavailable"),
            "{error}"
        );
        assert!(
            !error.contains("all configured models are cooling down"),
            "{error}"
        );
        assert!(!error.contains("after retryable failures"), "{error}");
        let notices = recorded(&notices);
        assert!(!notices.iter().any(|notice| notice.starts_with("Model:")));
        assert!(notices.iter().any(|notice| {
            notice.contains(primary)
                && notice.contains(spare)
                && notice.contains("remaining")
                && notice.contains("00:00-24:00")
        }));
    }

    #[tokio::test]
    async fn disabled_window_all_disabled_including_policy_none_never_start() {
        for (value, policy) in [
            (
                serde_json::json!([
                    {"model": "test-window-blocked/one", "disabled_during": ["00:00-24:00"]},
                    {"model": "test-window-blocked/two", "disabled_during": ["00:00-24:00"]}
                ]),
                Some(fast_policy(&[])),
            ),
            (
                serde_json::json!([
                    {"model": "test-window-blocked/single", "disabled_during": ["00:00-24:00"]}
                ]),
                None,
            ),
        ] {
            let spec = disabled_window_spec(value);
            let env = HashMap::new();
            let notices = recorder();
            let sink = Arc::clone(&notices);
            let on_notice = move |message: &str| record(&sink, message);
            let mut req = base_req(&env);
            req.model = Some(&spec);
            req.on_notice = Some(&on_notice);
            let result = run_with_fallback(&req, "jcode", policy, |_| {
                panic!("disabled candidates must never launch a backend")
            })
            .await;
            let error = match result {
                Err(error) => error.to_string(),
                Ok(_) => panic!("all disabled must fail"),
            };
            assert!(
                error.contains("all configured models are unavailable"),
                "{error}"
            );
            assert!(error.contains("disabled during `00:00-24:00`"), "{error}");
            assert!(
                recorded(&notices)
                    .iter()
                    .all(|notice| !notice.starts_with("Model:"))
            );
        }
    }

    #[tokio::test]
    async fn disabled_window_chain_skips_effort_identity_preserving_retry_budget() {
        let primary = "test-window-chain/primary";
        let blocked = "test-window-chain/blocked";
        let spare = "test-window-chain/spare";
        let spec = disabled_window_spec(serde_json::json!([
            primary, {"model": blocked, "disabled_during": ["00:00-24:00"]}
        ]));
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = Some(&spec);
        req.max_retries = 1;
        let mut attempts = Vec::new();
        let outcome = run_with_fallback(
            &req,
            "jcode",
            Some(fast_policy(&[(
                primary,
                &[
                    "test-window-chain/blocked:high",
                    "test-window-chain/blocked:low",
                    spare,
                ],
            )])),
            |model| {
                let model = model.unwrap_or_default().to_owned();
                attempts.push(model.clone());
                if model == spare && attempts.iter().filter(|entry| *entry == spare).count() == 2 {
                    Ok(canned(vec![StreamChunk::Done(
                        "spare retry succeeded".to_owned(),
                    )]))
                } else {
                    Ok(canned(vec![limit_chunk()]))
                }
            },
        )
        .await
        .unwrap_or_else(|error| panic!("skipping must preserve spare retry budget: {error}"));
        assert_eq!(outcome.result.output, "spare retry succeeded");
        assert_eq!(attempts, [primary, spare, spare]);
        let unrestricted = ModelSpec::Single(blocked.to_owned());
        req.model = Some(&unrestricted);
        run_with_fallback(&req, "jcode", Some(fast_policy(&[])), |model| {
            assert_eq!(model, Some(blocked));
            Ok(canned(vec![StreamChunk::Done("available".to_owned())]))
        })
        .await
        .unwrap_or_else(|error| panic!("skipped chain identity was poisoned: {error}"));
    }

    #[tokio::test]
    async fn disabled_window_step_effort_override_still_skips_primary() {
        let workflow: ModelSpec = serde_yaml::from_str(
            "- model: test-window-step-runtime/primary:low\n  disabled_during: ['00:00-24:00']\n- test-window-step-runtime/spare\n",
        ).unwrap_or_else(|error| panic!("disabled_during YAML must deserialize: {error}"));
        let selected = crate::model_selection::step_model_spec(
            Some(&workflow),
            Some("test-window-step-runtime/primary:high"),
            Sdk::Jcode,
        )
        .unwrap_or_else(|| panic!("step override must produce a model spec"));
        assert_eq!(
            selected.primary(),
            Some("test-window-step-runtime/primary:high")
        );
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = Some(&selected);
        let mut attempts = Vec::new();
        run_with_fallback(&req, "jcode", Some(fast_policy(&[])), |model| {
            attempts.push(model.unwrap_or_default().to_owned());
            Ok(canned(vec![StreamChunk::Done("ok".to_owned())]))
        })
        .await
        .unwrap_or_else(|error| panic!("effort override lost availability: {error}"));
        assert_eq!(attempts, ["test-window-step-runtime/spare"]);
    }

    // -- read-only workspace guard -------------------------------------------

    #[cfg(unix)]
    fn sh_executor(script: &str) -> Executor {
        Executor::Command {
            command: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
        }
    }

    #[cfg(unix)]
    async fn run_in(
        executor: &Executor,
        dir: &Path,
        permission: crate::config::PermissionMode,
        cancel: Option<&CancellationToken>,
    ) -> Result<PromptOutcome> {
        let env = HashMap::new();
        executor
            .run(PromptRun {
                usage: None,
                prompt: "go",
                model: None,
                subagent_model: None,
                max_retries: 0,
                env: &env,
                mcp_servers: &EMPTY_MCP_SERVERS,
                on_notice: None,
                cancel_token: cancel,
                working_dir: Some(dir),
                stream: None,
                tools: Vec::new(),
                on_session_id: None,
                resume: None,
                computer_use: false,
                permission,
                strict_resume: false,
                tool_policy: crate::tool_policy::ToolPolicy::default(),
            })
            .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_run_returns_backend_result_when_workspace_is_unchanged() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(dir.path().join("a.txt"), "a").unwrap_or_else(|e| panic!("{e}"));
        let executor = sh_executor("cat >/dev/null; printf ok");
        let outcome = run_in(
            &executor,
            dir.path(),
            crate::config::PermissionMode::ReadOnly,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("unchanged workspace must succeed: {e}"));
        assert_eq!(outcome.result.output, "ok");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_run_fails_when_a_file_is_created_modified_or_deleted() {
        for script in [
            "cat >/dev/null; echo new > created.txt",
            "cat >/dev/null; echo changed > existing.txt",
            "cat >/dev/null; rm existing.txt",
        ] {
            let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
            std::fs::write(dir.path().join("existing.txt"), "old")
                .unwrap_or_else(|e| panic!("{e}"));
            let result = run_in(
                &sh_executor(script),
                dir.path(),
                crate::config::PermissionMode::ReadOnly,
                None,
            )
            .await;
            assert!(
                matches!(result, Err(CruiseError::ReadOnlyWorkspaceChanged)),
                "{script}: {result:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_run_prefers_permission_error_over_backend_failure() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let executor = sh_executor("cat >/dev/null; echo new > created.txt; exit 3");
        let result = run_in(
            &executor,
            dir.path(),
            crate::config::PermissionMode::ReadOnly,
            None,
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::ReadOnlyWorkspaceChanged)),
            "{result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_run_keeps_backend_failure_when_workspace_is_unchanged() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let executor = sh_executor("cat >/dev/null; exit 3");
        let result = run_in(
            &executor,
            dir.path(),
            crate::config::PermissionMode::ReadOnly,
            None,
        )
        .await;
        assert!(result.is_err());
        assert!(!matches!(
            result,
            Err(CruiseError::ReadOnlyWorkspaceChanged)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_run_prefers_permission_error_over_cancellation() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let token = CancellationToken::new();
        let executor = sh_executor("cat >/dev/null; echo new > created.txt; sleep 30");
        let canceller = token.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
            canceller.cancel();
        });
        let result = run_in(
            &executor,
            dir.path(),
            crate::config::PermissionMode::ReadOnly,
            Some(&token),
        )
        .await;
        handle.await.unwrap_or_else(|e| panic!("{e}"));
        assert!(
            matches!(result, Err(CruiseError::ReadOnlyWorkspaceChanged)),
            "{result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_and_full_runs_may_change_the_workspace() {
        for mode in [
            crate::config::PermissionMode::Edit,
            crate::config::PermissionMode::Full,
        ] {
            let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
            let executor = sh_executor("cat >/dev/null; echo new > created.txt; printf done");
            let outcome = run_in(&executor, dir.path(), mode, None)
                .await
                .unwrap_or_else(|e| panic!("{mode:?} must not be guarded: {e}"));
            assert_eq!(outcome.result.output, "done");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_guard_ignores_excluded_directories() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let executor = sh_executor(
            "cat >/dev/null; mkdir -p target node_modules; echo x > target/o; echo y > node_modules/m; printf ok",
        );
        let outcome = run_in(
            &executor,
            dir.path(),
            crate::config::PermissionMode::ReadOnly,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("excluded dirs are outside the snapshot: {e}"));
        assert_eq!(outcome.result.output, "ok");
    }
}
