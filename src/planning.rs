use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use uuid::Uuid;

use console::style;

use crate::agent_auth::{AuthScope, ensure_agents_authenticated};
use crate::ask_handler::AskHandler;
use crate::cancellation::CancellationToken;
use crate::config::WorkflowConfig;
use crate::error::Result;
use crate::executor::{Executor, PromptRun};
use crate::step::prompt::{PromptResult, StreamCallbacks};
use crate::variable::VariableStore;

// Built-in plan/fix/ask prompt templates, embedded at compile time. The `*_SDK`
// variants drive the agent via the `submit_plan` / `update_plan` / `ask_user`
// tools instead of writing the plan file directly. Shared by the CLI
// (`plan_cmd`) and the WebUI (`src/webui`) so the two never drift.
pub const PLAN_PROMPT_TEMPLATE: &str = include_str!("../prompts/plan.md");
pub const FIX_PLAN_PROMPT_TEMPLATE: &str = include_str!("../prompts/fix-plan.md");
pub const ASK_PLAN_PROMPT_TEMPLATE: &str = include_str!("../prompts/ask-plan.md");
pub const PLAN_PROMPT_TEMPLATE_SDK: &str = include_str!("../prompts/plan-sdk.md");
pub const FIX_PLAN_PROMPT_TEMPLATE_SDK: &str = include_str!("../prompts/fix-plan-sdk.md");
pub const ASK_PLAN_PROMPT_TEMPLATE_SDK: &str = include_str!("../prompts/ask-plan-sdk.md");
pub const VERIFY_PLAN_PROMPT_TEMPLATE: &str = include_str!("../prompts/verify-plan.md");
pub const VERIFY_RESULT_PROMPT_TEMPLATE: &str = include_str!("../prompts/verify-result.md");
/// "Grill me" planning variant: the agent interviews the user one question at a
/// time (via `ask_user`) until every design branch is resolved, then submits the
/// plan. SDK-only — it relies on the interactive `ask_user` tool.
pub const PLAN_GRILL_PROMPT_TEMPLATE_SDK: &str = include_str!("../prompts/plan-grill-sdk.md");

pub(crate) const PLAN_LANGUAGE_VAR: &str = "plan.language";

/// Template variable holding the ambiguity-handling guidance for the current
/// planning turn. Resolved from [`PlanPromptCtx::interactive`] on every
/// plan-related turn so interactive and headless (CI) runs get different
/// instructions.
pub(crate) const PLAN_CLARIFICATION_VAR: &str = "plan.clarification";

/// Guidance for interactive runs: the user can be reached via the `ask_user`
/// tool, so ambiguous requirements should be clarified rather than guessed.
const PLAN_CLARIFICATION_INTERACTIVE: &str = "**Whenever a requirement is genuinely ambiguous \
and the answer changes the plan, call the `ask_user` tool to ask the user a focused question \
instead of guessing. Prefer asking over assuming.**";

/// Guidance for non-interactive runs (piped stdin, CI, GitHub Actions): no
/// `ask_user` tool is registered, so the agent must never stop to wait for
/// clarification — it decides on stated assumptions and still submits a plan.
const PLAN_CLARIFICATION_NONINTERACTIVE: &str = "**This run is non-interactive: the `ask_user` \
tool is not available and no one can answer questions. Never defer work or end your turn to \
wait for clarification — when a requirement is ambiguous, choose the most reasonable \
interpretation, state the assumption explicitly in the plan, and continue.**";

/// Ambiguity-handling guidance for the current run's interactivity.
#[must_use]
pub(crate) fn clarification_guidance(interactive: bool) -> &'static str {
    if interactive {
        PLAN_CLARIFICATION_INTERACTIVE
    } else {
        PLAN_CLARIFICATION_NONINTERACTIVE
    }
}

/// Build the variable store used by all plan-related flows.
///
/// Registers both `{plan}` (the session plan file path) and `{plan.language}`
/// (the effective `languages.plan` value, including environment/locale
/// resolution applied before planning) so CLI and `WebUI` planning prompts resolve
/// the same variables.
#[must_use]
pub fn setup_plan_vars(
    session_input: String,
    plan_path: PathBuf,
    config: &WorkflowConfig,
) -> VariableStore {
    let mut vars = VariableStore::new(session_input);
    vars.set_named_file(crate::session::PLAN_VAR, plan_path);
    vars.set_named_value(PLAN_LANGUAGE_VAR, config.effective_plan_language());
    // This turn-specific clarification value is refreshed by
    // `run_plan_prompt_template`. Initializing it here keeps every built-in
    // initial template resolvable for callers that inspect it before executing
    // a prompt.
    vars.set_named_value(PLAN_CLARIFICATION_VAR, String::new());
    vars
}

/// Whether jcode-mode planning should drive the plan through the interactive
/// custom tools (`submit_plan` / `update_plan` / `ask_user`).
///
/// True only when the config selects the jcode SDK backend and
/// `interactive_planning` is left enabled. Backend selection is asked of
/// [`Executor`], not of `config.sdk` alone: a config that names neither `sdk:`
/// nor `command:` runs on the default `jcode` backend, and that default must
/// reach the same tool-based planning flow as an explicit `sdk: jcode`.
///
/// The jcode SDK supports custom tools, so this selects between the tool-based
/// and the file-writing planning flow. When false, planning uses the
/// file-writing (`command`-style) templates and registers no custom tools.
#[must_use]
pub fn sdk_plan_tools_enabled(config: &WorkflowConfig) -> bool {
    planning_chain_is_sdk_only(config) && config.interactive_planning()
}
fn selected_plan_candidates(config: &WorkflowConfig) -> crate::model_selection::ModelCandidates {
    let executor = Executor::new(config.sdk.as_deref(), &config.command);
    let model = Executor::plan_model(config.plan_model.as_ref(), config.model.as_ref());
    crate::model_selection::resolve_candidates(model.as_ref(), executor.default_backend())
}

