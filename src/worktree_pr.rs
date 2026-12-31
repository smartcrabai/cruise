use opentelemetry::trace::FutureExt as OtelFutureExt;
/// Shared worktree PR helper functions used by both the CLI and the `WebUI`.
///
/// Functions in this module are extracted from `run_cmd.rs` so that
/// `src/webui` can call the same PR post-processing logic
/// without duplicating it.
use std::path::Path;

use console::style;

use crate::cancellation::CancellationToken;
use crate::engine::{ExecutionContext, execute_steps_with_graph};
use crate::error::{CruiseError, Result};
use crate::file_tracker::FileTracker;
use crate::option_handler::OptionHandler;
use crate::session::SessionState;
use crate::variable::VariableStore;
use crate::workflow::CompiledWorkflow;
use crate::worktree;

#[cfg(all(unix, feature = "microvm-experimental"))]
mod imported;
#[cfg(all(unix, feature = "microvm-experimental"))]
pub(crate) use imported::workflow_changes_error;

// --- Constants ----------------------------------------------------------------

const PR_NUMBER_VAR: &str = "pr.number";
pub(crate) const PR_URL_VAR: &str = "pr.url";
const COMMIT_COAUTHOR_NAME_ENV: &str = "CRUISE_COMMIT_COAUTHOR_NAME";
const COMMIT_COAUTHOR_EMAIL_ENV: &str = "CRUISE_COMMIT_COAUTHOR_EMAIL";
const CREATE_PR_PROMPT_TEMPLATE: &str = include_str!("../prompts/create-pr.md");
const PUBLICATION_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_ASKPASS", "/usr/bin/false"),
    ("SSH_ASKPASS", "/usr/bin/false"),
    ("SSH_ASKPASS_REQUIRE", "never"),
    ("GCM_INTERACTIVE", "never"),
    ("GH_PROMPT_DISABLED", "1"),
    // https://docs.gitlab.com/cli/configuration/ documents this glab setting.
    ("GLAB_NO_PROMPT", "1"),
];

// --- Types --------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
    Created,
    NoChanges,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PublicationOutcome {
    Created,
    SkippedNoCommits,
    DisabledByConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrAttemptOutcome {
    Created {
        url: String,
        commit_outcome: CommitOutcome,
    },
    SkippedNoCommits,
    CreateFailed {
        error: String,
        commit_outcome: CommitOutcome,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CommitCoauthor {
    name: String,
    email: String,
}

impl PrAttemptOutcome {
    pub(crate) fn report(&self) {
        match self {
            Self::Created { commit_outcome, .. } | Self::CreateFailed { commit_outcome, .. } => {
                report_commit_outcome(*commit_outcome);
            }
            Self::SkippedNoCommits => {}
        }
    }
}

fn report_commit_outcome(commit_outcome: CommitOutcome) {
    match commit_outcome {
        CommitOutcome::Created => {
            crate::status_eprintln!("{} Changes committed", style("v").green().bold());
        }
        CommitOutcome::NoChanges => {
            // sakoku-ignore-next-line
            crate::status_eprintln!(
                "{} No new changes to commit; using existing branch commits",
                style("->").cyan()
            );
        }
    }
}

// --- Preflight ---------------------------------------------------------------

/// Verify that the `gh` CLI is available in `PATH`.
///
/// Repo-backed sessions check this before cloning, where the CLI may be needed
/// for repository access. Local worktrees check only after finding commits or
/// changes that make PR processing necessary.
///
/// # Errors
///
/// Returns [`CruiseError::Other`] if `gh` is not found in `PATH` or exits
/// with a non-zero status.
pub fn ensure_gh_available() -> Result<()> {
    let ok = std::process::Command::new("gh")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success());

    if ok {
        Ok(())
    } else {
        Err(CruiseError::Other(
            "gh CLI is not installed. Install it from https://cli.github.com/".to_string(),
        ))
    }
}

// --- PR post-processing ------------------------------------------------------

/// Callback used to persist a session after a pull request is created.
pub type PrCreatedCallback<'a> = dyn Fn(&SessionState) -> Result<()> + Send + Sync + 'a;

/// Callback invoked once a worktree has commits or changes warranting PR work.
pub type PrProcessingCallback<'a> = dyn Fn() -> Result<()> + Send + Sync + 'a;

pub(crate) fn log_after_pr_skipped(
    compiled: &CompiledWorkflow,
    flags: &crate::flags::FlagValues,
    skipped_steps: &[String],
    reason: &str,
) {
    if compiled.after_pr.iter().any(|(name, step)| {
        !skipped_steps.iter().any(|skipped| skipped == name)
            && !crate::flags::is_disabled(step.flag.as_ref(), flags)
    }) {
        let message = format!("after-pr actions skipped: {reason}");
        crate::status_eprintln!("{} {message}", style("!").yellow());
    }
}

fn squash_merge_enabled(compiled: &CompiledWorkflow, flags: &crate::flags::FlagValues) -> bool {
    flags.get("merge").copied().unwrap_or(false)
        && compiled
            .after_pr
            .values()
            .any(|step| step.squash_merge == Some(true))
}

/// Handle PR creation and after-PR steps, persisting the session immediately
/// after a PR is created when `on_pr_created` is provided.
///
/// # Errors
///
/// Returns an error when description generation, pull-request creation, post-PR
/// execution, persistence, or cancellation fails.
#[expect(
    clippy::too_many_arguments,
    reason = "PR flow needs workflow and persistence context"
)]
pub async fn handle_worktree_pr_with_checkpoint(
    ctx: &worktree::WorktreeContext,
    compiled: &CompiledWorkflow,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    session: &mut SessionState,
    rate_limit_retries: usize,
    max_retries: usize,
    skipped_steps: &[String],
    flags: &crate::flags::FlagValues,
    cancel_token: Option<&CancellationToken>,
    option_handler: &dyn OptionHandler,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    on_pr_processing: Option<&PrProcessingCallback<'_>>,
    on_pr_created: Option<&PrCreatedCallback<'_>>,
    instructions: Option<&crate::instruction_inbox::RunInbox>,
    ask_handler: Option<&std::sync::Arc<dyn crate::ask_handler::AskHandler>>,
    checkpoint: Option<AfterPrCheckpoint<'_>>,
    on_checkpoint: &(
         dyn Fn(&crate::engine::NodeCheckpoint<'_>, &crate::graph::ExecutionGraph) -> Result<()>
             + Send
             + Sync
     ),
) -> Result<()> {
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(CruiseError::Interrupted);
    }
    if let Some(target) = session.pr_target.clone() {
        if session.microvm_imported_ref.is_some() {
            return Err(CruiseError::Other(
                "the result of a microVM run cannot update an existing pull request".into(),
            ));
        }
        prepare_review_fix(ctx, &target, session, vars, on_pr_processing)?;
        return run_after_pr_steps_with_checkpoint(
            compiled,
            Some(&session.id),
            vars,
            tracker,
            max_retries,
            rate_limit_retries,
            &ctx.path,
            skipped_steps,
            flags,
            cancel_token,
            option_handler,
            on_step_log,
            instructions,
            ask_handler,
            checkpoint,
            on_checkpoint,
        )
        .await;
    }
    let outcome = publish_worktree_pr(
        ctx,
        compiled,
        vars,
        session,
        rate_limit_retries,
        skipped_steps,
        flags,
        cancel_token,
        on_step_log,
        on_pr_processing,
        on_pr_created,
    )
    .await?;
    if matches!(outcome, PublicationOutcome::Created) {
        if cancel_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(CruiseError::Interrupted);
        }
        run_after_pr_steps_with_checkpoint(
            compiled,
            Some(&session.id),
            vars,
            tracker,
            max_retries,
            rate_limit_retries,
            &ctx.path,
            skipped_steps,
            flags,
            cancel_token,
            option_handler,
            on_step_log,
            instructions,
            ask_handler,
            checkpoint,
            on_checkpoint,
        )
        .await?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "publication requires workflow context and callbacks"
)]
pub(crate) async fn publish_worktree_pr(
    ctx: &worktree::WorktreeContext,
    compiled: &CompiledWorkflow,
    vars: &mut VariableStore,
    session: &mut SessionState,
    rate_limit_retries: usize,
    skipped_steps: &[String],
    flags: &crate::flags::FlagValues,
    cancel_token: Option<&CancellationToken>,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    on_pr_processing: Option<&PrProcessingCallback<'_>>,
    on_pr_created: Option<&PrCreatedCallback<'_>>,
) -> Result<PublicationOutcome> {
    let operation = crate::telemetry::Operation::phase("pull_request");
    let result: Result<PublicationOutcome> = async {
        if cancel_token.is_some_and(CancellationToken::is_cancelled) {
            return Err(CruiseError::Interrupted);
        }
        // A MicroVM run's result is its imported reference. The worktree was only
        // the base of that run and must never be published in its place.
        if session.microvm_imported_ref.is_some() {
            let publication = attempt_imported_pr(
                ctx,
                compiled,
                vars,
                session,
                rate_limit_retries,
                cancel_token,
                on_step_log,
                on_pr_processing,
            )
            .await?;
            return match publication {
                Ok(attempt) => record_pr_attempt(
                    attempt,
                    compiled,
                    vars,
                    session,
                    skipped_steps,
                    flags,
                    on_pr_created,
                ),
                Err(reason) => Ok(skip_publication(
                    session,
                    compiled,
                    flags,
                    skipped_steps,
                    reason,
                )),
            };
        }
        let skipped_reason = session_pr_skip_reason(ctx, compiled, session, cancel_token).await?;
        if let Some(reason) = skipped_reason {
            return Ok(skip_publication(
                session,
                compiled,
                flags,
                skipped_steps,
                reason,
            ));
        }
        prepare_pr_processing(session, on_pr_processing)?;

        let pr_attempt = create_pr_attempt(
            ctx,
            compiled,
            vars,
            session,
            rate_limit_retries,
            cancel_token,
            on_step_log,
        )
        .await?;
        record_pr_attempt(
            pr_attempt,
            compiled,
            vars,
            session,
            skipped_steps,
            flags,
            on_pr_created,
        )
    }
    .with_context(operation.context())
    .await;
    let result = result.map_err(|error| match error {
        CruiseError::Interrupted | CruiseError::PrPublicationFailed(_) => error,
        other => CruiseError::PrPublicationFailed(other.to_string()),
    });
    if matches!(result, Err(CruiseError::PrPublicationFailed(_))) {
        operation.set_error_type("pr_creation_failed");
        operation.finish("error");
    } else {
        operation.finish_result(&result);
    }
    result
}

/// Record a skipped publication and say how it ended.
fn skip_publication(
    session: &mut SessionState,
    compiled: &CompiledWorkflow,
    flags: &crate::flags::FlagValues,
    skipped_steps: &[String],
    reason: crate::session::PrSkippedReason,
) -> PublicationOutcome {
    let outcome = match reason {
        crate::session::PrSkippedReason::Disabled => PublicationOutcome::DisabledByConfig,
        crate::session::PrSkippedReason::NoCommits => PublicationOutcome::SkippedNoCommits,
    };
    mark_pr_skipped(session, compiled, flags, skipped_steps, reason);
    outcome
}

/// Report an attempt and save the pull request it created.
fn record_pr_attempt(
    pr_attempt: PrAttemptOutcome,
    compiled: &CompiledWorkflow,
    vars: &mut VariableStore,
    session: &mut SessionState,
    skipped_steps: &[String],
    flags: &crate::flags::FlagValues,
    on_pr_created: Option<&PrCreatedCallback<'_>>,
) -> Result<PublicationOutcome> {
    pr_attempt.report();
    match pr_attempt {
        PrAttemptOutcome::Created { url, .. } => {
            crate::status_eprintln!("{} PR created: {}", style("v").green().bold(), url);
            record_created_pr(session, vars, url.clone());
            if let Some(persist) = on_pr_created {
                persist(session).map_err(|e| match e {
                    CruiseError::Interrupted => CruiseError::Interrupted,
                    other => CruiseError::Other(format!(
                        "PR created at {url} but saving the session failed: {other}"
                    )),
                })?;
            }
            Ok(PublicationOutcome::Created)
        }
        PrAttemptOutcome::SkippedNoCommits => Ok(skip_publication(
            session,
            compiled,
            flags,
            skipped_steps,
            crate::session::PrSkippedReason::NoCommits,
        )),
        PrAttemptOutcome::CreateFailed { error, .. } => Err(CruiseError::Other(error)),
    }
}

/// Publish the session's imported `MicroVM` result, or say why there is nothing
/// to publish.
#[cfg(all(unix, feature = "microvm-experimental"))]
#[expect(
    clippy::too_many_arguments,
    reason = "publication requires workflow context and callbacks"
)]
async fn attempt_imported_pr(
    ctx: &worktree::WorktreeContext,
    compiled: &CompiledWorkflow,
    vars: &VariableStore,
    session: &SessionState,
    rate_limit_retries: usize,
    cancel_token: Option<&CancellationToken>,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    on_pr_processing: Option<&PrProcessingCallback<'_>>,
) -> Result<std::result::Result<PrAttemptOutcome, crate::session::PrSkippedReason>> {
    use crate::session::PrSkippedReason;
    if !compiled.create_pr {
        return Ok(Err(PrSkippedReason::Disabled));
    }
    if !compiled.after_pr.is_empty() {
        return Err(CruiseError::Other(
            "after-pr steps would run on this host with the result of a microVM run; remove them to create the pull request".into(),
        ));
    }
    let Some(reference) = session.microvm_imported_ref.as_deref() else {
        return Err(CruiseError::Other(
            "the session has no imported microVM result".into(),
        ));
    };
    let result = imported::ImportedResult::load(&ctx.path, session, reference)?;
    if result.is_empty() {
        return Ok(Err(PrSkippedReason::NoCommits));
    }
    result.ensure_no_workflow_changes()?;
    prepare_pr_processing(session, on_pr_processing)?;
    result
        .create_pr_attempt(&imported::Publication {
            ctx,
            compiled,
            vars,
            session,
            rate_limit_retries,
            cancel_token,
            on_step_log,
        })
        .await
        .map(Ok)
}

#[cfg(not(all(unix, feature = "microvm-experimental")))]
#[expect(
    clippy::too_many_arguments,
    clippy::unused_async,
    reason = "same signature as the build that can publish such a result"
)]
async fn attempt_imported_pr(
    _ctx: &worktree::WorktreeContext,
    _compiled: &CompiledWorkflow,
    _vars: &VariableStore,
    _session: &SessionState,
    _rate_limit_retries: usize,
    _cancel_token: Option<&CancellationToken>,
    _on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    _on_pr_processing: Option<&PrProcessingCallback<'_>>,
) -> Result<std::result::Result<PrAttemptOutcome, crate::session::PrSkippedReason>> {
    Err(CruiseError::Other(
        "this session's result was imported by a microVM run, which this build of cruise cannot publish".into(),
    ))
}

fn prepare_review_fix(
    ctx: &worktree::WorktreeContext,
    target: &crate::pr_review_fix::PrTarget,
    session: &mut SessionState,
    vars: &mut VariableStore,
    on_pr_processing: Option<&PrProcessingCallback<'_>>,
) -> Result<()> {
    crate::pr_review_fix::validate_origin(target, &ctx.path)?;
    crate::forge::ensure_forge_available(crate::forge::ForgeKind::GitHub)?;
    if let Some(on_pr_processing) = on_pr_processing {
        on_pr_processing()?;
    }
    vars.set_named_value(PR_NUMBER_VAR, target.number.to_string());
    vars.set_named_value(PR_URL_VAR, target.url.clone());
    session.pr_url = Some(target.url.clone());
    session.pr_skipped_reason = None;
    Ok(())
}