/// Whether the planning chain mixes a command-capable candidate into per-candidate backends.
///
/// Legacy top-level `command` configurations (without candidate-level backends)
/// are not included here and keep their existing behavior.
pub(crate) fn planning_has_command_candidates(config: &WorkflowConfig) -> bool {
    let executor = Executor::new(config.sdk.as_deref(), &config.command);
    let model = Executor::plan_model(config.plan_model.as_ref(), config.model.as_ref());
    executor.uses_candidate_backends(model.as_ref()) && executor.includes_command(model.as_ref())
}

pub(crate) fn planning_has_sdk_candidate(config: &WorkflowConfig) -> bool {
    selected_plan_candidates(config).iter().any(|candidate| {
        matches!(
            candidate.backend,
            crate::model_selection::PromptBackend::Sdk(_)
        )
    })
}

/// Whether every planning candidate runs on jcode (Manager conversations rely on
/// jcode's durable session store).
pub(crate) fn planning_chain_is_jcode_only(config: &WorkflowConfig) -> bool {
    planning_chain_is_sdk_only(config)
        && selected_plan_candidates(config)
            .iter()
            .all(|candidate| candidate.backend == crate::model_selection::Sdk::Jcode.into())
}

/// Whether every planning candidate runs on an SDK backend, so SDK-only planning
/// features (tools, conversation retention, resume) may be used.
pub(crate) fn planning_chain_is_sdk_only(config: &WorkflowConfig) -> bool {
    let executor = Executor::new(config.sdk.as_deref(), &config.command);
    let model = Executor::plan_model(config.plan_model.as_ref(), config.model.as_ref());
    !executor.includes_command(model.as_ref())
        && (executor.is_sdk() || executor.uses_candidate_backends(model.as_ref()))
        && planning_has_sdk_candidate(config)
}

/// Reject a planning chain that includes `command` when the request needs SDK-only
/// planning. Must run before any planning request effect.
///
/// # Errors
///
/// Returns an error when a command-capable chain is combined with interactive
/// planning, a retained SDK conversation (Ask/Verify), or an SDK conversation that
/// is saved for resume or awaiting an answer.
pub(crate) fn ensure_planning_chain_supported(
    config: &WorkflowConfig,
    retains_conversation: bool,
    has_saved_conversation: bool,
) -> Result<()> {
    if !planning_has_command_candidates(config) {
        return Ok(());
    }
    if config.interactive_planning() {
        return Err(crate::error::CruiseError::InvalidStepConfig(
            "planning candidates that include `command` require `interactive_planning: false` or `--no-interactive-planning`".to_owned(),
        ));
    }
    if has_saved_conversation {
        return Err(crate::error::CruiseError::InvalidStepConfig(
            "an SDK planning conversation that is saved or awaiting an answer cannot be continued by a planning chain that includes `command`".to_owned(),
        ));
    }
    if retains_conversation && planning_has_sdk_candidate(config) {
        return Err(crate::error::CruiseError::InvalidStepConfig(
            "Ask and Verify with an SDK candidate require an SDK-only planning chain; remove `command` candidates from `plan_model`/`model`".to_owned(),
        ));
    }
    Ok(())
}

/// Select the plan-generation template for the configured backend.
#[must_use]
pub fn plan_template(config: &WorkflowConfig) -> &'static str {
    if sdk_plan_tools_enabled(config) {
        PLAN_PROMPT_TEMPLATE_SDK
    } else {
        PLAN_PROMPT_TEMPLATE
    }
}

/// Select the initial plan template, accounting for the "grill me" mode.
///
/// Grill mode is SDK-only and interactive-only (enforced by the caller before
/// reaching here); when `grill` is set it returns the grill template. Otherwise
/// it falls back to [`plan_template`].
#[must_use]
pub fn initial_plan_template(config: &WorkflowConfig, grill: bool) -> &'static str {
    if grill && sdk_plan_tools_enabled(config) {
        PLAN_GRILL_PROMPT_TEMPLATE_SDK
    } else {
        plan_template(config)
    }
}

/// Select the fix-plan template for the configured backend.
#[must_use]
pub fn fix_plan_template(config: &WorkflowConfig) -> &'static str {
    if sdk_plan_tools_enabled(config) {
        FIX_PLAN_PROMPT_TEMPLATE_SDK
    } else {
        FIX_PLAN_PROMPT_TEMPLATE
    }
}

/// Select the ask-plan template for the configured backend.
#[must_use]
pub fn ask_plan_template(config: &WorkflowConfig) -> &'static str {
    if sdk_plan_tools_enabled(config) {
        ASK_PLAN_PROMPT_TEMPLATE_SDK
    } else {
        ASK_PLAN_PROMPT_TEMPLATE
    }
}

/// Where a plan-related prompt is allowed to render transient terminal
/// progress. CLI callers opt in; event-driven clients keep it hidden.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlanProgress {
    /// Render the planning loader when stderr is an interactive terminal.
    Console,
    /// Do not render a terminal loader.
    Hidden,
}

/// Backend-stable context for a plan-related prompt.
///
/// Bundles the workflow config, the interactive UI handler (used by the jcode
/// `ask_user` tool), the session plan path (target of `submit_plan` /
/// `update_plan`), and execution settings. Built once per planning session and
/// reused across the plan / fix / ask turns.
pub struct PlanPromptCtx<'a> {
    /// Cruise session associated with this planning prompt.
    pub usage_session_id: Option<&'a str>,
    /// Workflow configuration (selects command vs jcode SDK backend, model refs).
    pub config: &'a WorkflowConfig,
    /// UI handler backing the jcode `ask_user` tool (CLI or `WebUI`).
    pub ask: Arc<dyn AskHandler>,
    /// Session `plan.md` path (where jcode plan tools read/write).
    pub plan_path: &'a Path,
    /// Whether the user can be reached interactively (controls which jcode tools
    /// are registered). Non-TTY runs pass `false`.
    pub interactive: bool,
    /// Explicit policy for transient planning progress output.
    pub progress: PlanProgress,
    /// Maximum rate-limit retries.
    pub rate_limit_retries: usize,
    /// Working directory for the command / agent.
    pub working_dir: Option<&'a Path>,
    /// Called when the jcode backend reports its session identity.
    pub on_session_id: Option<&'a crate::executor::SessionIdCallback<'a>>,
    /// Additional destination for model and fallback notices, separate from
    /// the terminal output used by this planning layer.
    pub on_notice: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    /// Cooperative cancellation token forwarded to the executor.
    pub cancel_token: Option<&'a CancellationToken>,
}

impl PlanPromptCtx<'_> {
    /// Build the executor for this planning context.
    #[must_use]
    fn executor(&self) -> Executor {
        Executor::new(self.config.sdk.as_deref(), &self.config.command)
    }
}

/// Ask-handler decorator used only while a planning loader is active.
///
/// The loader's control handle is shared without owning the render thread. A
/// pause therefore covers the blocking input operation without holding the
/// terminal lock, and both successful and failing handler results resume the
/// loader before returning to the SDK tool dispatcher.
struct PlanningAskHandler {
    inner: Arc<dyn AskHandler>,
    control: crate::spinner::SpinnerControl,
}

impl PlanningAskHandler {
    fn new(inner: Arc<dyn AskHandler>, control: crate::spinner::SpinnerControl) -> Self {
        Self { inner, control }
    }

    fn run<F>(&self, operation: F) -> Result<String>
    where
        F: FnOnce(&dyn AskHandler) -> Result<String>,
    {
        let pause = self.control.pause();
        let result = operation(self.inner.as_ref());
        drop(pause);
        self.control
            .flush_deferred(|notice| crate::status_eprintln!("{}", style(notice).dim()));
        result
    }
}

impl AskHandler for PlanningAskHandler {
    fn ask_user(&self, question: &str) -> Result<String> {
        self.run(|inner| inner.ask_user(question))
    }