fn prepare_pr_processing(
    session: &SessionState,
    on_pr_processing: Option<&PrProcessingCallback<'_>>,
) -> Result<()> {
    // Local worktrees defer forge checks until PR processing is needed.
    if session.repo.is_none() {
        crate::forge::ensure_forge_available(crate::forge::session_forge(session))?;
    }
    if let Some(on_pr_processing) = on_pr_processing {
        on_pr_processing()?;
    }
    Ok(())
}

async fn session_pr_skip_reason(
    ctx: &worktree::WorktreeContext,
    compiled: &CompiledWorkflow,
    session: &mut SessionState,
    cancel_token: Option<&CancellationToken>,
) -> Result<Option<crate::session::PrSkippedReason>> {
    if compiled.create_pr {
        session.pr_skipped_reason = None;
        pr_creation_skip_reason(
            ctx,
            session.worktree_base_ref.as_deref(),
            session.worktree_base_branch.as_deref(),
            cancel_token,
        )
        .await
    } else {
        Ok(Some(crate::session::PrSkippedReason::Disabled))
    }
}

fn record_created_pr(session: &mut SessionState, vars: &mut VariableStore, url: String) {
    if let Some(number) = extract_last_path_segment(&url) {
        vars.set_named_value(PR_NUMBER_VAR, number);
    }
    vars.set_named_value(PR_URL_VAR, url.clone());
    session.pr_url = Some(url);
    session.pr_skipped_reason = None;
}

async fn pr_creation_skip_reason(
    ctx: &worktree::WorktreeContext,
    base_ref: Option<&str>,
    base_branch: Option<&str>,
    cancel_token: Option<&CancellationToken>,
) -> Result<Option<crate::session::PrSkippedReason>> {
    if branch_commit_count_with_ref(ctx, base_ref, base_branch, cancel_token).await? == 0
        && !worktree_has_changes(ctx, cancel_token).await?
    {
        Ok(Some(crate::session::PrSkippedReason::NoCommits))
    } else {
        Ok(None)
    }
}

fn mark_pr_skipped(
    session: &mut SessionState,
    compiled: &CompiledWorkflow,
    flags: &crate::flags::FlagValues,
    skipped_steps: &[String],
    reason: crate::session::PrSkippedReason,
) {
    let message = match &reason {
        crate::session::PrSkippedReason::Disabled => "pull-request creation is disabled",
        crate::session::PrSkippedReason::NoCommits => {
            "the worktree has no commits or changes to open a pull request"
        }
    };
    session.pr_skipped_reason = Some(reason);
    log_after_pr_skipped(compiled, flags, skipped_steps, message);
}

async fn create_pr_attempt(
    ctx: &worktree::WorktreeContext,
    compiled: &CompiledWorkflow,
    vars: &mut VariableStore,
    session: &SessionState,
    rate_limit_retries: usize,
    cancel_token: Option<&CancellationToken>,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
) -> Result<PrAttemptOutcome> {
    let mut evidence =
        crate::quint_workflow::publication_evidence(session, vars.artifacts_root(), &ctx.path)?;
    if let Some(root) = vars.artifacts_root()
        && let Some(journeys) = crate::feature_evidence::publication(
            root,
            &ctx.path,
            &session.id,
            crate::forge::session_forge(session),
        )?
    {
        let mut section = evidence.unwrap_or_else(|| "## Implementation evidence\n".to_owned());
        section.push('\n');
        section.push_str(&journeys);
        evidence = Some(section);
    }
    let (pr_title, pr_body) = generate_pr_description(
        &ctx.path,
        Some(&session.id),
        compiled,
        vars,
        rate_limit_retries,
        cancel_token,
        on_step_log,
    )
    .await?;
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(CruiseError::Interrupted);
    }
    let texts =
        crate::pr_template::render_pr_texts(compiled, session, &ctx.branch, &pr_title, &pr_body)?;
    let mut body = texts.body;
    let mut title = texts.title;
    if let Some(evidence) = &evidence {
        body.push_str("\n\n");
        body.push_str(evidence);
        if title.trim().is_empty() {
            title = session
                .input_or_title()
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(80)
                .collect();
            if title.is_empty() {
                title = "Implement approved Quint model".into();
            }
        }
    }
    let pr_body = crate::issue_input::with_closing_reference(&body, session.issue_number);
    // Without an issue, GitHub's fill path historically ignores the generated body.
    let pr_body = if session.issue_number.is_none()
        && crate::forge::session_forge(session) == crate::forge::ForgeKind::GitHub
        && title.trim().is_empty()
        && compiled.pr_body_template.is_none()
    {
        ""
    } else {
        &pr_body
    };
    attempt_pr_creation_with_ref(
        ctx,
        crate::forge::session_forge(session),
        session.input_or_title(),
        (&title, pr_body),
        || crate::pr_template::render_commit_message(compiled, session, &ctx.branch, &pr_title),
        (
            session.worktree_base_ref.as_deref(),
            session.worktree_base_branch.as_deref(),
        ),
        cancel_token,
    )
    .await
}

/// Generate a PR title and body, propagating prompt and execution failures.
async fn generate_pr_description(
    worktree_path: &Path,
    usage_session_id: Option<&str>,
    compiled: &CompiledWorkflow,
    vars: &mut VariableStore,
    rate_limit_retries: usize,
    cancel_token: Option<&CancellationToken>,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
) -> Result<(String, String)> {
    let pr_prompt = build_pr_prompt(vars, compiled)?;
    let executor = crate::executor::Executor::new(compiled.sdk.as_deref(), &compiled.command);
    let model = compiled.model.as_ref();
    let spinner = crate::spinner::Spinner::start("Generating PR description...");
    let env = std::collections::HashMap::new();
    let mut access = crate::backend::jcode::SandboxAccess {
        read_only: true,
        ..Default::default()
    };
    if cfg!(all(target_os = "linux", feature = "jcode-bubblewrap")) {
        access.inputs.extend(
            vars.named_file(crate::session::PLAN_VAR)
                .filter(|path| path.is_file())
                .map(Path::to_path_buf),
        );
    }
    let result = generate_pr_metadata_via_executor(
        &executor,
        usage_session_id,
        worktree_path,
        &pr_prompt,
        model,
        rate_limit_retries,
        &env,
        &compiled.mcp_servers,
        &spinner,
        cancel_token,
        on_step_log,
        access,
    )
    .await;
    drop(spinner);
    result
}

/// Run one PR-metadata prompt. Each SDK attempt receives the `submit_pr_metadata`
/// tool; each command attempt receives the plain prompt and its stdout is parsed.
#[expect(
    clippy::too_many_arguments,
    reason = "PR metadata execution needs the executor, worktree, prompt, retry, environment, MCP servers, spinner, and cancellation state"
)]
async fn generate_pr_metadata_via_executor(
    executor: &crate::executor::Executor,
    usage_session_id: Option<&str>,
    worktree_path: &Path,
    pr_prompt: &str,
    model: Option<&crate::config::ModelSpec>,
    rate_limit_retries: usize,
    env: &std::collections::HashMap<String, String>,
    mcp_servers: &crate::config::McpServers,
    spinner: &crate::spinner::Spinner,
    cancel_token: Option<&CancellationToken>,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    access: crate::backend::jcode::SandboxAccess,
) -> Result<(String, String)> {
    use std::sync::{Arc, Mutex};

    let store = Arc::new(Mutex::new(None::<crate::sdk_tools::PrMetadata>));
    let tool = crate::sdk_tools::submit_pr_metadata_tool(Arc::clone(&store));
    let sdk_prompt = format!(
        "{pr_prompt}\n\n\
         Call the submit_pr_metadata tool with the title and body."
    );
    let (outcome, command_final) = {
        let on_notice = |msg: &str| {
            spinner.suspend(|| crate::status_eprintln!("{msg}"));
            if let Some(cb) = on_step_log {
                cb("info", msg);
            }
        };
        executor
            .run_with_command_prompt(
                crate::executor::PromptRun {
                    usage: Some(crate::usage::UsageScope {
                        session_id: usage_session_id,
                        step: None,
                        purpose: crate::usage::UsagePurpose::PrMetadata,
                    }),
                    prompt: &sdk_prompt,
                    model,
                    subagent_model: None,
                    max_retries: rate_limit_retries,
                    env,
                    mcp_servers,
                    on_notice: Some(&on_notice),
                    cancel_token,
                    working_dir: Some(worktree_path),
                    stream: None,
                    tools: vec![tool],
                    on_session_id: None,
                    resume: None,
                    computer_use: false,
                    permission: crate::config::PermissionMode::Full,
                    strict_resume: false,
                    tool_policy: crate::tool_policy::ToolPolicy::default(),
                },
                access,
                pr_prompt,
            )
            .await?
    };
    if command_final {
        let output = outcome.result.output;
        let (pr_title, pr_body) = parse_pr_metadata(&output);
        if pr_title.is_empty() && !output.trim().is_empty() {
            let truncated: String = output.chars().take(500).collect();
            crate::status_eprintln!(
                "{} Failed to parse PR metadata from LLM output (first 500 chars):\n{}",
                style("!").yellow(),
                truncated
            );
        }
        return Ok((pr_title, pr_body));
    }
    if let Ok(mut guard) = store.lock()
        && let Some(meta) = guard.take()
    {
        Ok((meta.title, meta.body))
    } else {
        crate::status_eprintln!("warning: SDK agent did not call submit_pr_metadata tool");
        Ok((String::new(), String::new()))
    }
}

/// Saved position used to resume the after-PR graph.
#[derive(Clone, Copy)]
pub struct AfterPrResume<'a> {
    /// Path to the persisted graph checkpoint.
    pub path: &'a Path,
    /// Saved step name or node ID, depending on `is_node_id`.
    pub saved_step: Option<&'a str>,
    /// Whether `saved_step` is a graph node ID instead of a step name.
    pub is_node_id: bool,
}

/// Session identity and optional saved position for after-PR execution.
#[derive(Clone, Copy)]
pub struct AfterPrCheckpoint<'a> {
    /// Execution ID the checkpoint must match.
    pub execution_id: Option<&'a str>,
    /// Graph path and saved position to restore, when resuming.
    pub resume: Option<AfterPrResume<'a>>,
}

const FINISH_CONFLICT_COMMIT_COMMAND: &str = "{cruise.bin} internal finish-conflict-commit";
const SYNC_BASE_COMMAND: &str = "{cruise.bin} internal sync-base";

fn runs_command(step: &crate::config::StepConfig, command: &str) -> bool {
    match &step.command {
        Some(crate::config::StringOrVec::Single(line)) => line.contains(command),
        Some(crate::config::StringOrVec::Multiple(lines)) => {
            lines.iter().any(|line| line.contains(command))
        }
        None => false,
    }
}

/// Name the base-sync step to resume from when a saved conflict commit can no longer run.
///
/// A failed host conflict commit stays bound to its recorded `MERGE_HEAD`; once that
/// merge is aborted, resuming the commit always fails. When the checkout is provably
/// clean at the recorded pre-merge HEAD, resume restarts at the single after-PR step
/// that runs `internal sync-base`, which replaces the stale record itself.
fn aborted_conflict_rewind(
    after_compiled: &CompiledWorkflow,
    dag: &crate::graph::ExecutionGraph,
    resume: &AfterPrResume<'_>,
    vars: &VariableStore,
    working_dir: &Path,
) -> Result<Option<String>> {
    let saved_name = if resume.is_node_id {
        resume
            .saved_step
            .and_then(|id| dag.nodes.get(id))
            .map(|node| node.step_name.as_str())
    } else {
        resume.saved_step
    };
    let Some(saved) = saved_name.and_then(|name| after_compiled.steps.get(name)) else {
        return Ok(None);
    };
    if !runs_command(saved, FINISH_CONFLICT_COMMIT_COMMAND) {
        return Ok(None);
    }
    let mut sync_steps = after_compiled
        .steps
        .iter()
        .filter(|(_, step)| runs_command(step, SYNC_BASE_COMMAND));
    let (Some((sync_step, _)), None) = (sync_steps.next(), sync_steps.next()) else {
        return Ok(None);
    };
    let Some(plan) = saved.env.get("CRUISE_SYNC_PLAN") else {
        return Ok(None);
    };
    let plan = std::path::PathBuf::from(vars.resolve(plan)?);
    if !crate::host_sync::is_aborted_conflict(&plan, working_dir)? {
        return Ok(None);
    }
    Ok(Some(sync_step.clone()))
}

/// Restore the after-PR checkpoint at its saved node, or at base sync after an aborted merge.
fn resume_after_pr_graph(
    dag: &mut crate::graph::ExecutionGraph,
    after_compiled: &CompiledWorkflow,
    resume: &AfterPrResume<'_>,
    execution_id: Option<&str>,
    vars: &VariableStore,
    working_dir: &Path,
) -> Result<String> {
    let rewind = aborted_conflict_rewind(after_compiled, dag, resume, vars, working_dir)?;
    let (saved_step, is_node_id) = match rewind.as_deref() {
        Some(sync_step) => (Some(sync_step), false),
        None => (resume.saved_step, resume.is_node_id),
    };
    let start = crate::graph::persistence::prepare_resume(
        dag,
        resume.path,
        true,
        saved_step,
        is_node_id,
        execution_id,
    )?;
    if let Some(sync_step) = rewind {
        crate::status_eprintln!(
            "the recorded base-sync merge is no longer active; resuming after-PR from {sync_step}"
        );
    }
    Ok(start)
}