    fn ask_user_with_cancellation(
        &self,
        question: &str,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<String> {
        self.run(|inner| inner.ask_user_with_cancellation(question, cancel_token))
    }
}

/// Resolve and execute a plan-related prompt template on the configured backend.
///
/// In jcode mode, when `register_plan_tools` is true the planning tools
/// (`ask_user` / `submit_plan` / `update_plan`) are injected so the agent can
/// write the plan. Read-only turns (the "Ask about the plan" flow) pass `false`
/// so no plan-writing tool is available and the saved plan cannot be mutated;
/// the agent answers from the plan it reads with jcode's built-in tools.
///
/// `resume` carries the backend session id forward, so the plan/fix/ask turns
/// share one conversation. Command mode leaves `resume` untouched.
///
/// # Errors
///
/// Returns an error if variable resolution fails, the backend fails, a rate
/// limit is hit and retries are exhausted, or — when the plan tools were
/// registered (`sdk:` planning with `register_plan_tools`) — the agent ended
/// its turn without a successful `submit_plan` / `update_plan` call (the
/// captured output is not a plan and is refused as a fallback).
pub async fn run_plan_prompt_template(
    ctx: &PlanPromptCtx<'_>,
    vars: &mut VariableStore,
    template: &str,
    label: &str,
    stream_callbacks: Option<&StreamCallbacks<'_>>,
    resume: &mut Option<crate::model_selection::SdkSessionId>,
    register_plan_tools: bool,
) -> Result<PromptResult> {
    run_plan_prompt_template_with_conversation(
        ctx,
        vars,
        template,
        label,
        stream_callbacks,
        resume,
        register_plan_tools,
        false,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "verification retains the SDK conversation across its two read-only turns"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the prompt, tools, sandbox, and conversation share one execution lifecycle"
)]
async fn run_plan_prompt_template_with_conversation(
    ctx: &PlanPromptCtx<'_>,
    vars: &mut VariableStore,
    template: &str,
    label: &str,
    stream_callbacks: Option<&StreamCallbacks<'_>>,
    resume: &mut Option<crate::model_selection::SdkSessionId>,
    register_plan_tools: bool,
    retain_turn_conversation: bool,
) -> Result<PromptResult> {
    let prompt = crate::prompt_render::render_plan_template(
        template,
        vars,
        ctx.config,
        ctx.plan_path,
        ctx.interactive,
    )?;
    let executor = ctx.executor();
    let model = crate::model_selection::planning_spec(
        ctx.config.plan_model.as_ref(),
        ctx.config.model.as_ref(),
    );
    ensure_planning_chain_supported(ctx.config, retain_turn_conversation, resume.is_some())?;
    ensure_agents_authenticated(ctx.config, AuthScope::Planning, ctx.working_dir)?;
    // Tool-based planning is gated on `interactive_planning`; when it is off the
    // plan is written to `{plan}` directly via the file-writing templates and no
    // custom tools are registered.
    let plan_tools_enabled = sdk_plan_tools_enabled(ctx.config);
    let conversation_enabled =
        planning_chain_is_sdk_only(ctx.config) && (plan_tools_enabled || retain_turn_conversation);
    let env = crate::engine::resolve_env(&ctx.config.env, &HashMap::new(), vars)?;
    crate::status_eprintln!("\n{} {}", style("▶").cyan().bold(), style(label).bold());
    let spinner = if ctx.progress == PlanProgress::Console
        && std::io::stderr().is_terminal()
        && !crate::console_mode::is_quiet()
    {
        Some(crate::spinner::Spinner::start("Planning..."))
    } else {
        None
    };
    let spinner_control = spinner
        .as_ref()
        .filter(|spinner| spinner.is_running())
        .map(crate::spinner::Spinner::control);
    let planning_ask: Arc<dyn AskHandler> = spinner_control.as_ref().map_or_else(
        || Arc::clone(&ctx.ask),
        |control| {
            Arc::new(PlanningAskHandler::new(
                Arc::clone(&ctx.ask),
                control.clone(),
            ))
        },
    );
    let (tools, plan_persisted) = if plan_tools_enabled && register_plan_tools {
        let set = crate::sdk_tools::planning_tools(
            ctx.plan_path.to_path_buf(),
            planning_ask,
            ctx.interactive,
            ctx.cancel_token.cloned(),
        );
        (set.tools, Some(set.plan_persisted))
    } else {
        (Vec::new(), None)
    };
    let sandbox_access = {
        #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
        {
            let mut access = crate::backend::jcode::SandboxAccess {
                read_only: true,
                require_bubblewrap: false,
                isolate: false,
                inputs: Vec::with_capacity(2),
                output_file: None,
                ..Default::default()
            };
            let writes_plan_file = register_plan_tools && !plan_tools_enabled;
            if writes_plan_file {
                access.output_file = Some(ctx.plan_path.to_path_buf());
            } else if ctx.plan_path.is_file() {
                access.inputs.push(ctx.plan_path.to_path_buf());
            }
            if let Some(session_dir) = ctx.plan_path.parent() {
                let attachments = session_dir.join(crate::attachments::ATTACHMENTS_DIRNAME);
                if attachments.is_dir() {
                    access.inputs.push(attachments);
                }
            }
            access
        }
        #[cfg(not(all(target_os = "linux", feature = "jcode-bubblewrap")))]
        {
            crate::backend::jcode::SandboxAccess::default()
        }
    };
    let on_notice = |msg: &str| {
        if let Some(control) = &spinner_control {
            control.notify_or_defer(msg.to_string(), |notice| {
                crate::status_eprintln!("{}", style(notice).dim());
            });
        } else {
            crate::status_eprintln!("{}", style(msg).dim());
        }
        if let Some(cb) = ctx.on_notice {
            cb(msg);
        }
    };
    let outcome = executor
        .run_with_jcode_access(
            PromptRun {
                usage: Some(crate::usage::UsageScope {
                    session_id: ctx.usage_session_id,
                    step: None,
                    purpose: crate::usage::UsagePurpose::Planning,
                }),
                prompt: &prompt,
                model,
                subagent_model: ctx.config.subagent_model.as_ref(),
                max_retries: ctx.rate_limit_retries,
                env: &env,
                mcp_servers: &ctx.config.mcp_servers,
                on_notice: Some(&on_notice),
                cancel_token: ctx.cancel_token,
                working_dir: ctx.working_dir,
                stream: stream_callbacks,
                tools,
                on_session_id: conversation_enabled.then_some(ctx.on_session_id).flatten(),
                resume: conversation_enabled.then(|| resume.clone()).flatten(),
                computer_use: ctx.config.computer_use(),
                permission: crate::config::PermissionMode::Full,
                strict_resume: retain_turn_conversation,
                tool_policy: crate::tool_policy::ToolPolicy::default(),
            },
            sandbox_access,
        )
        .await;
    drop(spinner);

    let outcome = outcome?;
    ensure_plan_persisted(plan_persisted.as_deref())?;
    // Carry the backend session id forward only for SDK turns that return one.
    // Assigning `None` also clears any stale session id from a prior backend.
    if conversation_enabled {
        *resume = outcome.session_id;
    } else {
        *resume = None;
    }
    Ok(outcome.result)
}

/// Generate specifications, verify them off the async runtime, and interpret the report.
///
/// # Errors
///
/// Returns an error if prompt execution, verification, or report delivery fails,
/// if the plan path has no session directory, or if the verification task fails.
pub async fn run_verify_flow(
    ctx: &PlanPromptCtx<'_>,
    vars: &mut VariableStore,
    resume: &mut Option<crate::model_selection::SdkSessionId>,
    streams: Option<&StreamCallbacks<'_>>,
    on_report: &(dyn Fn(&str) -> Result<()> + Send + Sync),
) -> Result<()> {
    let output = run_plan_prompt_template_with_conversation(
        ctx,
        vars,
        VERIFY_PLAN_PROMPT_TEMPLATE,
        "[verify] generating specifications...",
        streams,
        resume,
        false,
        true,
    )
    .await?;
    let blocks = crate::formal_verify::extract_blocks(&output.output);
    if blocks.blocks.is_empty() && blocks.over_limit.is_empty() {
        on_report("No quint/alloy blocks were found, so nothing was verified.\n")?;
        return Ok(());
    }
    let session_dir = ctx
        .plan_path
        .parent()
        .ok_or_else(|| {
            crate::error::CruiseError::Other("plan path has no session directory".into())
        })?
        .to_path_buf();
    let timeout = ctx.config.formal_verify_timeout();
    let cancel = ctx.cancel_token.cloned();
    let report = tokio::task::spawn_blocking(move || {
        crate::formal_verify::verify_blocks(blocks, &session_dir, timeout, cancel.as_ref())
    })
    .await
    .map_err(|error| {
        crate::error::CruiseError::Other(format!("verification task failed: {error}"))
    })??;
    let report = report.render_markdown();
    on_report(&report)?;
    vars.set_prev_input(Some(report));
    let interpretation = run_plan_prompt_template_with_conversation(
        ctx,
        vars,
        VERIFY_RESULT_PROMPT_TEMPLATE,
        "[verify] interpreting results...",
        streams,
        resume,
        false,
        true,
    )
    .await?;
    if streams.is_none() {
        on_report(&interpretation.output)?;
    }
    Ok(())
}

/// Guard against tool-based planning that ended without persisting its plan.
///
/// When `submit_plan` / `update_plan` are registered, the agent must complete
/// one before ending its turn. Clarification requests and handoff notes are not
/// plans and must not be adopted as `plan.md`.
///
/// Turns without plan tools pass `None` and keep the captured-output fallback.
fn ensure_plan_persisted(plan_persisted: Option<&AtomicBool>) -> Result<()> {
    let Some(flag) = plan_persisted else {
        return Ok(());
    };
    if flag.load(Ordering::SeqCst) {
        return Ok(());
    }
    Err(crate::error::CruiseError::Other(
        "planning agent ended its turn without persisting the plan: tool-based planning \
         requires a successful `submit_plan` (or `update_plan`) call before the turn ends, \
         but neither tool completed. Refusing to adopt the agent's final message as the plan. \
         This typically means the model stopped to wait for clarification it could not receive, \
         or it does not support the planning tools."
            .to_string(),
    ))
}

/// Write the user input directly as plan.md, bypassing LLM generation.
///
/// Returns the plan markdown content (== trimmed `input`).
///
/// # Errors
///
/// Returns an error if `input` is empty or whitespace-only, or if the file cannot be written.
pub fn write_input_as_plan(plan_path: &Path, input: &str) -> Result<String> {
    let content = input.trim().to_string();
    if content.is_empty() {
        return Err(crate::error::CruiseError::Other(
            "cannot use empty input as plan".to_string(),
        ));
    }
    write_plan_atomically(plan_path, content.as_bytes())
        .map_err(|e| crate::error::CruiseError::Other(format!("failed to write plan: {e}")))?;
    Ok(content)
}

/// Recover a saved planning conversation when its configuration still matches.
/// Legacy sessions without owner metadata use the only supported backend:
/// `jcode`.
#[must_use]
pub fn saved_plan_session(
    session: &crate::session::SessionState,
    config: &WorkflowConfig,
) -> Option<crate::model_selection::SdkSessionId> {
    use crate::model_selection::{Sdk, SdkSessionId};

    if !sdk_plan_tools_enabled(config) {
        return None;
    }
    let identity = session
        .config
        .stable_identity(session.repo.as_deref(), &session.id);
    let key = plan_conversation_key(config, &identity);
    if session.plan_conversation_key.as_deref() != Some(key.as_str()) {
        return None;
    }
    let sdk = match session.plan_conversation_backend.as_deref() {
        Some(owner) => Sdk::from_name(owner)?,
        None => Sdk::Jcode,
    };
    Some(SdkSessionId {
        sdk,
        id: session.plan_conversation_id.clone()?,
    })
}

/// Build the stable identity used to decide whether a planning conversation
/// can be resumed. Both configuration identity and effective serialized
/// content are included, so changing settings naturally invalidates resume.
#[must_use]
pub fn plan_conversation_key(config: &WorkflowConfig, config_identity: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(config_identity.as_bytes());
    hasher.update([0]);
    // Jcode keeps the historical "sdk" marker so saved conversations stay resumable.
    let backend = match Executor::new(config.sdk.as_deref(), &config.command) {
        Executor::Devin => "sdk:devin",
        executor if executor.is_sdk() => "sdk",
        _ => "command",
    };
    hasher.update(backend.as_bytes());
    hasher.update([0]);
    hasher.update(
        config
            .model
            .as_ref()
            .and_then(crate::config::ModelSpec::primary)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update([0]);
    hasher.update(
        config
            .plan_model
            .as_ref()
            .and_then(crate::config::ModelSpec::primary)
            .unwrap_or_default()
            .as_bytes(),
    );
    hasher.update([0]);
    for command in &config.command {
        hasher.update(command.as_bytes());
        hasher.update([0]);
    }
    if let Ok(value) = serde_json::to_value(config) {
        hasher.update(serde_json::to_vec(&value).unwrap_or_default());
    }
    let digest = hasher.finalize();
    let mut key = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(key, "{byte:02x}");
    }
    key
}

/// Write bytes to a path by replacing it atomically.
///
/// The parent directory is created when necessary, and a temporary file is
/// removed if writing or renaming fails.
///
/// # Errors
///
/// Returns an error if the parent directory cannot be created, the temporary
/// file cannot be written, or the replacement cannot be renamed into place.
pub fn write_plan_atomically(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path.file_name().map_or_else(
        || "plan".to_string(),
        |value| value.to_string_lossy().into_owned(),
    );
    let tmp = parent.join(format!(".{name}.{}.tmp", Uuid::new_v4().simple()));
    if let Err(error) = std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, path)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Resolve plan content from the plan file, then stdout and stderr.
///
/// # Errors
///
/// Returns an error if no source produced content.
pub fn resolve_generated_plan_content(
    plan_path: &Path,
    stdout: &str,
    stderr: &str,
) -> Result<String> {
    crate::metadata::resolve_plan_content(plan_path, stdout, stderr)
}

#[cfg(test)]
#[path = "planning/auth_contract_tests.rs"]
mod auth_contract_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn make_temp_dir() -> TempDir {
        TempDir::new().unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[test]
    fn write_input_as_plan_writes_trimmed_content_to_file() {
        // Given: a temp dir and input with surrounding whitespace
        let dir = make_temp_dir();
        let plan_path = dir.path().join("plan.md");

        // When
        let content = write_input_as_plan(&plan_path, "  implement feature X  ")
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: trimmed content returned and written to file
        assert_eq!(content, "implement feature X");
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap_or_else(|e| panic!("{e:?}")),
            "implement feature X"
        );
    }