#[expect(clippy::too_many_arguments, reason = "mirrors the PR flow parameters")]
#[cfg(test)]
pub(crate) async fn run_after_pr_steps(
    compiled: &CompiledWorkflow,
    usage_session_id: Option<&str>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    max_retries: usize,
    rate_limit_retries: usize,
    working_dir: &std::path::Path,
    skipped_steps: &[String],
    flags: &crate::flags::FlagValues,
    cancel_token: Option<&CancellationToken>,
    option_handler: &dyn OptionHandler,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    instructions: Option<&crate::instruction_inbox::RunInbox>,
) -> Result<()> {
    run_after_pr_steps_with_checkpoint(
        compiled,
        usage_session_id,
        vars,
        tracker,
        max_retries,
        rate_limit_retries,
        working_dir,
        skipped_steps,
        flags,
        cancel_token,
        option_handler,
        on_step_log,
        instructions,
        None,
        None,
        &|_, _| Ok(()),
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the PR flow parameters and checkpoint context"
)]
pub(crate) async fn run_after_pr_steps_with_checkpoint(
    compiled: &CompiledWorkflow,
    usage_session_id: Option<&str>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    max_retries: usize,
    rate_limit_retries: usize,
    working_dir: &std::path::Path,
    skipped_steps: &[String],
    flags: &crate::flags::FlagValues,
    cancel_token: Option<&CancellationToken>,
    option_handler: &dyn OptionHandler,
    on_step_log: Option<&crate::step::command::StepLogCallback<'_>>,
    instructions: Option<&crate::instruction_inbox::RunInbox>,
    ask_handler: Option<&std::sync::Arc<dyn crate::ask_handler::AskHandler>>,
    checkpoint: Option<AfterPrCheckpoint<'_>>,
    on_checkpoint: &(
         dyn Fn(&crate::engine::NodeCheckpoint<'_>, &crate::graph::ExecutionGraph) -> Result<()>
             + Send
             + Sync
     ),
) -> Result<()> {
    if compiled.after_pr.is_empty() {
        if checkpoint.is_some_and(|cp| cp.resume.is_some()) {
            return Err(CruiseError::Other(
                "cannot resume an empty after-pr workflow".into(),
            ));
        }
        return Ok(());
    }
    let critical_merge_enabled = squash_merge_enabled(compiled, flags);
    let after_compiled = compiled.to_after_pr_compiled();
    let mut dag = crate::graph::build_graph(&after_compiled, max_retries)?;
    let start = if let Some(cp) = checkpoint {
        if let Some(resume) = cp.resume {
            if !resume.path.is_file() {
                return Err(CruiseError::Other(
                    "missing after-pr execution checkpoint; explicitly restart the session".into(),
                ));
            }
            let saved = crate::graph::persistence::load_graph(resume.path).map_err(|error| {
                CruiseError::Other(format!("failed to load after-pr checkpoint: {error}"))
            })?;
            if cp.execution_id.is_none() || saved.state.execution_id.as_deref() != cp.execution_id {
                return Err(CruiseError::Other(
                    "after-pr checkpoint has no matching execution identity; explicitly restart the session".into(),
                ));
            }
            resume_after_pr_graph(
                &mut dag,
                &after_compiled,
                &resume,
                cp.execution_id,
                vars,
                working_dir,
            )?
        } else {
            dag.state.execution_id = cp.execution_id.map(str::to_owned);
            dag.start.clone()
        }
    } else {
        dag.start.clone()
    };
    crate::graph::validation::validate_execution_graph(
        &dag,
        &after_compiled,
        &start,
        &crate::flags::preflight_skips(compiled, flags, skipped_steps),
        "after-pr",
    )?;
    let ctx = ExecutionContext {
        instructions,
        usage_session_id,
        compiled: &after_compiled,
        max_retries,
        rate_limit_retries,
        on_step_start: &|_| Ok(()),
        cancel_token,
        option_handler,
        ask_handler,
        config_reloader: None,
        working_dir: Some(working_dir),
        skipped_steps,
        flags,
        on_step_log,
    };
    let checkpoint_failed = std::sync::atomic::AtomicBool::new(false);
    let persist = |cp: &crate::engine::NodeCheckpoint<'_>, graph: &crate::graph::ExecutionGraph| {
        let result = on_checkpoint(cp, graph);
        if result.is_err() {
            checkpoint_failed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        result
    };
    match execute_steps_with_graph(&ctx, vars, tracker, &mut dag, &persist).await {
        Err(e) if checkpoint_failed.load(std::sync::atomic::Ordering::Relaxed) => Err(e),
        Err(CruiseError::Interrupted) => Err(CruiseError::Interrupted),
        Err(e @ CruiseError::InvalidStepConfig(_))
            if dag
                .state
                .current
                .as_deref()
                .and_then(|id| dag.nodes.get(id))
                .and_then(|node| after_compiled.steps.get(&node.step_name))
                .is_some_and(|step| step.require_bubblewrap) =>
        {
            Err(e)
        }
        Err(
            e @ (CruiseError::MissingJcodeModel(_)
            | CruiseError::GitHubReviewFailed { .. }
            | CruiseError::RequiredCommandFailed { .. }),
        ) => Err(e),
        Err(e) if critical_merge_enabled || e.prompt_replay_blocked() => Err(e),
        Ok(_) | Err(CruiseError::StepPaused) => Ok(()),
        Err(e) => {
            crate::status_eprintln!("warning: after-pr steps failed: {e}");
            Ok(())
        }
    }
}

/// Test entry point mirroring the after-pr phase of `run_pr_flow`.
#[cfg(test)]
pub(crate) async fn run_after_pr_steps_for_test(
    compiled: &CompiledWorkflow,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    working_dir: &Path,
    option_handler: &dyn OptionHandler,
) -> Result<()> {
    run_after_pr_steps(
        compiled,
        None,
        vars,
        tracker,
        10,
        0,
        working_dir,
        &[],
        &crate::flags::NO_FLAGS,
        None,
        option_handler,
        None,
        None,
    )
    .await
}

pub(crate) fn build_pr_prompt(
    vars: &mut VariableStore,
    compiled: &CompiledWorkflow,
) -> Result<String> {
    crate::prompt_render::render_pr_template(CREATE_PR_PROMPT_TEMPLATE, vars, &compiled.pr_language)
}

#[cfg(test)]
pub(crate) async fn attempt_pr_creation(
    ctx: &worktree::WorktreeContext,
    forge: crate::forge::ForgeKind,
    message: &str,
    pr_text: (&str, &str),
    commit_message_override: Option<&str>,
    base_branch: Option<&str>,
    cancel_token: Option<&CancellationToken>,
) -> Result<PrAttemptOutcome> {
    attempt_pr_creation_with_ref(
        ctx,
        forge,
        message,
        pr_text,
        || Ok(commit_message_override.map(str::to_owned)),
        (None, base_branch),
        cancel_token,
    )
    .await
}

async fn attempt_pr_creation_with_ref(
    ctx: &worktree::WorktreeContext,
    forge: crate::forge::ForgeKind,
    message: &str,
    pr_text: (&str, &str),
    commit_message_builder: impl FnOnce() -> Result<Option<String>>,
    base: (Option<&str>, Option<&str>),
    cancel_token: Option<&CancellationToken>,
) -> Result<PrAttemptOutcome> {
    let (title, body) = pr_text;
    let (base_ref, base_branch) = base;
    let trimmed_title = title.trim();
    let commit_outcome = commit_changes(
        &ctx.path,
        || {
            let rendered_message = commit_message_builder()?;
            let fallback_message = if trimmed_title.is_empty() {
                message
            } else {
                trimmed_title
            };
            let message = rendered_message.as_deref().unwrap_or(fallback_message);
            Ok(commit_message_with_coauthor(message))
        },
        cancel_token,
    )
    .await?;
    if branch_commit_count_with_ref(ctx, base_ref, base_branch, cancel_token).await? == 0 {
        return Ok(PrAttemptOutcome::SkippedNoCommits);
    }
    push_branch(&ctx.path, &ctx.branch, cancel_token).await?;
    match create_pr(
        forge,
        &ctx.path,
        &ctx.branch,
        trimmed_title,
        body,
        base_branch,
        cancel_token,
    )
    .await
    {
        Ok(url) => Ok(PrAttemptOutcome::Created {
            url,
            commit_outcome,
        }),
        Err(CruiseError::Interrupted) => Err(CruiseError::Interrupted),
        Err(e) => Ok(PrAttemptOutcome::CreateFailed {
            error: e.to_string(),
            commit_outcome,
        }),
    }
}

pub(crate) fn commit_message_with_coauthor(message: &str) -> String {
    let Some(coauthor) = commit_coauthor_from_env() else {
        return message.to_string();
    };

    format!(
        "{message}\n\nCo-authored-by: {} <{}>",
        coauthor.name, coauthor.email
    )
}

fn commit_coauthor_from_env() -> Option<CommitCoauthor> {
    let name = std::env::var(COMMIT_COAUTHOR_NAME_ENV).ok()?;
    let email = std::env::var(COMMIT_COAUTHOR_EMAIL_ENV).ok()?;
    let name = name.trim();
    let email = email.trim();

    if !is_valid_commit_coauthor_name(name) || !is_valid_commit_coauthor_email(email) {
        return None;
    }

    Some(CommitCoauthor {
        name: name.to_string(),
        email: email.to_string(),
    })
}

fn is_valid_commit_coauthor_name(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\n')
        && !name.contains('\r')
        && !name.contains('<')
        && !name.contains('>')
}

fn is_valid_commit_coauthor_email(email: &str) -> bool {
    !email.is_empty()
        && email.contains('@')
        && !email.chars().any(char::is_whitespace)
        && !email.contains('<')
        && !email.contains('>')
}

#[cfg(test)]
async fn branch_commit_count(
    ctx: &worktree::WorktreeContext,
    base_branch: Option<&str>,
    cancel_token: Option<&CancellationToken>,
) -> Result<usize> {
    branch_commit_count_with_ref(ctx, None, base_branch, cancel_token).await
}

async fn branch_commit_count_with_ref(
    ctx: &worktree::WorktreeContext,
    base_ref: Option<&str>,
    base_branch: Option<&str>,
    cancel_token: Option<&CancellationToken>,
) -> Result<usize> {
    let base_head = if let Some(base_ref) = base_ref {
        git_stdout(
            &ctx.path,
            &["rev-parse", "--verify", base_ref],
            "git rev-parse base failed",
            cancel_token,
        )
        .await?
    } else if let Some(base) = base_branch {
        let local = format!("refs/heads/{base}");
        let remote = format!("refs/remotes/origin/{base}");
        // A successful auto-fetch starts the worktree from the remote-tracking ref,
        // even when a stale local branch exists.
        match git_stdout(
            &ctx.path,
            &["rev-parse", "--verify", &remote],
            "git rev-parse base failed",
            cancel_token,
        )
        .await
        {
            Ok(head) => head,
            Err(CruiseError::Interrupted) => return Err(CruiseError::Interrupted),
            Err(_) => {
                git_stdout(
                    &ctx.path,
                    &["rev-parse", "--verify", &local],
                    "git rev-parse base failed",
                    cancel_token,
                )
                .await?
            }
        }
    } else {
        git_stdout(
            &ctx.original_dir,
            &["rev-parse", "HEAD"],
            "git rev-parse HEAD failed",
            cancel_token,
        )
        .await?
    };
    let merge_base = git_stdout(
        &ctx.path,
        &["merge-base", "HEAD", &base_head],
        "git merge-base failed",
        cancel_token,
    )
    .await?;
    let range = format!("{merge_base}..HEAD");
    let count = git_stdout(
        &ctx.path,
        &["rev-list", "--count", &range],
        "git rev-list --count failed",
        cancel_token,
    )
    .await?;
    count.parse::<usize>().map_err(|e| {
        CruiseError::Other(format!(
            "failed to parse branch commit count from `{count}`: {e}"
        ))
    })
}
async fn worktree_has_changes(
    ctx: &worktree::WorktreeContext,
    cancel_token: Option<&CancellationToken>,
) -> Result<bool> {
    let output = crate::step::command::run_process_output_cancelled(
        "git",
        &["status", "--porcelain", "--untracked-files=all"],
        Some(&ctx.path),
        cancel_token,
    )
    .await?;
    if !output.status.success() {
        return Err(CruiseError::Other(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(!output.stdout.is_empty())
}

async fn git_stdout(
    current_dir: &Path,
    args: &[&str],
    context: &str,
    cancel_token: Option<&CancellationToken>,
) -> Result<String> {
    let output = crate::step::command::run_process_output_cancelled(
        "git",
        args,
        Some(current_dir),
        cancel_token,
    )
    .await
    .map_err(|error| match error {
        CruiseError::Interrupted => error,
        _ => CruiseError::Other(format!("{context}: {error}")),
    })?;
    if !output.status.success() {
        return Err(CruiseError::Other(format!(
            "{context}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if stdout.is_empty() {
        Err(CruiseError::Other(format!(
            "{context}: command produced no stdout"
        )))
    } else {
        Ok(stdout)
    }
}

/// Stage all changes and commit them.
pub(crate) async fn commit_changes(
    worktree_path: &Path,
    build_message: impl FnOnce() -> Result<String>,
    cancel_token: Option<&CancellationToken>,
) -> Result<CommitOutcome> {
    let add = crate::step::command::run_process_output_cancelled(
        "git",
        &["add", "-A"],
        Some(worktree_path),
        cancel_token,
    )
    .await?;
    if !add.status.success() {
        return Err(CruiseError::Other(format!(
            "git add -A failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        )));
    }
    let diff = crate::step::command::run_process_output_cancelled(
        "git",
        &["diff", "--cached", "--quiet"],
        Some(worktree_path),
        cancel_token,
    )
    .await?;
    if diff.status.success() {
        return Ok(CommitOutcome::NoChanges);
    }
    let message = build_message()?;
    let commit = crate::step::command::run_process_output_cancelled(
        "git",
        &["commit", "-m", message.as_str()],
        Some(worktree_path),
        cancel_token,
    )
    .await?;
    if !commit.status.success() {
        return Err(CruiseError::Other(format!(
            "git commit failed: {}",
            String::from_utf8_lossy(&commit.stderr).trim()
        )));
    }
    Ok(CommitOutcome::Created)
}

async fn push_branch(
    worktree_path: &Path,
    branch: &str,
    cancel_token: Option<&CancellationToken>,
) -> Result<()> {
    let output = crate::step::command::run_process_output_cancelled_with_env(
        "git",
        &["push", "-u", "origin", branch],
        Some(worktree_path),
        cancel_token,
        PUBLICATION_ENV,
    )
    .await?;
    if !output.status.success() {
        return Err(CruiseError::Other(format!(
            "git push failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// Create a draft PR using `gh pr create --draft`. Uses `--title`/`--body` if provided, otherwise
/// `--fill`. Falls back to `gh pr view` if a PR already exists.
async fn create_pr(
    forge: crate::forge::ForgeKind,
    worktree_path: &Path,
    branch: &str,
    title: &str,
    body: &str,
    base_branch: Option<&str>,
    cancel_token: Option<&CancellationToken>,
) -> Result<String> {
    if forge == crate::forge::ForgeKind::GitLab {
        return create_mr(
            worktree_path,
            branch,
            title,
            body,
            base_branch,
            cancel_token,
        )
        .await;
    }
    let gh_args = pr_create_args(branch, title, body, base_branch);
    let gh_args: Vec<&str> = gh_args.iter().map(String::as_str).collect();
    let output = crate::step::command::run_process_output_cancelled_with_env(
        "gh",
        &gh_args,
        Some(worktree_path),
        cancel_token,
        PUBLICATION_ENV,
    )
    .await?;
    if output.status.success()
        && let Some(url) = gh_output_line(&output.stdout)
    {
        return Ok(url);
    }
    let fallback = crate::step::command::run_process_output_cancelled_with_env(
        "gh",
        &[
            "pr",
            "view",
            branch,
            "--json",
            "url,state",
            "--jq",
            ".url + \" \" + .state",
        ],
        Some(worktree_path),
        cancel_token,
        PUBLICATION_ENV,
    )
    .await?;
    if fallback.status.success()
        && let Some(line) = gh_output_line(&fallback.stdout)
    {
        let mut fields = line.split_whitespace();
        if let (Some(url), Some(state), None) = (fields.next(), fields.next(), fields.next()) {
            if state == "OPEN" {
                return Ok(url.to_string());
            }
            return Err(CruiseError::Other(format!(
                "existing pull request for branch {branch} is {state}"
            )));
        }
        return Err(CruiseError::Other(format!(
            "gh pr view returned an invalid URL or state for branch {branch}"
        )));
    }
    let create_stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let view_stderr = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
    Err(CruiseError::Other(format!(
        "gh pr create failed: {create_stderr}; gh pr view also failed: {view_stderr}"
    )))
}

fn pr_create_args(branch: &str, title: &str, body: &str, base: Option<&str>) -> Vec<String> {
    let mut gh_args = vec!["pr", "create", "--head", branch, "--draft"];
    if title.is_empty() {
        gh_args.push("--fill");
        let has_reference = body.lines().any(|line| {
            line.split_whitespace()
                .nth(1)
                .and_then(|word| word.strip_prefix('#'))
                .and_then(|number| number.parse::<u64>().ok())
                .is_some_and(|number| crate::issue_input::has_closing_reference(line, number))
        });
        if has_reference {
            gh_args.extend(["--body", body]);
        }
    } else {
        gh_args.extend(["--title", title, "--body", body]);
    }
    if let Some(base) = base {
        gh_args.extend(["--base", base]);
    }
    gh_args.into_iter().map(str::to_owned).collect()
}

/// Create a draft GitLab MR using `glab mr create --draft`. Falls back to `glab mr view`
/// if a merge request already exists for the branch.
async fn create_mr(
    worktree_path: &Path,
    branch: &str,
    title: &str,
    body: &str,
    base_branch: Option<&str>,
    cancel_token: Option<&CancellationToken>,
) -> Result<String> {
    let args = mr_create_args(branch, title, body, base_branch);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = crate::step::command::run_process_output_cancelled_with_env(
        "glab",
        &args,
        Some(worktree_path),
        cancel_token,
        PUBLICATION_ENV,
    )
    .await?;
    if output.status.success()
        && let Some(url) = extract_mr_url(&output.stdout)
    {
        return Ok(url);
    }
    let fallback = crate::step::command::run_process_output_cancelled_with_env(
        "glab",
        &["mr", "view", branch, "--output", "json", "--jq", ".web_url"],
        Some(worktree_path),
        cancel_token,
        PUBLICATION_ENV,
    )
    .await?;
    if fallback.status.success()
        && let Some(url) = gh_output_line(&fallback.stdout)
    {
        return Ok(url);
    }
    let create_stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let view_stderr = String::from_utf8_lossy(&fallback.stderr).trim().to_string();
    Err(CruiseError::Other(format!(
        "glab mr create failed: {create_stderr}; glab mr view also failed: {view_stderr}"
    )))
}

fn mr_create_args(branch: &str, title: &str, body: &str, base: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "mr",
        "create",
        "--source-branch",
        branch,
        "--draft",
        "--yes",
    ];
    if title.is_empty() {
        args.push("--fill");
    } else {
        args.extend(["--title", title, "--description", body]);
    }
    if let Some(base) = base {
        args.extend(["--target-branch", base]);
    }
    args.into_iter().map(str::to_owned).collect()
}

/// Find the merge request URL in `glab mr create` stdout (falls back to the last line).
fn extract_mr_url(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines()
        .map(str::trim)
        .find(|l| l.starts_with("http") && l.contains("/merge_requests/"))
        .map(ToString::to_string)
        .or_else(|| gh_output_line(bytes).and_then(|l| l.lines().last().map(str::to_string)))
}

/// Trim and return a non-empty line from `gh` stdout bytes, or `None`.
pub(crate) fn gh_output_line(bytes: &[u8]) -> Option<String> {
    let cow = String::from_utf8_lossy(bytes);
    let trimmed = cow.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Extracts the last path segment from a URL, stripping any query string or fragment.
/// Returns `None` if the URL has no non-empty trailing path segment.
pub(crate) fn extract_last_path_segment(url: &str) -> Option<String> {
    url.rsplit('/')
        .next()
        .map(|s| s.split_once(['?', '#']).map_or(s, |(prefix, _)| prefix))
        .filter(|s| !s.is_empty())
        .map(std::string::ToString::to_string)
}

pub(crate) fn strip_code_block(s: &str) -> &str {
    let trimmed = s.trim();

    // Fast path: starts directly with ```
    if let Some(after_backticks) = trimmed.strip_prefix("```") {
        if let Some(newline_pos) = after_backticks.find('\n') {
            let inner = &after_backticks[newline_pos + 1..];
            if let Some(close) = inner.rfind("```") {
                return inner[..close].trim_end_matches('\n');
            }
        }
        return trimmed;
    }

    // Slow path: look for a ``` line somewhere in the text (preamble case).
    for (line_start, line) in iter_line_offsets(trimmed) {
        if line.starts_with("```") {
            let rest = &trimmed[line_start + line.len()..];
            let rest = skip_newline(rest);
            if let Some(close) = rest.rfind("```") {
                return rest[..close].trim_end_matches('\n');
            }
            break;
        }
    }

    trimmed
}

/// Strip a leading newline (`\r\n` or `\n`) from `s`, if present.
fn skip_newline(s: &str) -> &str {
    s.strip_prefix("\r\n")
        .or_else(|| s.strip_prefix('\n'))
        .unwrap_or(s)
}

/// Iterate over (`byte_offset_of_line_start`, `line_content`) pairs in `s`.
fn iter_line_offsets(s: &str) -> impl Iterator<Item = (usize, &str)> {
    let mut offset = 0;
    s.split('\n').map(move |raw| {
        let start = offset;
        offset += raw.len() + 1;
        (start, raw.trim_end_matches('\r'))
    })
}

fn try_parse_heading_format(content: &str) -> Option<(String, String)> {
    for (line_start, line) in iter_line_offsets(content) {
        if let Some(rest) = line.strip_prefix("# ") {
            let title = rest.trim().to_string();
            if title.is_empty() {
                continue;
            }
            let after = &content[line_start + line.len()..];
            let after = skip_newline(after);
            return Some((title, after.to_string()));
        }
    }
    None
}

#[must_use]
pub fn parse_pr_metadata(output: &str) -> (String, String) {
    let content = strip_code_block(output);

    // 1. Try parsing the whole content as frontmatter
    if let Some(result) = crate::metadata::try_parse_frontmatter(content) {
        return result;
    }

    // 2. Search for \n---\n in the text and try from that position
    if let Some(pos) = content.find("\n---\n")
        && let Some(result) = crate::metadata::try_parse_frontmatter(&content[pos + 1..])
    {
        return result;
    }

    // 3. Fallback: Markdown h1 heading format
    if let Some(result) = try_parse_heading_format(content) {
        return result;
    }

    (String::new(), String::new())
}

/// Allowlisted sync-base failure cause, emitted as a telemetry marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncBaseFailure {
    BaseRefQueryError,
    BaseRefInvalid,
    FetchFailed,
    MergeConflict,
    MergeFailed,
}

impl SyncBaseFailure {
    pub const ALL: [Self; 5] = [
        Self::BaseRefQueryError,
        Self::BaseRefInvalid,
        Self::FetchFailed,
        Self::MergeConflict,
        Self::MergeFailed,
    ];

    #[must_use]
    pub const fn marker_value(self) -> &'static str {
        match self {
            Self::BaseRefQueryError => "base_ref_query_error",
            Self::BaseRefInvalid => "base_ref_invalid",
            Self::FetchFailed => "fetch_failed",
            Self::MergeConflict => "merge_conflict",
            Self::MergeFailed => "merge_failed",
        }
    }
}

/// Merge the base branch of PR `pr_number` into the current branch.
///
/// A `pr_url` containing `/-/merge_requests/` is a GitLab merge request and is
/// queried with `glab`; otherwise `gh` is used.
///
/// # Errors
///
/// Returns the classified failure with an error when the base ref cannot be
/// resolved or is invalid, or when `git fetch` / `git merge` fails (including
/// merge conflicts).
pub fn sync_base(
    pr_number: &str,
    pr_url: Option<&str>,
) -> std::result::Result<(), (SyncBaseFailure, CruiseError)> {
    ensure_host_git_safety(Path::new("."))
        .map_err(|error| (SyncBaseFailure::MergeFailed, error))?;
    sync_base_with(pr_number, pr_url, sync_command)
}

pub(crate) fn sync_validated_base(
    cwd: &Path,
    base_oid: &str,
) -> std::result::Result<(), (SyncBaseFailure, CruiseError)> {
    if !matches!(base_oid.len(), 40 | 64) || !base_oid.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err((
            SyncBaseFailure::BaseRefInvalid,
            CruiseError::Other("verified PR/MR base is not a Git object ID".into()),
        ));
    }
    ensure_host_git_safety(cwd).map_err(|error| (SyncBaseFailure::MergeFailed, error))?;
    merge_fetched_base(
        &mut |program, args| {
            check_sync_output(
                program,
                args,
                host_git_command().current_dir(cwd).args(args).output(),
            )
        },
        &[
            "fetch",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "origin",
            base_oid,
        ],
        base_oid,
    )
}

fn sync_command(program: &str, args: &[&str]) -> std::io::Result<std::process::Output> {
    let mut command = if program == "git" {
        host_git_command()
    } else {
        std::process::Command::new(program)
    };
    command.args(args).output()
}

pub(crate) fn host_git_command() -> std::process::Command {
    let mut command = std::process::Command::new("git");
    let disabled_global_config = if cfg!(windows) { "NUL" } else { "/dev/null" };
    for (key, value) in std::env::vars_os() {
        let key_os = key.as_os_str();
        let value_os = value.as_os_str();
        if key_os.as_encoded_bytes().starts_with(b"GIT_") {
            let preserve_disabling_override = (key_os
                == std::ffi::OsStr::new("GIT_CONFIG_NOSYSTEM")
                && value_os == std::ffi::OsStr::new("1"))
                || (key_os == std::ffi::OsStr::new("GIT_CONFIG_GLOBAL")
                    && value_os == std::ffi::OsStr::new(disabled_global_config));
            if !preserve_disabling_override {
                command.env_remove(key);
            }
        }
    }
    command.args([
        "--no-optional-locks",
        "-c",
        if cfg!(windows) {
            "core.hooksPath=NUL"
        } else {
            "core.hooksPath=/dev/null"
        },
        "-c",
        "core.fsmonitor=false",
        "-c",
        "rerere.enabled=false",
        "-c",
        "merge.autoStash=false",
        "-c",
        "submodule.recurse=false",
        "-c",
        "commit.gpgSign=false",
        "-c",
        "http.followRedirects=false",
        "-c",
        "protocol.ext.allow=never",
    ]);
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
    command
}

/// The settings `git lfs install` writes. From global or system configuration,
/// which a workspace cannot write, they run only the user's own git-lfs.
const GIT_LFS_FILTER_DEFAULTS: &[(&str, &str)] = &[
    ("filter.lfs.clean", "git-lfs clean -- %f"),
    ("filter.lfs.smudge", "git-lfs smudge -- %f"),
    ("filter.lfs.process", "git-lfs filter-process"),
    ("filter.lfs.required", "true"),
];

pub(crate) fn ensure_host_git_safety(cwd: &Path) -> Result<()> {
    let output = host_git_command()
        .current_dir(cwd)
        .args([
            "config",
            "--includes",
            "--show-scope",
            "--null",
            "--get-regexp",
            r"^(filter\.|merge\..*\.driver$)",
        ])
        .output()?;
    let safe = output.stderr.is_empty()
        && match output.status.code() {
            Some(1) => output.stdout.is_empty(),
            Some(0) => only_user_git_lfs_filters(&output.stdout),
            _ => false,
        };
    if safe {
        Ok(())
    } else {
        Err(CruiseError::Other(
            "could not rule out external Git filters or merge drivers".into(),
        ))
    }
}

/// Whether every `scope NUL key LF value NUL` entry is a git-lfs default from
/// user-level configuration. Includes report the scope of the including file.
fn only_user_git_lfs_filters(entries: &[u8]) -> bool {
    let Some(entries) = std::str::from_utf8(entries)
        .ok()
        .and_then(|text| text.strip_suffix('\0'))
    else {
        return false;
    };
    let mut fields = entries.split('\0');
    while let Some(scope) = fields.next() {
        let Some(entry) = fields.next() else {
            return false;
        };
        if !matches!(scope, "global" | "system")
            || !entry
                .split_once('\n')
                .is_some_and(|setting| GIT_LFS_FILTER_DEFAULTS.contains(&setting))
        {
            return false;
        }
    }
    true
}

pub(crate) fn sync_review_head(cwd: &Path) -> Result<()> {
    ensure_host_git_safety(cwd)?;
    ensure_host_transport_safety(cwd)?;
    let args = ["pull", "--ff-only", "--no-recurse-submodules", "--no-tags"];
    let output = host_git_command().current_dir(cwd).args(args).output();
    check_sync_output("git", &args, output).map(|_| ())
}

pub(crate) fn host_push_endpoint(cwd: &Path) -> Result<String> {
    ensure_host_transport_safety(cwd)?;
    let args = ["remote", "get-url", "--push", "--all", "origin"];
    let stdout = host_git_command().current_dir(cwd).args(args).output();
    let output = check_sync_output("git", &args, stdout)?;
    let mut destination = String::from_utf8(output.stdout)
        .map_err(|_| CruiseError::Other("origin push URL is not UTF-8".into()))?;
    let line = destination.strip_suffix('\n').unwrap_or(&destination);
    let length = line.strip_suffix('\r').unwrap_or(line).len();
    destination.truncate(length);
    if destination.is_empty()
        || destination.starts_with('-')
        || destination.chars().any(char::is_control)
    {
        return Err(CruiseError::Other(
            "origin needs one unambiguous push URL".into(),
        ));
    }
    Ok(destination)
}

fn ensure_host_transport_safety(cwd: &Path) -> Result<()> {
    reject_host_git_config(
        cwd,
        r"^(url\..*\.(insteadof|pushinsteadof)|remote\..*\.vcs)$",
        "refusing host Git transport with URL rewrites or a custom remote helper",
    )
}

fn reject_host_git_config(cwd: &Path, pattern: &str, error: &'static str) -> Result<()> {
    let output = host_git_command()
        .current_dir(cwd)
        .args([
            "config",
            "--includes",
            "--name-only",
            "--get-regexp",
            pattern,
        ])
        .output()?;
    if output.status.code() != Some(1) || !output.stdout.is_empty() || !output.stderr.is_empty() {
        return Err(CruiseError::Other(error.into()));
    }
    Ok(())
}

fn check_sync_output(
    program: &str,
    args: &[&str],
    output: std::io::Result<std::process::Output>,
) -> Result<std::process::Output> {
    let output = output.map_err(|error| {
        CruiseError::Other(format!(
            "failed to run `{program} {}`: {error}",
            args.join(" ")
        ))
    })?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    Err(CruiseError::Other(format!(
        "`{program} {}` failed: {detail}",
        args.join(" ")
    )))
}

/// Same as [`sync_base`] with an injectable command runner `(program, args)`.
pub(crate) fn sync_base_with<F>(
    pr_number: &str,
    pr_url: Option<&str>,
    mut runner: F,
) -> std::result::Result<(), (SyncBaseFailure, CruiseError)>
where
    F: FnMut(&str, &[&str]) -> std::io::Result<std::process::Output>,
{
    let mut run =
        |program: &str, args: &[&str]| check_sync_output(program, args, runner(program, args));

    let is_gitlab_mr = pr_url.is_some_and(|url| url.contains("/-/merge_requests/"));
    let base = if is_gitlab_mr {
        let view = run("glab", &["mr", "view", pr_number, "--output", "json"])
            .map_err(|error| (SyncBaseFailure::BaseRefQueryError, error))?;
        let json: serde_json::Value = serde_json::from_slice(&view.stdout).map_err(|error| {
            (
                SyncBaseFailure::BaseRefQueryError,
                CruiseError::Other(format!("invalid `glab mr view` JSON: {error}")),
            )
        })?;
        let Some(target_branch) = json
            .get("target_branch")
            .and_then(serde_json::Value::as_str)
        else {
            return Err((
                SyncBaseFailure::BaseRefQueryError,
                CruiseError::Other("invalid base ref: ``".to_string()),
            ));
        };
        target_branch.trim().to_string()
    } else {
        let view = run(
            "gh",
            &[
                "pr",
                "view",
                pr_number,
                "--json",
                "baseRefName",
                "-q",
                ".baseRefName",
            ],
        )
        .map_err(|error| (SyncBaseFailure::BaseRefQueryError, error))?;
        String::from_utf8(view.stdout)
            .map_err(|error| {
                (
                    SyncBaseFailure::BaseRefQueryError,
                    CruiseError::Other(format!("base ref is not valid UTF-8: {error}")),
                )
            })?
            .trim()
            .to_string()
    };
    worktree::validate_base_branch_name_with(&base, || {
        run("git", &["check-ref-format", "--branch", &base]).map(|_| ())
    })
    .map_err(|error| {
        let message = match error {
            None => format!("invalid base ref: `{base}`"),
            Some(error) => format!("invalid base ref `{base}`: {error}"),
        };
        (SyncBaseFailure::BaseRefInvalid, CruiseError::Other(message))
    })?;
    let base_ref = format!("refs/heads/{base}");
    merge_fetched_base(
        &mut run,
        &["fetch", "--no-recurse-submodules", "origin", &base_ref],
        "FETCH_HEAD",
    )
}

fn merge_fetched_base(
    run: &mut impl FnMut(&str, &[&str]) -> Result<std::process::Output>,
    fetch_args: &[&str],
    merge_target: &str,
) -> std::result::Result<(), (SyncBaseFailure, CruiseError)> {
    run("git", fetch_args).map_err(|error| (SyncBaseFailure::FetchFailed, error))?;
    let merge = run("git", &["merge", "--ff", "--no-edit", merge_target]);
    if let Err(error) = merge {
        let has_unmerged_paths = run("git", &["diff", "--name-only", "--diff-filter=U"])
            .is_ok_and(|output| !output.stdout.is_empty());
        let failure = if has_unmerged_paths {
            SyncBaseFailure::MergeConflict
        } else {
            SyncBaseFailure::MergeFailed
        };
        return Err((failure, error));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    fn base_ahead_fixture(tmp: &TempDir) -> worktree::WorktreeContext {
        let original = tmp.path().join("original");
        let path = tmp.path().join("worktree");
        std::fs::create_dir_all(&original)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        crate::test_support::init_git_repo(&original);
        crate::test_support::run_git_ok(&original, &["checkout", "-b", "develop"]);
        std::fs::write(original.join("base-change"), "base")
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        crate::test_support::run_git_ok(&original, &["add", "base-change"]);
        crate::test_support::run_git_ok(&original, &["commit", "-m", "base change"]);
        crate::test_support::run_git_ok(
            &original,
            &[
                "worktree",
                "add",
                "-b",
                "cruise/test",
                path.to_str()
                    .unwrap_or_else(|| panic!("test path must be UTF-8")),
                "develop",
            ],
        );
        crate::test_support::run_git_ok(&original, &["checkout", "--detach", "HEAD~1"]);
        worktree::WorktreeContext {
            path,
            original_dir: original,
            branch: "cruise/test".to_string(),
            owns_branch: true,
        }
    }

    #[tokio::test]
    async fn configured_base_ahead_without_worktree_commit_skips_pr() {
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let ctx = base_ahead_fixture(&tmp);
        assert_eq!(
            pr_creation_skip_reason(&ctx, None, Some("develop"), None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            Some(crate::session::PrSkippedReason::NoCommits)
        );
        assert!(matches!(
            attempt_pr_creation(
                &ctx,
                crate::forge::ForgeKind::GitHub,
                "task",
                ("", ""),
                None,
                Some("develop"),
                None
            )
            .await
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            PrAttemptOutcome::SkippedNoCommits
        ));
    }

    #[tokio::test]
    async fn fetched_remote_base_takes_precedence_over_stale_local_branch() {
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let ctx = base_ahead_fixture(&tmp);
        crate::test_support::run_git_ok(
            &ctx.path,
            &[
                "update-ref",
                "refs/remotes/origin/develop",
                "refs/heads/develop",
            ],
        );
        crate::test_support::run_git_ok(
            &ctx.path,
            &["update-ref", "refs/heads/develop", "refs/heads/develop~1"],
        );
        assert_eq!(
            pr_creation_skip_reason(&ctx, None, Some("develop"), None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            Some(crate::session::PrSkippedReason::NoCommits)
        );
        assert!(matches!(
            attempt_pr_creation(
                &ctx,
                crate::forge::ForgeKind::GitHub,
                "task",
                ("", ""),
                None,
                Some("develop"),
                None
            )
            .await
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            PrAttemptOutcome::SkippedNoCommits
        ));
    }

    #[tokio::test]
    async fn selected_local_ref_overrides_stale_remote_for_both_eligibility_checks() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let ctx = base_ahead_fixture(&tmp);
        crate::test_support::run_git_ok(
            &ctx.path,
            &[
                "update-ref",
                "refs/remotes/origin/develop",
                "refs/heads/develop~1",
            ],
        );
        let selected = Some("refs/heads/develop");
        assert_eq!(
            pr_creation_skip_reason(&ctx, selected, Some("develop"), None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            Some(crate::session::PrSkippedReason::NoCommits)
        );
        assert!(matches!(
            attempt_pr_creation_with_ref(
                &ctx,
                crate::forge::ForgeKind::GitHub,
                "task",
                ("", ""),
                || Ok(None),
                (selected, Some("develop")),
                None
            )
            .await
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            PrAttemptOutcome::SkippedNoCommits
        ));
    }

    #[tokio::test]
    async fn configured_base_ahead_with_worktree_commit_is_eligible() {
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let ctx = base_ahead_fixture(&tmp);
        std::fs::write(ctx.path.join("worktree-change"), "change")
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        crate::test_support::run_git_ok(&ctx.path, &["add", "worktree-change"]);
        crate::test_support::run_git_ok(&ctx.path, &["commit", "-m", "worktree change"]);
        assert_eq!(
            branch_commit_count(&ctx, Some("develop"), None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            1
        );
        assert_eq!(
            pr_creation_skip_reason(&ctx, None, Some("develop"), None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            None
        );
        // No remote is configured, so reaching push proves the post-commit check did not skip.
        assert!(
            attempt_pr_creation(
                &ctx,
                crate::forge::ForgeKind::GitHub,
                "task",
                ("", ""),
                None,
                Some("develop"),
                None
            )
            .await
            .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn app_output_defaults_empty_commit_template_is_deferred_for_clean_worktree() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let ctx = base_ahead_fixture(&tmp);

        let remote = tmp.path().join("origin.git");
        let remote_arg = remote
            .to_str()
            .unwrap_or_else(|| panic!("test remote path must be UTF-8"));
        crate::test_support::run_git_ok(tmp.path(), &["init", "--bare", remote_arg]);
        crate::test_support::run_git_ok(&ctx.path, &["remote", "add", "origin", remote_arg]);

        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin).unwrap_or_else(|error| panic!("create test bin: {error:?}"));
        crate::test_support::write_executable_script(
            &bin.join("gh"),
            "#!/bin/sh\necho https://github.com/o/r/pull/42\n",
        );
        let _path = crate::test_support::prepend_to_path(&bin);

        let workflow = crate::workflow::compile(
            crate::config::WorkflowConfig::from_yaml(
                "commit_message_template: '{issue}'\nsteps:\n  main:\n    command: echo ok\n",
            )
            .unwrap_or_else(|error| panic!("parse test workflow: {error:?}")),
        )
        .unwrap_or_else(|error| panic!("compile test workflow: {error:?}"));
        let session = SessionState::new(
            "template-test".to_owned(),
            ctx.path.clone(),
            crate::session_config::SessionConfigRef::inline_snapshot(),
            "task".to_owned(),
        );

        let outcome = attempt_pr_creation_with_ref(
            &ctx,
            crate::forge::ForgeKind::GitHub,
            "task",
            ("", ""),
            || crate::pr_template::render_commit_message(&workflow, &session, &ctx.branch, "task"),
            (None, None),
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("publish clean worktree: {error:?}"));
        assert_eq!(
            outcome,
            PrAttemptOutcome::Created {
                url: "https://github.com/o/r/pull/42".to_owned(),
                commit_outcome: CommitOutcome::NoChanges,
            }
        );

        std::fs::write(ctx.path.join("new-change"), "change")
            .unwrap_or_else(|error| panic!("write worktree change: {error:?}"));
        let result = attempt_pr_creation_with_ref(
            &ctx,
            crate::forge::ForgeKind::GitHub,
            "task",
            ("", ""),
            || crate::pr_template::render_commit_message(&workflow, &session, &ctx.branch, "task"),
            (None, None),
            None,
        )
        .await;
        assert!(
            matches!(
                &result,
                Err(CruiseError::Other(message))
                    if message.as_str() == "commit_message_template rendered an empty commit message"
            ),
            "empty template should fail only when a new commit is needed: {result:?}"
        );
    }

    #[tokio::test]
    async fn unset_base_compares_against_original_checkout() {
        // Avoid process-wide PATH shims from concurrent Git tests.
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let ctx = base_ahead_fixture(&tmp);
        assert_eq!(
            branch_commit_count(&ctx, None, None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            1
        );
        assert_eq!(
            pr_creation_skip_reason(&ctx, None, None, None)
                .await
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}")),
            None
        );
    }

    #[test]
    fn create_args_use_optional_base() {
        let gh_default = super::pr_create_args("cruise/x", "", "", None);
        assert_eq!(
            gh_default,
            ["pr", "create", "--head", "cruise/x", "--draft", "--fill"]
        );
        let gh = super::pr_create_args("cruise/x", "title", "body", Some("develop"));
        assert!(gh.windows(2).any(|args| args == ["--base", "develop"]));
        let gh_issue =
            super::pr_create_args("cruise/x", "", "Summary\n\nCloses #12", Some("develop"));
        assert!(gh_issue.iter().any(|arg| arg == "--fill"));
        assert!(
            gh_issue
                .windows(2)
                .any(|args| args == ["--body", "Summary\n\nCloses #12"])
        );
        assert!(
            gh_issue
                .windows(2)
                .any(|args| args == ["--base", "develop"])
        );
        let gitlab_default = super::mr_create_args("cruise/x", "", "", None);
        assert!(!gitlab_default.iter().any(|arg| arg == "--target-branch"));
        let gl = super::mr_create_args("cruise/x", "title", "body", Some("develop"));
        assert!(
            gl.windows(2)
                .any(|args| args == ["--target-branch", "develop"])
        );
    }
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    #[test]
    fn host_git_safety_respects_disabled_global_config() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("create temp dir: {error}"));
        let _home = crate::test_support::set_fake_home(tmp.path());
        // Git for Windows reads its global config from HOME, not USERPROFILE.
        let _git_home = crate::test_support::EnvGuard::set("HOME", tmp.path());
        let _inherited_nosystem = crate::test_support::EnvGuard::remove("GIT_CONFIG_NOSYSTEM");
        let _inherited_global = crate::test_support::EnvGuard::remove("GIT_CONFIG_GLOBAL");
        std::fs::write(
            tmp.path().join(".gitconfig"),
            "[filter \"external\"]\n\tclean = cat\n",
        )
        .unwrap_or_else(|error| panic!("write global Git config: {error}"));

        assert!(
            ensure_host_git_safety(tmp.path()).is_err(),
            "the configured global filter must be rejected"
        );

        let empty_config = tmp.path().join("empty.gitconfig");
        std::fs::write(&empty_config, "")
            .unwrap_or_else(|error| panic!("write empty global config: {error}"));
        {
            let _global = crate::test_support::EnvGuard::set("GIT_CONFIG_GLOBAL", &empty_config);
            assert!(
                ensure_host_git_safety(tmp.path()).is_err(),
                "arbitrary global config paths must not bypass host Git checks"
            );
        }

        let _nosystem = crate::test_support::EnvGuard::set("GIT_CONFIG_NOSYSTEM", "1");
        let disabled_global_config = if cfg!(windows) { "NUL" } else { "/dev/null" };
        let _global =
            crate::test_support::EnvGuard::set("GIT_CONFIG_GLOBAL", disabled_global_config);
        assert!(
            ensure_host_git_safety(tmp.path()).is_ok(),
            "the same config must pass when global and system config are disabled"
        );
    }

    #[test]
    fn host_git_safety_allows_only_user_level_git_lfs_defaults() {
        const LFS: &str = "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n\trequired = true\n";
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("create temp dir: {error}"));
        let _home = crate::test_support::set_fake_home(tmp.path());
        // Git for Windows reads its global config from HOME, not USERPROFILE.
        let _git_home = crate::test_support::EnvGuard::set("HOME", tmp.path());
        let _nosystem = crate::test_support::EnvGuard::set("GIT_CONFIG_NOSYSTEM", "1");
        let _inherited_global = crate::test_support::EnvGuard::remove("GIT_CONFIG_GLOBAL");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|error| panic!("create repo: {error}"));
        crate::test_support::init_git_repo(&repo);
        let global = tmp.path().join(".gitconfig");
        let write = |path: &std::path::Path, contents: &str| {
            std::fs::write(path, contents)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
        };

        write(&global, LFS);
        assert!(
            ensure_host_git_safety(&repo).is_ok(),
            "`git lfs install` defaults in user config must pass"
        );

        write(
            &global,
            &LFS.replace("git-lfs filter-process", "sh -c 'git-lfs filter-process'"),
        );
        assert!(
            ensure_host_git_safety(&repo).is_err(),
            "a changed git-lfs filter command must be rejected"
        );

        write(&global, "");
        let included = tmp.path().join("lfs.gitconfig");
        write(&included, LFS);
        let status = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["config", "--local", "include.path"])
            .arg(&included)
            .status()
            .unwrap_or_else(|error| panic!("run git config: {error}"));
        assert!(status.success(), "git config include.path failed");
        assert!(
            ensure_host_git_safety(&repo).is_err(),
            "repository config must not supply filters, even through an include"
        );
    }

    #[cfg(unix)]
    fn install_failing_gh_stub(root: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let bin_dir = root.join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let gh_log = root.join("gh.log");
        let gh = bin_dir.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 1\n",
                gh_log.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let mut permissions = std::fs::metadata(&gh)
            .unwrap_or_else(|e| panic!("{e:?}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&gh, permissions).unwrap_or_else(|e| panic!("{e:?}"));
        (bin_dir, gh_log)
    }
    #[cfg(unix)]
    async fn exercise_publication_failure(mode: &str) -> (Result<()>, SessionState, bool) {
        let tmp = TempDir::new()
            .unwrap_or_else(|error| panic!("failed to create test directory: {error:?}"));
        let bin = tmp.path().join("bin");
        std::fs::create_dir(&bin)
            .unwrap_or_else(|error| panic!("failed to create test bin directory: {error:?}"));
        let git = if mode == "push" {
            "#!/bin/sh\ncase \"$1\" in rev-parse|merge-base) echo base;; rev-list) echo 1;; push) echo push-denied >&2; exit 1;; esac\n"
        } else {
            "#!/bin/sh\ncase \"$1\" in rev-parse|merge-base) echo base;; rev-list) echo 1;; esac\n"
        };
        crate::test_support::write_executable_script(&bin.join("git"), git);
        let gh = if mode == "create" {
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\necho forge-denied >&2\nexit 1\n"
        } else {
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exit 0; fi\necho https://github.com/o/r/pull/42\n"
        };
        crate::test_support::write_executable_script(&bin.join("gh"), gh);
        let _path = crate::test_support::prepend_to_path(&bin);
        let marker = tmp.path().join("after-pr-marker");
        let command = if mode == "metadata" {
            "cruise-nonexistent-metadata-command"
        } else {
            "true"
        };
        let mut compiled = minimal_compiled_workflow(vec![command.to_string()]);
        compiled.after_pr.insert(
            "marker".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single(format!(
                    "touch {}",
                    marker.display()
                ))),
                ..Default::default()
            },
        );
        let ctx = worktree::WorktreeContext {
            path: tmp.path().to_path_buf(),
            branch: "test-branch".to_string(),
            original_dir: tmp.path().to_path_buf(),
            owns_branch: true,
        };
        let mut session = SessionState::new(
            "pr-failure-test".to_string(),
            ctx.path.clone(),
            crate::session_config::SessionConfigRef::inline_snapshot(),
            "test".to_string(),
        );
        let mut vars = VariableStore::new("test".to_string());
        let plan = tmp.path().join("plan.md");
        std::fs::write(&plan, "# Test plan")
            .unwrap_or_else(|error| panic!("failed to write test plan: {error:?}"));
        vars.set_named_file(crate::session::PLAN_VAR, plan);
        let mut tracker = FileTracker::with_root(ctx.path.clone());
        let persist = |_: &SessionState| Err(CruiseError::Other("disk unavailable".to_string()));
        let callback: Option<&PrCreatedCallback<'_>> = if mode == "persist" {
            Some(&persist)
        } else {
            None
        };
        let result = handle_worktree_pr_with_checkpoint(
            &ctx,
            &compiled,
            &mut vars,
            &mut tracker,
            &mut session,
            0,
            0,
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
            callback,
            None,
            None,
            None,
            &|_, _| Ok(()),
        )
        .await;
        (result, session, marker.exists())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publication_push_failure_is_typed_and_skips_after_pr() {
        let _lock = crate::test_support::lock_process();
        let (result, session, marker_exists) = exercise_publication_failure("push").await;
        assert!(
            matches!(&result, Err(CruiseError::PrPublicationFailed(message)) if message.contains("git push failed") && message.contains("push-denied")),
            "{result:?}"
        );
        assert!(session.pr_url.is_none());
        assert!(!marker_exists);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publication_create_failure_is_typed_and_skips_after_pr() {
        let _lock = crate::test_support::lock_process();
        let (result, session, marker_exists) = exercise_publication_failure("create").await;
        assert!(
            matches!(&result, Err(CruiseError::PrPublicationFailed(message)) if message.contains("gh pr create failed") && message.contains("forge-denied")),
            "{result:?}"
        );
        assert!(session.pr_url.is_none());
        assert!(!marker_exists);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publication_save_failure_reports_and_retains_created_url() {
        let _lock = crate::test_support::lock_process();
        let (result, session, marker_exists) = exercise_publication_failure("persist").await;
        assert!(
            matches!(&result, Err(CruiseError::PrPublicationFailed(message)) if message.contains("https://github.com/o/r/pull/42") && message.contains("disk unavailable")),
            "{result:?}"
        );
        assert_eq!(
            session.pr_url.as_deref(),
            Some("https://github.com/o/r/pull/42")
        );
        assert!(!marker_exists);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publication_metadata_execution_failure_is_typed() {
        let _lock = crate::test_support::lock_process();
        let (result, session, marker_exists) = exercise_publication_failure("metadata").await;
        assert!(
            matches!(&result, Err(CruiseError::PrPublicationFailed(_))),
            "{result:?}"
        );
        assert!(session.pr_url.is_none());
        assert!(!marker_exists);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_open_pr_is_reused() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new()
            .unwrap_or_else(|error| panic!("failed to create test directory: {error:?}"));
        crate::test_support::write_executable_script(
            &tmp.path().join("gh"),
            "#!/bin/sh\nif [ \"$2\" = create ]; then echo already-exists >&2; exit 1; fi\necho 'https://github.com/o/r/pull/42 OPEN'\n",
        );
        let _path = crate::test_support::prepend_to_path(tmp.path());
        let url = create_pr(
            crate::forge::ForgeKind::GitHub,
            tmp.path(),
            "branch",
            "",
            "",
            None,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("failed to create or reuse PR: {error:?}"));
        assert_eq!(url, "https://github.com/o/r/pull/42");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_closed_pr_is_not_reused() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new()
            .unwrap_or_else(|error| panic!("failed to create test directory: {error:?}"));
        crate::test_support::write_executable_script(
            &tmp.path().join("gh"),
            "#!/bin/sh\nif [ \"$2\" = create ]; then echo already-exists >&2; exit 1; fi\necho 'https://github.com/o/r/pull/42 CLOSED'\n",
        );
        let _path = crate::test_support::prepend_to_path(tmp.path());
        let result = create_pr(
            crate::forge::ForgeKind::GitHub,
            tmp.path(),
            "branch",
            "",
            "",
            None,
            None,
        )
        .await;
        assert!(result.is_err(), "closed PR must not be reused: {result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn publication_commands_disable_authentication_prompts() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new()
            .unwrap_or_else(|error| panic!("failed to create test directory: {error:?}"));
        let script = "#!/bin/sh\nprintf '%s %s %s\\n' \"${GIT_TERMINAL_PROMPT-unset}\" \"${GCM_INTERACTIVE-unset}\" \"${GH_PROMPT_DISABLED-unset}\" > \"$CRUISE_TEST_PROMPT_ENV\"\necho https://github.com/o/r/pull/42\n";
        crate::test_support::write_executable_script(&tmp.path().join("gh"), script);
        let _path = crate::test_support::prepend_to_path(tmp.path());
        let env_file = tmp.path().join("env");
        let _env = crate::test_support::EnvGuard::set("CRUISE_TEST_PROMPT_ENV", &env_file);
        let _git = crate::test_support::EnvGuard::remove("GIT_TERMINAL_PROMPT");
        let _gcm = crate::test_support::EnvGuard::remove("GCM_INTERACTIVE");
        let _gh = crate::test_support::EnvGuard::remove("GH_PROMPT_DISABLED");
        create_pr(
            crate::forge::ForgeKind::GitHub,
            tmp.path(),
            "branch",
            "",
            "",
            None,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("failed to create or reuse PR: {error:?}"));
        assert_eq!(
            std::fs::read_to_string(env_file)
                .unwrap_or_else(|error| panic!("failed to read prompt environment: {error:?}"))
                .trim(),
            "0 never 1"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn push_and_glab_disable_authentication_prompts() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new()
            .unwrap_or_else(|error| panic!("failed to create test directory: {error:?}"));
        let script = "#!/bin/sh\nprintf '%s %s %s %s\n' \"$GIT_TERMINAL_PROMPT\" \"$GCM_INTERACTIVE\" \"$GH_PROMPT_DISABLED\" \"$GLAB_NO_PROMPT\" >> \"$CRUISE_TEST_PROMPT_ENV\"\necho https://gitlab.com/o/r/-/merge_requests/42\n";
        crate::test_support::write_executable_script(&tmp.path().join("git"), script);
        crate::test_support::write_executable_script(&tmp.path().join("glab"), script);
        let _path = crate::test_support::prepend_to_path(tmp.path());
        let env_file = tmp.path().join("env");
        let _env = crate::test_support::EnvGuard::set("CRUISE_TEST_PROMPT_ENV", &env_file);
        push_branch(tmp.path(), "branch", None)
            .await
            .unwrap_or_else(|error| panic!("failed to push test branch: {error:?}"));
        create_mr(tmp.path(), "branch", "", "", None, None)
            .await
            .unwrap_or_else(|error| panic!("failed to create test merge request: {error:?}"));
        assert_eq!(
            std::fs::read_to_string(env_file)
                .unwrap_or_else(|error| panic!("failed to read prompt environment: {error:?}")),
            "0 never 1 1\n0 never 1 1\n"
        );
    }

    // --- sync_base_with -----------------------------------------------------

    fn output(code: i32, stdout: &[u8]) -> std::process::Output {
        #[cfg(unix)]
        let status = std::os::unix::process::ExitStatusExt::from_raw(code << 8);
        #[cfg(windows)]
        let status = std::os::windows::process::ExitStatusExt::from_raw(code.unsigned_abs());
        std::process::Output {
            status,
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        }
    }

    type Call = (String, Vec<String>);

    /// Runs `sync_base_with` with scripted responses (consumed in order),
    /// returning the result and the recorded calls.
    fn run_scripted(
        responses: Vec<std::io::Result<std::process::Output>>,
    ) -> (
        std::result::Result<(), (SyncBaseFailure, CruiseError)>,
        Vec<Call>,
    ) {
        run_scripted_url(None, responses)
    }

    /// [`run_scripted`] with an explicit PR URL.
    fn run_scripted_url(
        pr_url: Option<&str>,
        responses: Vec<std::io::Result<std::process::Output>>,
    ) -> (
        std::result::Result<(), (SyncBaseFailure, CruiseError)>,
        Vec<Call>,
    ) {
        let mut calls: Vec<Call> = Vec::new();
        let mut queue = responses.into_iter();
        let result = sync_base_with("42", pr_url, |program, args| {
            calls.push((
                program.to_string(),
                args.iter().map(|a| (*a).to_string()).collect(),
            ));
            queue
                .next()
                .unwrap_or_else(|| panic!("unexpected extra command: {program} {args:?}"))
        });
        (result, calls)
    }

    fn call(program: &str, args: &[&str]) -> Call {
        (
            program.to_string(),
            args.iter().map(|a| (*a).to_string()).collect(),
        )
    }

    fn assert_failure(
        result: &std::result::Result<(), (SyncBaseFailure, CruiseError)>,
        expected: SyncBaseFailure,
    ) {
        match result {
            Err((failure, CruiseError::Other(_))) => assert_eq!(*failure, expected),
            other => panic!("expected {expected:?}, got {other:?}"),
        }
    }

    #[test]
    fn sync_base_failure_marker_values_are_stable() {
        assert_eq!(
            SyncBaseFailure::BaseRefQueryError.marker_value(),
            "base_ref_query_error"
        );
        assert_eq!(
            SyncBaseFailure::BaseRefInvalid.marker_value(),
            "base_ref_invalid"
        );
        assert_eq!(SyncBaseFailure::FetchFailed.marker_value(), "fetch_failed");
        assert_eq!(
            SyncBaseFailure::MergeConflict.marker_value(),
            "merge_conflict"
        );
        assert_eq!(SyncBaseFailure::MergeFailed.marker_value(), "merge_failed");
    }

    #[test]
    fn sync_base_runs_gh_check_ref_format_fetch_merge_in_order() {
        let (result, calls) = run_scripted(vec![
            Ok(output(0, b"main\n")),
            Ok(output(0, b"")),
            Ok(output(0, b"")),
            Ok(output(0, b"")),
        ]);
        result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            calls,
            vec![
                call(
                    "gh",
                    &[
                        "pr",
                        "view",
                        "42",
                        "--json",
                        "baseRefName",
                        "-q",
                        ".baseRefName"
                    ]
                ),
                call("git", &["check-ref-format", "--branch", "main"]),
                call(
                    "git",
                    &[
                        "fetch",
                        "--no-recurse-submodules",
                        "origin",
                        "refs/heads/main"
                    ]
                ),
                call("git", &["merge", "--ff", "--no-edit", "FETCH_HEAD"]),
            ]
        );
    }

    #[test]
    fn sync_base_uses_glab_target_branch_for_gitlab_merge_request_url() {
        let (result, calls) = run_scripted_url(
            Some("https://gitlab.com/g/p/-/merge_requests/42"),
            vec![
                Ok(output(0, br#"{"iid":42,"target_branch":"develop"}"#)),
                Ok(output(0, b"")),
                Ok(output(0, b"")),
                Ok(output(0, b"")),
            ],
        );
        result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            calls,
            vec![
                call("glab", &["mr", "view", "42", "--output", "json"]),
                call("git", &["check-ref-format", "--branch", "develop"]),
                call(
                    "git",
                    &[
                        "fetch",
                        "--no-recurse-submodules",
                        "origin",
                        "refs/heads/develop"
                    ]
                ),
                call("git", &["merge", "--ff", "--no-edit", "FETCH_HEAD"]),
            ]
        );
    }

    #[test]
    fn sync_base_rejects_glab_json_without_target_branch() {
        let (result, calls) = run_scripted_url(
            Some("https://gitlab.com/g/p/-/merge_requests/42"),
            vec![Ok(output(0, br#"{"iid":42}"#))],
        );
        assert_failure(&result, SyncBaseFailure::BaseRefQueryError);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn sync_base_merge_failure_includes_stdout_conflict_output() {
        let (result, calls) = run_scripted(vec![
            Ok(output(0, b"main\n")),
            Ok(output(0, b"")),
            Ok(output(0, b"")),
            Ok(output(1, b"CONFLICT (content): Merge conflict in a.txt\n")),
            Ok(output(0, b"a.txt\n")),
        ]);
        assert_failure(&result, SyncBaseFailure::MergeConflict);
        match result {
            Err((_, CruiseError::Other(message))) => {
                assert!(message.contains("CONFLICT"), "{message}");
            }
            other => panic!("expected CruiseError::Other, got {other:?}"),
        }
        assert_eq!(
            calls.last(),
            Some(&call("git", &["diff", "--name-only", "--diff-filter=U"]))
        );
    }

    #[test]
    fn sync_base_classifies_unmerged_paths_as_merge_conflict() {
        let (result, calls) = run_scripted(vec![
            Ok(output(0, b"main\n")),
            Ok(output(0, b"")),
            Ok(output(0, b"")),
            Ok(output(1, b"")),
            Ok(output(0, b"file.txt\n")),
        ]);
        assert_failure(&result, SyncBaseFailure::MergeConflict);
        assert_eq!(
            calls.last(),
            Some(&call("git", &["diff", "--name-only", "--diff-filter=U"]))
        );
    }

    #[test]
    fn sync_base_rejects_empty_base_ref_without_running_git() {
        let (result, calls) = run_scripted(vec![Ok(output(0, b"\n"))]);
        assert_failure(&result, SyncBaseFailure::BaseRefInvalid);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn sync_base_rejects_option_like_base_ref_without_fetch() {
        let (result, calls) = run_scripted(vec![Ok(output(0, b"--upload-pack=evil\n"))]);
        assert_failure(&result, SyncBaseFailure::BaseRefInvalid);
        assert!(
            calls
                .iter()
                .all(|(_, args)| !args.contains(&"fetch".to_string())),
            "must not fetch an option-like ref: {calls:?}"
        );
    }

    #[test]
    fn sync_base_rejects_ref_failing_check_ref_format() {
        let (result, calls) = run_scripted(vec![Ok(output(0, b"bad..ref\n")), Ok(output(1, b""))]);
        assert_failure(&result, SyncBaseFailure::BaseRefInvalid);
        assert_eq!(calls.len(), 2);
    }

    #[test]
    fn sync_base_gh_spawn_failure_is_query_error_and_stops() {
        let (result, calls) = run_scripted(vec![Err(std::io::Error::other("no gh"))]);
        assert_failure(&result, SyncBaseFailure::BaseRefQueryError);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn sync_base_gh_nonzero_is_query_error_and_stops() {
        let (result, calls) = run_scripted(vec![Ok(output(1, b""))]);
        assert_failure(&result, SyncBaseFailure::BaseRefQueryError);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn sync_base_gh_invalid_utf8_is_query_error_and_stops() {
        let (result, calls) = run_scripted(vec![Ok(output(0, &[0xff, 0xfe, b'\n']))]);
        assert_failure(&result, SyncBaseFailure::BaseRefQueryError);
        assert_eq!(calls.len(), 1);
    }

    #[test]
    fn sync_base_fetch_failure_skips_merge() {
        let (result, calls) = run_scripted(vec![
            Ok(output(0, b"main\n")),
            Ok(output(0, b"")),
            Ok(output(1, b"")),
        ]);
        assert_failure(&result, SyncBaseFailure::FetchFailed);
        assert_eq!(calls.len(), 3);
    }

    #[test]
    fn sync_base_merge_failure_without_unmerged_paths_is_merge_failed() {
        let (result, calls) = run_scripted(vec![
            Ok(output(0, b"main\n")),
            Ok(output(0, b"")),
            Ok(output(0, b"")),
            Ok(output(1, b"")),
            Ok(output(0, b"")),
        ]);
        assert_failure(&result, SyncBaseFailure::MergeFailed);
        assert_eq!(calls.len(), 5);
    }

    #[test]
    fn test_extract_last_path_segment_gitlab_mr_url_variants() {
        assert_eq!(
            extract_last_path_segment("https://host/group/subgroup/project/-/merge_requests/42"),
            Some("42".to_string())
        );
        assert_eq!(
            extract_last_path_segment(
                "https://host/group/subgroup/project/-/merge_requests/42?x=1#note_3"
            ),
            Some("42".to_string())
        );
    }

    #[test]
    fn test_extract_mr_url_finds_url_among_output_lines() {
        let out = b"Creating draft merge request\n\nhttps://gitlab.com/g/p/-/merge_requests/5\n";
        assert_eq!(
            extract_mr_url(out),
            Some("https://gitlab.com/g/p/-/merge_requests/5".to_string())
        );
        assert_eq!(extract_mr_url(b"  \n"), None);
    }

    // --- ensure_gh_available ------------------------------------------------

    /// Given: fake `gh` that responds to --version with exit 0
    /// When: `ensure_gh_available` is called
    /// Then: returns Ok
    #[cfg(unix)]
    #[test]
    fn test_ensure_gh_available_succeeds_when_gh_responds_to_version() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e:?}"));
        crate::test_support::install_version_only_gh(&bin_dir);

        let _lock = crate::test_support::lock_process();
        let _path_guard = crate::test_support::prepend_to_path(&bin_dir);

        // When
        let result = ensure_gh_available();

        // Then
        assert!(
            result.is_ok(),
            "expected Ok when gh responds to --version: {result:?}"
        );
    }

    /// Given: no `gh` binary in PATH (empty directory only)
    /// When: `ensure_gh_available` is called
    /// Then: returns Err with a message that mentions "gh"
    #[cfg(unix)]
    #[test]
    fn test_ensure_gh_available_fails_when_gh_not_in_path() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let empty_bin = tmp.path().join("empty_bin");
        std::fs::create_dir_all(&empty_bin).unwrap_or_else(|e| panic!("{e:?}"));
        crate::test_support::run_isolated_test_with_path(
            "worktree_pr::tests::test_ensure_gh_available_missing_path_child_probe",
            &empty_bin,
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child process probe"]
    fn test_ensure_gh_available_missing_path_child_probe() {
        let result = ensure_gh_available();
        let Err(result_err) = result else {
            panic!("expected Err when gh is absent");
        };
        let err = result_err.to_string();
        assert!(
            err.to_lowercase().contains("gh"),
            "error should mention gh: {err}"
        );
        crate::test_support::report_isolated_test_probe();
    }

    /// Given: a `gh` binary that exits non-zero for --version (broken install)
    /// When: `ensure_gh_available` is called
    /// Then: returns Err with a message that mentions "gh"
    #[cfg(unix)]
    #[test]
    fn test_ensure_gh_available_fails_when_gh_exits_nonzero() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e:?}"));

        // Install a gh that always exits 1 (broken install simulation)
        {
            use std::fs;

            let script_path = bin_dir.join("gh");
            fs::write(&script_path, "#!/bin/sh\nexit 1\n").unwrap_or_else(|e| panic!("{e:?}"));
            let mut perms = fs::metadata(&script_path)
                .unwrap_or_else(|e| panic!("{e:?}"))
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).unwrap_or_else(|e| panic!("{e:?}"));
        }
        crate::test_support::run_isolated_test_with_path(
            "worktree_pr::tests::test_ensure_gh_available_nonzero_child_probe",
            &bin_dir,
        );
    }

    #[cfg(unix)]
    #[test]
    #[ignore = "child process probe"]
    fn test_ensure_gh_available_nonzero_child_probe() {
        let result = ensure_gh_available();
        let Err(result_err) = result else {
            panic!("expected Err when gh exits non-zero");
        };
        let err = result_err.to_string();
        assert!(
            err.to_lowercase().contains("gh"),
            "error should mention gh: {err}"
        );
        crate::test_support::report_isolated_test_probe();
    }

    // -- generate_pr_description cancellation ---------------------------------

    fn minimal_compiled_workflow(command: Vec<String>) -> CompiledWorkflow {
        use indexmap::IndexMap;
        use std::collections::HashMap;
        CompiledWorkflow {
            command,
            sdk: None,
            model: None,
            plan_model: None,
            advisor_model: None,
            subagent_model: None,
            env: HashMap::new(),
            plan_language: "English".to_string(),
            pr_language: "English".to_string(),
            commit_message_template: None,
            pr_body_template: None,
            mcp_servers: IndexMap::new(),
            create_pr: true,
            cleanup_after_pr: false,
            computer_use: false,
            permission: crate::config::PermissionMode::Full,
            disallowed_tools: Vec::new(),
            steps: IndexMap::new(),
            after_pr: IndexMap::new(),
            invocations: HashMap::new(),
            after_pr_invocations: HashMap::new(),
            step_to_invocation: HashMap::new(),
            after_pr_step_to_invocation: HashMap::new(),
        }
    }

    /// Given: a command-backend `CompiledWorkflow` with a blocking command, a pre-cancelled token
    /// When: `generate_pr_description` is called
    /// Then: returns `Err(Interrupted)` before the 5-second timeout
    ///
    /// If this test times out, the `cancel_token` is not forwarded to `PromptRun`
    /// inside `generate_pr_description`.
    #[cfg(unix)]
    #[tokio::test]
    async fn generate_pr_description_pre_cancelled_token_returns_interrupted() {
        use crate::cancellation::CancellationToken;
        use crate::error::CruiseError;

        let _guard = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let plan_path = tmp.path().join("plan.md");
        std::fs::write(&plan_path, "# Plan\n- step 1").unwrap_or_else(|e| panic!("{e:?}"));

        // Given: blocking command and pre-cancelled token
        let compiled = minimal_compiled_workflow(vec!["sleep".to_string(), "100".to_string()]);
        let mut vars = VariableStore::new("implement feature X".to_string());
        vars.set_named_file(crate::session::PLAN_VAR, plan_path);
        let token = CancellationToken::new();
        token.cancel();

        // When
        let timed = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            generate_pr_description(
                tmp.path(),
                None,
                &compiled,
                &mut vars,
                0,
                Some(&token),
                None,
            ),
        )
        .await;

        // Then: completes before timeout and propagates Interrupted
        assert!(
            timed.is_ok(),
            "timed out — cancel_token is not forwarded to PromptRun in generate_pr_description"
        );
        let result = timed.unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "expected Interrupted on cancellation, got {result:?}"
        );
    }

    /// Given: no cancel token and a fast command (cat)
    /// When: `generate_pr_description` is called
    /// Then: completes without hanging — baseline regression that None is an accepted value
    #[cfg(unix)]
    #[tokio::test]
    async fn generate_pr_description_no_token_completes_with_cat() {
        let _guard = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let plan_path = tmp.path().join("plan.md");
        std::fs::write(&plan_path, "# Plan\n- step 1").unwrap_or_else(|e| panic!("{e:?}"));

        let compiled = minimal_compiled_workflow(vec!["cat".to_string()]);
        let mut vars = VariableStore::new("implement feature X".to_string());
        vars.set_named_file(crate::session::PLAN_VAR, plan_path);

        // cat echoes the prompt; the function should complete without panicking.
        let _ =
            generate_pr_description(tmp.path(), None, &compiled, &mut vars, 0, None, None).await;
        // No assertion on values — only that the function accepts None and returns without hanging.
    }

    /// Given: a command backend and a temporary worktree path
    /// When: PR metadata generation runs
    /// Then: the command executes from that worktree rather than the process cwd
    #[cfg(unix)]
    #[tokio::test]
    async fn generate_pr_description_runs_in_worktree_directory() {
        let _guard = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let plan_path = tmp.path().join("plan.md");
        std::fs::write(&plan_path, "# Plan\n- step 1").unwrap_or_else(|e| panic!("{e:?}"));
        let cwd_path = tmp.path().join("cwd.txt");
        let compiled = minimal_compiled_workflow(vec![
            "sh".to_string(),
            "-c".to_string(),
            "pwd > \"$1\"; cat".to_string(),
            "_".to_string(),
            cwd_path.to_string_lossy().into_owned(),
        ]);
        let mut vars = VariableStore::new("implement feature X".to_string());
        vars.set_named_file(crate::session::PLAN_VAR, plan_path);

        let _ =
            generate_pr_description(tmp.path(), None, &compiled, &mut vars, 0, None, None).await;

        let expected = std::fs::canonicalize(tmp.path()).unwrap_or_else(|e| panic!("{e:?}"));
        let actual_path = std::fs::read_to_string(&cwd_path)
            .unwrap_or_else(|e| panic!("{e:?}"))
            .trim()
            .to_string();
        let actual = std::fs::canonicalize(actual_path).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(actual, expected);
    }

    /// Given: the SDK PR-metadata helper with a deterministic command executor
    /// When: it runs against a temporary worktree
    /// Then: its `PromptRun` uses that worktree as the command/agent directory
    #[cfg(unix)]
    #[tokio::test]
    async fn generate_pr_metadata_via_executor_runs_in_worktree_directory() {
        let _guard = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let cwd_path = tmp.path().join("sdk-cwd.txt");
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "pwd > \"$1\"; cat".to_string(),
            "_".to_string(),
            cwd_path.to_string_lossy().into_owned(),
        ];
        let executor = crate::executor::Executor::new(None, &command);
        let env = std::collections::HashMap::new();
        let mcp_servers = crate::config::McpServers::new();
        let spinner = crate::spinner::Spinner::start("test");

        let _ = generate_pr_metadata_via_executor(
            &executor,
            None,
            tmp.path(),
            "test prompt",
            None,
            0,
            &env,
            &mcp_servers,
            &spinner,
            None,
            None,
            crate::backend::jcode::SandboxAccess::default(),
        )
        .await;
        drop(spinner);

        let expected = std::fs::canonicalize(tmp.path()).unwrap_or_else(|e| panic!("{e:?}"));
        let actual_path = std::fs::read_to_string(&cwd_path)
            .unwrap_or_else(|e| panic!("{e:?}"))
            .trim()
            .to_string();
        let actual = std::fs::canonicalize(actual_path).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(actual, expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_worktree_without_branch_commits_completes_without_pr_processing() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        crate::test_support::init_git_repo(tmp.path());
        let plan_temp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let plan_path = plan_temp.path().join("plan.md");
        std::fs::write(&plan_path, "# Plan\n- no code changes").unwrap_or_else(|e| panic!("{e:?}"));

        let mut compiled = minimal_compiled_workflow(vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf description".to_string(),
        ]);
        compiled.model = Some(crate::config::ModelSpec::Single(
            "provider/pr-description-model:free:xhigh".to_string(),
        ));
        let mut vars = VariableStore::new("PR description logging task".to_string());
        vars.set_named_file(crate::session::PLAN_VAR, plan_path);
        let ctx = worktree::WorktreeContext {
            path: tmp.path().to_path_buf(),
            branch: "main".to_string(),
            original_dir: tmp.path().to_path_buf(),
            owns_branch: false,
        };
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let mut session = SessionState::new(
            "20260921070001".to_string(),
            tmp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: tmp.path().join("test.yaml"),
            },
            "PR description logging task".to_string(),
        );
        let (bin_dir, gh_log) = install_failing_gh_stub(plan_temp.path());
        let _path = crate::test_support::prepend_to_path(&bin_dir);

        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let logs_sink = std::sync::Arc::clone(&logs);
        let on_step_log = move |stream: &str, line: &str| {
            logs_sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!("{stream}:{line}"));
        };
        let processing_calls = std::sync::atomic::AtomicUsize::new(0);
        let on_pr_processing = || {
            processing_calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        };
        let result = handle_worktree_pr_with_checkpoint(
            &ctx,
            &compiled,
            &mut vars,
            &mut tracker,
            &mut session,
            0,
            0,
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            Some(&on_step_log),
            Some(&on_pr_processing),
            None,
            None,
            None,
            None,
            &|_, _| Ok(()),
        )
        .await;

        assert!(result.is_ok(), "clean worktree should complete: {result:?}");
        assert!(session.pr_url.is_none());
        assert_eq!(
            session.pr_skipped_reason,
            Some(crate::session::PrSkippedReason::NoCommits)
        );
        assert_eq!(
            processing_calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a clean branch should not enter PR processing"
        );
        assert!(
            logs.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty()
        );
        assert!(
            !gh_log.exists(),
            "clean branch should not call the forge CLI"
        );
    }

    #[tokio::test]
    async fn native_merge_opt_in_makes_prior_after_pr_errors_fatal_only_when_enabled() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "before-merge".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single("true".to_string())),
                timeout: Some("invalid-timeout".to_string()),
                ..Default::default()
            },
        );
        compiled.after_pr.insert(
            "squash-merge".to_string(),
            crate::config::StepConfig {
                flag: Some(crate::config::StringOrVec::Single("merge".to_string())),
                squash_merge: Some(true),
                ..Default::default()
            },
        );

        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let no_merge = crate::flags::FlagValues::new();
        let warned = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &no_merge,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;
        assert!(
            warned.is_ok(),
            "legacy after-pr failures should remain warning-only without merge opt-in: {warned:?}"
        );

        let merge_enabled = [("merge".to_string(), true)].into();
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let fatal = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &merge_enabled,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;
        assert!(
            matches!(fatal, Err(CruiseError::InvalidStepConfig(_))),
            "native merge opt-in must propagate preceding after-pr errors: {fatal:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn after_pr_does_not_hide_a_mixed_attempt_with_unknown_effects() -> Result<()> {
        let tmp = TempDir::new()?;
        let config = crate::config::WorkflowConfig::from_yaml(
            r#"
model:
  - {model: primary, command: [/bin/sh, -c, 'printf x >> attempted; echo HTTP 429 >&2; exit 1']}
  - {model: fallback, command: [/bin/sh, -c, 'touch fallback']}
steps:
  work:
    command: "true"
after-pr:
  finish:
    prompt: finish
    allow_commit: true
"#,
        )
        .unwrap_or_else(|error| panic!("parse after-PR fixture: {error}"));
        let compiled = crate::workflow::compile(config)?;
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let result = run_after_pr_steps_for_test(
            &compiled,
            &mut vars,
            &mut tracker,
            tmp.path(),
            &crate::option_handler::NoOpOptionHandler,
        )
        .await;
        let Err(error @ CruiseError::PromptReplayBlocked(_)) = result else {
            panic!("after-pr must return the blocked prompt failure: {result:?}");
        };
        assert!(error.to_string().contains("HTTP 429"), "{error}");
        assert_eq!(std::fs::read(tmp.path().join("attempted"))?, b"x");
        assert!(!tmp.path().join("fallback").exists());
        Ok(())
    }

    #[tokio::test]
    async fn required_bubblewrap_after_pr_config_error_is_fatal() {
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("{error:?}"));
        let mut compiled = minimal_compiled_workflow(vec!["echo".to_string()]);
        compiled.after_pr.insert(
            "required".to_string(),
            crate::config::StepConfig {
                prompt: Some("unused".to_string()),
                timeout: Some("invalid-timeout".to_string()),
                require_bubblewrap: true,
                ..Default::default()
            },
        );
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let flags = crate::flags::FlagValues::new();
        let result = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &flags,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::InvalidStepConfig(_))),
            "required Bubblewrap errors must be fatal: {result:?}"
        );
    }

    #[tokio::test]
    async fn after_pr_checkpoint_failure_is_fatal_before_effects() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "work".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single("touch ran".to_string())),
                ..Default::default()
            },
        );
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let result = run_after_pr_steps_with_checkpoint(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
            None,
            Some(AfterPrCheckpoint {
                execution_id: Some("execution"),
                resume: None,
            }),
            &|_, _| Err(CruiseError::Other("checkpoint failed".into())),
        )
        .await;
        assert!(result.is_err());
        assert!(!tmp.path().join("ran").exists());
    }

    #[tokio::test]
    async fn after_pr_missing_checkpoint_fails_before_effects() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "work".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single("touch ran".to_string())),
                ..Default::default()
            },
        );
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let path = tmp.path().join("missing.json");
        let result = run_after_pr_steps_with_checkpoint(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
            None,
            Some(AfterPrCheckpoint {
                execution_id: Some("execution"),
                resume: Some(AfterPrResume {
                    path: &path,
                    saved_step: None,
                    is_node_id: false,
                }),
            }),
            &|_, _| Ok(()),
        )
        .await;
        assert!(result.is_err());
        assert!(!tmp.path().join("ran").exists());
    }

    #[tokio::test]
    async fn after_pr_warning_stops_remaining_steps_without_merge() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "broken".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single("true".to_string())),
                timeout: Some("invalid-timeout".to_string()),
                ..Default::default()
            },
        );
        compiled.after_pr.insert(
            "later".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single(
                    "touch later".to_string(),
                )),
                ..Default::default()
            },
        );
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let result = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;

        assert!(
            result.is_ok(),
            "ordinary errors remain warnings: {result:?}"
        );
        assert!(
            !tmp.path().join("later").exists(),
            "warning must not continue the graph"
        );
    }

    #[tokio::test]
    async fn after_pr_cancellation_propagates_without_merge() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "work".to_string(),
            crate::config::StepConfig {
                command: Some(crate::config::StringOrVec::Single("touch ran".to_string())),
                ..Default::default()
            },
        );
        let token = CancellationToken::new();
        token.cancel();
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let result = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &crate::flags::NO_FLAGS,
            Some(&token),
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;

        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "cancellation must propagate: {result:?}"
        );
        assert!(
            !tmp.path().join("ran").exists(),
            "cancelled work must not run"
        );
    }

    #[tokio::test]
    async fn native_merge_requires_a_pr_context_before_calling_the_backend() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "squash-merge".to_string(),
            crate::config::StepConfig {
                flag: Some(crate::config::StringOrVec::Single("merge".to_string())),
                squash_merge: Some(true),
                ..Default::default()
            },
        );
        let mut vars = VariableStore::new("test".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let merge_enabled = [("merge".to_string(), true)].into();

        let result = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &merge_enabled,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;

        assert!(
            matches!(result, Err(CruiseError::SquashMergeFailed(_))),
            "merge must fail closed when the PR context is missing: {result:?}"
        );

        let invalid_cwd = tmp.path().join("not-a-worktree-directory");
        std::fs::write(&invalid_cwd, "not a directory").unwrap_or_else(|e| panic!("{e:?}"));
        let mut vars = VariableStore::new("test".to_string());
        vars.set_named_value(
            PR_URL_VAR,
            "https://github.com/owner/repo/pull/42".to_string(),
        );
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let result = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            &invalid_cwd,
            &[],
            &merge_enabled,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::SquashMergeFailed(_))),
            "merge must fail closed unless execution runs in a worktree directory: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_merge_without_flag_does_not_call_the_forge_cli() {
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        crate::test_support::init_git_repo(tmp.path());
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let gh_log = tmp.path().join("gh.log");
        let gh = bin_dir.join("gh");
        std::fs::write(
            &gh,
            format!("#!/bin/sh\nprintf called >> '{}'\n", gh_log.display()),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let mut permissions = std::fs::metadata(&gh)
            .unwrap_or_else(|e| panic!("{e:?}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&gh, permissions).unwrap_or_else(|e| panic!("{e:?}"));
        let _path = crate::test_support::prepend_to_path(&bin_dir);

        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.after_pr.insert(
            "squash-merge".to_string(),
            crate::config::StepConfig {
                flag: Some(crate::config::StringOrVec::Single("merge".to_string())),
                squash_merge: Some(true),
                ..Default::default()
            },
        );
        let mut vars = VariableStore::new("test".to_string());
        vars.set_named_value(
            PR_URL_VAR,
            "https://github.com/owner/repo/pull/42".to_string(),
        );
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());

        let result = run_after_pr_steps(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            tmp.path(),
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
        )
        .await;

        assert!(
            result.is_ok(),
            "merge-off after-pr action should skip: {result:?}"
        );
        assert!(
            !gh_log.exists(),
            "native merge must not contact the forge without merge opt-in"
        );
    }

    #[cfg(unix)]
    #[expect(
        clippy::too_many_lines,
        reason = "This test exercises the complete PR metadata abort path."
    )]
    #[tokio::test]
    async fn missing_jcode_model_for_pr_metadata_stops_before_pr_creation() {
        let _process = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = crate::test_support::set_fake_home(tmp.path());
        #[cfg(unix)]
        {
            let bin = tmp.path().join("bin");
            guards.push(crate::test_support::install_exiting_jcode_stub(&bin));
            let gh_log = tmp.path().join("gh-invocations.log");
            guards.push(crate::test_support::EnvGuard::set(
                "CRUISE_TEST_GH_LOG",
                &gh_log,
            ));
            crate::test_support::write_executable_script(
                &bin.join("gh"),
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then exit 0; fi\nprintf '%s\\n' \"$*\" >> \"$CRUISE_TEST_GH_LOG\"\nexit 1\n",
            );
        }
        guards.push(crate::test_support::EnvGuard::set(
            "JCODE_HOME",
            tmp.path().join("jcode-home"),
        ));
        guards.push(crate::test_support::EnvGuard::remove("JCODE_MODEL"));
        guards.extend(crate::test_support::clear_config_override_envs());
        let original_dir = tmp.path().join("original");
        let worktree_path = tmp.path().join("worktree");
        std::fs::create_dir_all(&original_dir).unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(&original_dir);
        crate::test_support::run_git_ok(
            tmp.path(),
            &[
                "clone",
                original_dir
                    .to_str()
                    .unwrap_or_else(|| panic!("non-UTF8 test path")),
                worktree_path
                    .to_str()
                    .unwrap_or_else(|| panic!("non-UTF8 test path")),
            ],
        );
        crate::test_support::run_git_ok(
            &worktree_path,
            &["config", "user.email", "test@example.com"],
        );
        crate::test_support::run_git_ok(&worktree_path, &["config", "user.name", "Test"]);
        crate::test_support::run_git_ok(&worktree_path, &["checkout", "-b", "cruise/test"]);
        let plan_path = worktree_path.join("plan.md");
        std::fs::write(&plan_path, "# Plan\n- implement the change")
            .unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::run_git_ok(&worktree_path, &["add", "plan.md"]);
        crate::test_support::run_git_ok(&worktree_path, &["commit", "-m", "worktree change"]);
        let mut compiled = minimal_compiled_workflow(Vec::new());
        compiled.sdk = Some("jcode".to_string());
        compiled.plan_model = Some(crate::config::ModelSpec::Single(
            "provider/planning-model".to_string(),
        ));
        let mut vars = VariableStore::new("PR metadata task".to_string());
        vars.set_named_file(crate::session::PLAN_VAR, plan_path);
        let ctx = worktree::WorktreeContext {
            path: worktree_path,
            branch: "cruise/test".to_string(),
            original_dir,
            owns_branch: true,
        };
        let mut tracker = FileTracker::with_root(ctx.path.clone());
        let mut session = SessionState::new(
            "pr-missing-model".to_string(),
            ctx.path.clone(),
            crate::session_config::SessionConfigRef::inline_snapshot(),
            "PR metadata task".to_string(),
        );
        let pr_created = std::sync::atomic::AtomicBool::new(false);
        let on_pr_created = |_: &SessionState| {
            pr_created.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        };

        let result = handle_worktree_pr_with_checkpoint(
            &ctx,
            &compiled,
            &mut vars,
            &mut tracker,
            &mut session,
            0,
            0,
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
            Some(&on_pr_created),
            None,
            None,
            None,
            &|_, _| Ok(()),
        )
        .await;

        assert!(
            matches!(&result, Err(CruiseError::PrPublicationFailed(message)) if message.contains("model")),
            "SDK metadata generation must report a publication error containing the model failure: {result:?}"
        );
        assert!(
            !pr_created.load(std::sync::atomic::Ordering::SeqCst),
            "PR creation must not be reached after metadata model validation fails"
        );
        #[cfg(unix)]
        assert!(
            !tmp.path().join("gh-invocations.log").exists(),
            "PR metadata model validation must stop before invoking the gh create command"
        );
        assert!(tmp.path().join(".config/cruise/default.yaml").is_file());
    }

    #[tokio::test]
    async fn missing_jcode_model_in_after_pr_steps_is_not_best_effort() {
        let _process = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = crate::test_support::set_fake_home(tmp.path());
        #[cfg(unix)]
        {
            let bin = tmp.path().join("bin");
            guards.push(crate::test_support::install_exiting_jcode_stub(&bin));
        }
        guards.push(crate::test_support::EnvGuard::set(
            "JCODE_HOME",
            tmp.path().join("jcode-home"),
        ));
        guards.push(crate::test_support::EnvGuard::remove("JCODE_MODEL"));
        guards.extend(crate::test_support::clear_config_override_envs());
        let config = crate::config::WorkflowConfig::from_yaml(
            "sdk: jcode\nsteps:\n  main:\n    command: echo done\nafter-pr:\n  final-check:\n    prompt: verify the change\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        let compiled = crate::workflow::compile(config).unwrap_or_else(|error| panic!("{error}"));
        let mut vars = VariableStore::new("after-pr task".to_string());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());

        let result = run_after_pr_steps_for_test(
            &compiled,
            &mut vars,
            &mut tracker,
            tmp.path(),
            &crate::option_handler::NoOpOptionHandler,
        )
        .await;

        assert!(
            matches!(result, Err(CruiseError::MissingJcodeModel(_))),
            "after-pr must propagate a missing-model error instead of warning and succeeding: {result:?}"
        );
        assert!(tmp.path().join(".config/cruise/default.yaml").is_file());
    }
}