    #[test]
    fn write_input_as_plan_returns_err_for_empty_input() {
        // Given: empty string input
        let dir = make_temp_dir();
        let plan_path = dir.path().join("plan.md");

        // When / Then: error returned, file not created
        assert!(write_input_as_plan(&plan_path, "").is_err());
        assert!(!plan_path.exists());
    }

    #[test]
    fn write_input_as_plan_returns_err_for_whitespace_only_input() {
        // Given: whitespace-only input (spaces, newline, tab)
        let dir = make_temp_dir();
        let plan_path = dir.path().join("plan.md");

        // When / Then: error returned
        assert!(write_input_as_plan(&plan_path, "   \n\t  ").is_err());
    }

    #[test]
    fn write_input_as_plan_preserves_multiline_markdown() {
        // Given: multi-line markdown content
        let dir = make_temp_dir();
        let plan_path = dir.path().join("plan.md");
        let input = "# Plan\n\n- step 1\n- step 2";

        // When
        let content = write_input_as_plan(&plan_path, input).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: internal newlines preserved; file content matches return value
        assert_eq!(content, "# Plan\n\n- step 1\n- step 2");
        assert_eq!(
            std::fs::read_to_string(&plan_path).unwrap_or_else(|e| panic!("{e:?}")),
            content
        );
    }

    #[test]
    fn write_input_as_plan_returns_err_on_invalid_path() {
        // Given: a plan path whose parent is a regular file, so directory creation fails
        let dir = make_temp_dir();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "").unwrap_or_else(|e| panic!("{e:?}"));
        let plan_path = blocker.join("plan.md");

        // When / Then: error returned because the parent cannot be created
        assert!(write_input_as_plan(&plan_path, "some content").is_err());
    }

    // -- template selection ---------------------------------------------------

    fn config_with(sdk: Option<&str>, command: Option<&str>) -> WorkflowConfig {
        let mut yaml = String::new();
        if let Some(s) = sdk {
            yaml.push_str("sdk: ");
            yaml.push_str(s);
            yaml.push('\n');
        }
        if let Some(c) = command {
            yaml.push_str("command: [");
            yaml.push_str(c);
            yaml.push_str("]\n");
        }
        yaml.push_str("steps:\n  s1:\n    prompt: hi\n");
        WorkflowConfig::from_yaml(&yaml).unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[test]
    fn templates_select_command_variants_without_sdk() {
        let config = config_with(None, Some("echo"));
        assert_eq!(plan_template(&config), PLAN_PROMPT_TEMPLATE);
        assert_eq!(fix_plan_template(&config), FIX_PLAN_PROMPT_TEMPLATE);
        assert_eq!(ask_plan_template(&config), ASK_PLAN_PROMPT_TEMPLATE);
    }

    #[test]
    fn templates_select_sdk_variants_with_sdk() {
        let config = config_with(Some("jcode"), None);
        assert_eq!(plan_template(&config), PLAN_PROMPT_TEMPLATE_SDK);
        assert_eq!(fix_plan_template(&config), FIX_PLAN_PROMPT_TEMPLATE_SDK);
        assert_eq!(ask_plan_template(&config), ASK_PLAN_PROMPT_TEMPLATE_SDK);
    }

    /// A config naming neither `sdk:` nor `command:` runs on the default `jcode`
    /// backend, so it must get the tool-based planning flow — the built-in
    /// workflow names no backend, and it used to be an explicit SDK config.
    #[test]
    fn templates_select_sdk_variants_for_the_default_backend() {
        let config = config_with(None, None);
        assert!(sdk_plan_tools_enabled(&config));
        assert_eq!(plan_template(&config), PLAN_PROMPT_TEMPLATE_SDK);
        assert_eq!(fix_plan_template(&config), FIX_PLAN_PROMPT_TEMPLATE_SDK);
        assert_eq!(ask_plan_template(&config), ASK_PLAN_PROMPT_TEMPLATE_SDK);
        assert_eq!(
            initial_plan_template(&config, true),
            PLAN_GRILL_PROMPT_TEMPLATE_SDK,
            "grill mode must stay available on the default backend"
        );
    }

    /// Build an SDK config with `interactive_planning: false`.
    fn sdk_config_no_interactive() -> WorkflowConfig {
        WorkflowConfig::from_yaml(
            "sdk: jcode\ninteractive_planning: false\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[test]
    fn interactive_planning_defaults_to_true_for_sdk() {
        // Omitting the field keeps the tool-based interactive flow (SDK templates).
        let config = config_with(Some("jcode"), None);
        assert!(config.interactive_planning());
        assert!(sdk_plan_tools_enabled(&config));
    }

    #[test]
    fn sdk_plan_tools_disabled_when_interactive_planning_off() {
        let config = sdk_config_no_interactive();
        assert!(!sdk_plan_tools_enabled(&config));
    }

    #[test]
    fn templates_fall_back_to_command_variants_when_interactive_planning_off() {
        // Tool-less SDK planning reuses the file-writing (command-style) templates
        // so the agent writes `{plan}` directly with no custom tools.
        let config = sdk_config_no_interactive();
        assert_eq!(plan_template(&config), PLAN_PROMPT_TEMPLATE);
        assert_eq!(fix_plan_template(&config), FIX_PLAN_PROMPT_TEMPLATE);
        assert_eq!(ask_plan_template(&config), ASK_PLAN_PROMPT_TEMPLATE);
    }

    #[test]
    fn grill_ignored_when_interactive_planning_off() {
        // Grill needs the `ask_user` tool, which is not registered in the
        // tool-less flow; the initial template falls back to the file-writing one.
        let config = sdk_config_no_interactive();
        assert_eq!(initial_plan_template(&config, true), PLAN_PROMPT_TEMPLATE);
    }

    #[test]
    fn sdk_and_command_templates_differ() {
        // Guards against the two variant sets accidentally pointing at the same file.
        assert_ne!(PLAN_PROMPT_TEMPLATE, PLAN_PROMPT_TEMPLATE_SDK);
        assert_ne!(FIX_PLAN_PROMPT_TEMPLATE, FIX_PLAN_PROMPT_TEMPLATE_SDK);
        assert_ne!(ASK_PLAN_PROMPT_TEMPLATE, ASK_PLAN_PROMPT_TEMPLATE_SDK);
    }

    // -- grill template selection ---------------------------------------------

    #[test]
    fn initial_plan_template_uses_grill_variant_for_sdk_when_enabled() {
        let config = config_with(Some("jcode"), None);
        assert_eq!(
            initial_plan_template(&config, true),
            PLAN_GRILL_PROMPT_TEMPLATE_SDK
        );
    }

    #[test]
    fn initial_plan_template_uses_standard_sdk_variant_when_grill_off() {
        let config = config_with(Some("jcode"), None);
        assert_eq!(
            initial_plan_template(&config, false),
            PLAN_PROMPT_TEMPLATE_SDK
        );
    }

    #[test]
    fn initial_plan_template_ignores_grill_without_sdk() {
        // Grill is SDK-only; the command backend falls back to the standard plan
        // template even if the flag is set (the CLI rejects this combo earlier).
        let config = config_with(None, Some("echo"));
        assert_eq!(initial_plan_template(&config, true), PLAN_PROMPT_TEMPLATE);
    }

    #[test]
    fn grill_template_differs_from_standard_sdk_plan() {
        assert_ne!(PLAN_GRILL_PROMPT_TEMPLATE_SDK, PLAN_PROMPT_TEMPLATE_SDK);
    }

    /// Given: a legacy top-level `command` with a string model list and default interactive planning
    /// When: the planning chain is checked for SDK-only retention and resume
    /// Then: it is not gated, keeping the existing command planning behavior
    #[test]
    fn legacy_command_planning_chain_is_not_gated() {
        let config = WorkflowConfig::from_yaml(
            "command: [echo]\nmodel: [a, b]\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!planning_has_command_candidates(&config));
        assert!(!planning_chain_is_sdk_only(&config));
        assert!(ensure_planning_chain_supported(&config, true, true).is_ok());
    }

    #[test]
    fn mixed_planning_requires_noninteractive_mode_and_no_sdk_conversation_retention() {
        let all_command = WorkflowConfig::from_yaml(
            "sdk: jcode\ninteractive_planning: false\nplan_model: [{model: external, command: [runner]}]\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(planning_has_command_candidates(&all_command));
        assert!(!planning_chain_is_sdk_only(&all_command));
        assert!(ensure_planning_chain_supported(&all_command, true, false).is_ok());

        let interactive = WorkflowConfig::from_yaml(
            "sdk: jcode\ninteractive_planning: true\nplan_model: [{model: external, command: [runner]}]\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let Err(error) = ensure_planning_chain_supported(&interactive, false, false) else {
            panic!("interactive mixed planning must be rejected");
        };
        assert!(
            error.to_string().contains("interactive_planning: false"),
            "{error}"
        );

        let mixed = WorkflowConfig::from_yaml(
            "sdk: jcode\ninteractive_planning: false\nplan_model: [{model: external, command: [runner]}, {model: planner, sdk: jcode}]\nsteps:\n  s1:\n    prompt: hi\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let Err(error) = ensure_planning_chain_supported(&mixed, true, false) else {
            panic!("retained SDK planning must reject a command candidate");
        };
        assert!(error.to_string().contains("Ask and Verify"), "{error}");
        assert!(ensure_planning_chain_supported(&mixed, false, true).is_err());
    }

    // -- cancel_token field in PlanPromptCtx -----------------------------------

    use crate::ask_handler::NoninteractiveAskHandler;
    use crate::cancellation::CancellationToken;
    #[cfg(unix)]
    use crate::error::CruiseError;
    #[cfg(unix)]
    use crate::variable::VariableStore;
    use std::sync::Arc;

    fn make_ctx_no_token<'a>(config: &'a WorkflowConfig, plan_path: &'a Path) -> PlanPromptCtx<'a> {
        PlanPromptCtx {
            usage_session_id: None,
            config,
            ask: Arc::new(NoninteractiveAskHandler),
            plan_path,
            interactive: false,
            progress: PlanProgress::Hidden,
            rate_limit_retries: 0,
            working_dir: None,
            on_session_id: None,
            on_notice: None,
            cancel_token: None,
        }
    }

    /// Given: a `PlanPromptCtx` built without a cancel token
    /// When: the field is inspected
    /// Then: `cancel_token` is None
    #[test]
    fn plan_prompt_ctx_cancel_token_is_none_when_not_set() {
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");
        let config = config_with(None, Some("\"echo\""));

        let ctx = make_ctx_no_token(&config, &plan_path);

        assert!(ctx.cancel_token.is_none());
    }

    /// Given: a `CancellationToken` passed into `PlanPromptCtx`
    /// When: the field is inspected
    /// Then: `cancel_token` is Some, pointing at the original token's state
    #[test]
    fn plan_prompt_ctx_cancel_token_stored_when_provided() {
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");
        let config = config_with(None, Some("\"echo\""));
        let token = CancellationToken::new();

        let ctx = PlanPromptCtx {
            usage_session_id: None,
            config: &config,
            ask: Arc::new(NoninteractiveAskHandler),
            plan_path: &plan_path,
            interactive: false,
            progress: PlanProgress::Hidden,
            rate_limit_retries: 0,
            working_dir: None,
            on_session_id: None,
            on_notice: None,
            cancel_token: Some(&token),
        };

        assert!(ctx.cancel_token.is_some());
        // Cancelling the token is visible through the stored reference.
        token.cancel();
        assert!(
            ctx.cancel_token
                .unwrap_or_else(|| panic!("cancel_token was set above"))
                .is_cancelled()
        );
    }

    /// Given: no cancel token, command backend = cat
    /// When: `run_plan_prompt_template` is called with a simple template
    /// Then: returns Ok (baseline — no regression)
    #[cfg(unix)]
    #[tokio::test]
    async fn empty_planning_array_retains_command_primary() {
        let _guard = crate::test_support::lock_process();
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");
        let config = WorkflowConfig::from_yaml("command: [sh, -c, 'cat >/dev/null; printf %s \"$1\"', sh, '{model}']\nmodel: [command-primary, command-fallback]\nplan_model: []\nsteps:\n  plan:\n    prompt: plan\n").unwrap_or_else(|error| panic!("parse command workflow with empty planning model array: {error}"));
        let ctx = make_ctx_no_token(&config, &plan_path);
        let mut vars = VariableStore::new("input".into());
        let result =
            run_plan_prompt_template(&ctx, &mut vars, "hello", "test", None, &mut None, false)
                .await
                .unwrap_or_else(|error| {
                    panic!("run planning prompt with command primary model: {error}")
                });
        assert_eq!(result.output, "command-primary");
        assert_eq!(
            crate::executor::Executor::plan_model(
                config.plan_model.as_ref(),
                config.model.as_ref()
            ),
            config.model
        );
        assert_eq!(
            serde_json::to_value(&config)
                .unwrap_or_else(|error| panic!("serialize planning workflow: {error}"))["plan_model"],
            serde_json::json!([])
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_plan_prompt_template_with_no_cancel_token_completes() {
        let _guard = crate::test_support::lock_process();
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");
        std::fs::write(&plan_path, "").unwrap_or_else(|e| panic!("{e:?}"));
        let config = config_with(None, Some("\"cat\""));
        let ctx = make_ctx_no_token(&config, &plan_path);
        let mut vars = VariableStore::new("test input".to_string());
        let mut resume = None;

        let result =
            run_plan_prompt_template(&ctx, &mut vars, "hello", "test", None, &mut resume, false)
                .await;

        assert!(result.is_ok(), "expected Ok, got: {result:?}");
    }

    /// Given: a pre-cancelled token and a blocking command (sleep 100)
    /// When: `run_plan_prompt_template` is called
    /// Then: returns `CruiseError::Interrupted` before the 5-second timeout
    ///
    /// If this test times out, the `cancel_token` is not forwarded to `PromptRun`.
    #[cfg(unix)]
    #[tokio::test]
    async fn run_plan_prompt_template_pre_cancelled_token_returns_interrupted() {
        let _guard = crate::test_support::lock_process();
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");
        std::fs::write(&plan_path, "").unwrap_or_else(|e| panic!("{e:?}"));
        let config = config_with(None, Some("\"sleep\", \"100\""));
        let token = CancellationToken::new();
        token.cancel();

        let ctx = PlanPromptCtx {
            usage_session_id: None,
            config: &config,
            ask: Arc::new(NoninteractiveAskHandler),
            plan_path: &plan_path,
            interactive: false,
            progress: PlanProgress::Hidden,
            rate_limit_retries: 0,
            working_dir: None,
            on_session_id: None,
            on_notice: None,
            cancel_token: Some(&token),
        };
        let mut vars = VariableStore::new("test input".to_string());
        let mut resume = None;

        let timed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            run_plan_prompt_template(&ctx, &mut vars, "hello", "test", None, &mut resume, false),
        )
        .await;

        assert!(
            timed.is_ok(),
            "timed out — cancel_token is not forwarded to PromptRun"
        );
        assert!(
            matches!(
                timed.unwrap_or_else(|e| panic!("{e:?}")),
                Err(CruiseError::Interrupted)
            ),
            "expected CruiseError::Interrupted"
        );
    }

    // -- resolve_generated_plan_content ----------------------------------------

    #[test]
    fn resolve_generated_plan_content_returns_content_when_plan_file_exists() {
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");
        std::fs::write(&plan_path, "# Existing Plan\n\nSteps here.")
            .unwrap_or_else(|e| panic!("{e:?}"));

        let result =
            resolve_generated_plan_content(&plan_path, "", "").unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(result, "# Existing Plan\n\nSteps here.");
    }

    #[test]
    fn resolve_generated_plan_content_returns_stdout_when_nonempty() {
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");

        let result = resolve_generated_plan_content(&plan_path, "# Plan from stdout", "")
            .unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(result, "# Plan from stdout");
    }

    #[test]
    fn resolve_generated_plan_content_preserves_original_error_when_sources_are_empty() {
        let tmp = make_temp_dir();
        let plan_path = tmp.path().join("plan.md");

        let result = resolve_generated_plan_content(&plan_path, "", "");

        assert!(result.is_err(), "expected Err, got: {result:?}");
        let Err(err) = result else {
            panic!("expected Err, got: {result:?}")
        };
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("plan generation produced no output"),
            "should keep original error when no sources produce content: {err_msg}"
        );
    }

    // -- clarification guidance ------------------------------------------------

    #[test]
    fn clarification_guidance_interactive_prefers_ask_user() {
        let guidance = clarification_guidance(true);
        assert!(guidance.contains("ask_user"), "got: {guidance}");
        assert!(guidance.contains("Prefer asking"), "got: {guidance}");
    }

    #[test]
    fn clarification_guidance_noninteractive_forbids_waiting() {
        let guidance = clarification_guidance(false);
        assert!(guidance.contains("non-interactive"), "got: {guidance}");
        assert!(
            guidance.contains("not available"),
            "must state ask_user is unavailable: {guidance}"
        );
        assert!(
            !guidance.contains("Prefer asking"),
            "must not instruct asking when no one can answer: {guidance}"
        );
    }

    #[test]
    fn sdk_templates_resolve_clarification_var_in_both_modes() {
        let config = config_with(Some("jcode"), None);
        for interactive in [true, false] {
            let mut vars = setup_plan_vars("task".to_string(), PathBuf::from("plan.md"), &config);
            // The fix template also references {prev.input} (the change request).
            vars.set_prev_input(Some("change request".to_string()));
            vars.set_named_value(
                PLAN_CLARIFICATION_VAR,
                clarification_guidance(interactive).to_string(),
            );
            for template in [PLAN_PROMPT_TEMPLATE_SDK, FIX_PLAN_PROMPT_TEMPLATE_SDK] {
                let resolved = vars
                    .resolve(template)
                    .unwrap_or_else(|e| panic!("template must resolve: {e:?}"));
                assert!(
                    !resolved.contains("{plan.clarification}"),
                    "placeholder must be substituted"
                );
                assert!(
                    resolved.contains(clarification_guidance(interactive)),
                    "resolved template must carry the {interactive}-mode guidance"
                );
            }
        }
    }

    /// Given: a command backend and a template referencing `{plan.clarification}`
    /// When: `run_plan_prompt_template` runs in either interactivity mode
    /// Then: the variable is set before resolution, so the resolved prompt
    ///       (echoed back by `cat`) equals the mode's guidance
    #[cfg(unix)]
    #[tokio::test]
    async fn run_plan_prompt_template_sets_clarification_var_before_resolve() {
        let _guard = crate::test_support::lock_process();
        for interactive in [true, false] {
            let tmp = make_temp_dir();
            let plan_path = tmp.path().join("plan.md");
            let config = config_with(None, Some("\"cat\""));
            let ctx = PlanPromptCtx {
                interactive,
                ..make_ctx_no_token(&config, &plan_path)
            };
            let mut vars = VariableStore::new("test input".to_string());
            let mut resume = None;

            let result = run_plan_prompt_template(
                &ctx,
                &mut vars,
                "{plan.clarification}",
                "test",
                None,
                &mut resume,
                false,
            )
            .await
            .unwrap_or_else(|e| panic!("expected Ok: {e:?}"));

            assert_eq!(
                result.output.trim(),
                clarification_guidance(interactive),
                "wrong guidance for interactive={interactive}"
            );
        }
    }

    // -- ensure_plan_persisted --------------------------------------------------

    #[test]
    fn ensure_plan_persisted_passes_without_plan_tools() {
        // Turns without registered plan tools (command backend, tool-less
        // planning, read-only Ask flow) are never guarded.
        assert!(ensure_plan_persisted(None).is_ok());
    }

    #[test]
    fn ensure_plan_persisted_passes_when_plan_was_persisted() {
        let flag = AtomicBool::new(true);
        assert!(ensure_plan_persisted(Some(&flag)).is_ok());
    }

    #[test]
    fn ensure_plan_persisted_errors_when_agent_never_persisted() {
        let flag = AtomicBool::new(false);
        let result = ensure_plan_persisted(Some(&flag));
        let Err(err) = result else {
            panic!("expected Err, got: {result:?}")
        };
        let msg = err.to_string();
        assert!(msg.contains("submit_plan"), "got: {msg}");
        assert!(msg.contains("without persisting"), "got: {msg}");
    }
}