#[cfg(test)]
mod aborted_conflict_resume_tests {
    use std::path::Path;

    use crate::file_tracker::FileTracker;
    use crate::host_sync::tests::{conflict_fixture, git_ok};
    use crate::variable::VariableStore;

    use super::{AfterPrCheckpoint, AfterPrResume, run_after_pr_steps_with_checkpoint};

    /// Resume a checkpoint saved at the conflict-commit step and return the step order.
    async fn resume_from_conflict_commit(repo: &Path, plan: &Path) -> Vec<String> {
        let log = plan.with_file_name("order.log");
        let yaml = format!(
            "command: [echo]\nsteps:\n  main:\n    command: 'true'\nafter-pr:\n  sync-base:\n    command: 'echo sync >> {log} # {{cruise.bin}} internal sync-base'\n  push-after-sync:\n    env:\n      CRUISE_SYNC_PLAN: \"{{plan}}\"\n    command: 'echo push >> {log} # {{cruise.bin}} internal finish-conflict-commit'\n",
            log = log.display()
        );
        let compiled = crate::workflow::compile(
            crate::config::WorkflowConfig::from_yaml(&yaml)
                .unwrap_or_else(|error| panic!("parse workflow: {error}")),
        )
        .unwrap_or_else(|error| panic!("compile workflow: {error}"));
        let mut graph = crate::graph::build_graph(&compiled.to_after_pr_compiled(), 10)
            .unwrap_or_else(|error| panic!("build graph: {error}"));
        let push = graph
            .first_node_for_step("push-after-sync")
            .cloned()
            .unwrap_or_else(|| panic!("push node"));
        graph.state.current = Some(push.clone());
        graph.state.execution_id = Some("exec".into());
        let checkpoint = plan.with_file_name("after-pr-dag.json");
        crate::graph::persistence::save_graph(&graph, &checkpoint)
            .unwrap_or_else(|error| panic!("save checkpoint: {error}"));

        let mut vars = VariableStore::new("task".into());
        vars.set_named_file("plan", plan.to_path_buf());
        let mut tracker = FileTracker::with_root(repo.to_path_buf());
        run_after_pr_steps_with_checkpoint(
            &compiled,
            None,
            &mut vars,
            &mut tracker,
            10,
            0,
            repo,
            &[],
            &crate::flags::NO_FLAGS,
            None,
            &crate::option_handler::NoOpOptionHandler,
            None,
            None,
            None,
            Some(AfterPrCheckpoint {
                execution_id: Some("exec"),
                resume: Some(AfterPrResume {
                    path: &checkpoint,
                    saved_step: Some(&push),
                    is_node_id: true,
                }),
            }),
            &|_, _| Ok(()),
        )
        .await
        .unwrap_or_else(|error| panic!("resume after-pr: {error}"));
        // Windows `cmd` echoes the trailing `# ...` marker too, so keep only the first word.
        std::fs::read_to_string(&log)
            .unwrap_or_else(|error| panic!("read order: {error}"))
            .lines()
            .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn resume_after_aborted_conflict_restarts_at_base_sync() {
        let fixture = conflict_fixture();
        git_ok(&fixture.repo, &["merge", "--abort"]);

        let order = resume_from_conflict_commit(&fixture.repo, &fixture.plan).await;

        assert_eq!(order, ["sync", "push"]);
    }

    #[tokio::test]
    async fn resume_with_active_conflict_merge_keeps_the_saved_step() {
        let fixture = conflict_fixture();

        let order = resume_from_conflict_commit(&fixture.repo, &fixture.plan).await;

        assert_eq!(order, ["push"]);
    }
}
