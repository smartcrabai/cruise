//! Client-neutral application facade shared by the CLI and `WebUI`.
//!
//! This module deliberately owns operation claims, prompt request identity, and
//! the neutral event vocabulary. Presentation adapters only translate these
//! types into their own channels and widgets.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use futures::FutureExt;
use opentelemetry::trace::FutureExt as OtelFutureExt;
use serde::{Deserialize, Serialize};
use std::io::{Read, Seek, SeekFrom};
use uuid::Uuid;

use crate::ask_handler::AskHandler;
use crate::backend::jcode::step_conversation;
use crate::cancellation::CancellationToken;
use crate::error::{CruiseError, Result};
use crate::new_session_draft::NewSessionDraft;
use crate::new_session_history::{HistoryScope, NewSessionHistory};
use crate::option_handler::OptionHandler;
use crate::session::{SessionManager, SessionPhase, SessionState, WorkspaceMode};
use crate::session_config::SessionConfigRef;
use crate::session_edit::{CurrentStepUpdate, SessionSettingsUpdate};
use crate::step::{OptionChoice, option::OptionResult};
mod plan;
pub use plan::{ApproveRequest, PlanStart};
mod exec;
mod list;
pub use exec::ExecStartRequest;
mod quint;
mod run;
pub use run::{InstructionHistoryEntry, RunAllRequest, TellReceipt, TellRequest};

/// Operation kinds protected by the process-local claim registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OperationKind {
    Generate,
    Fix,
    Ask,
    Replan,
    Run,
    CreatePr,
    BatchQueued,
    BatchRun,
    Mutate,
    Verify,
}

impl OperationKind {
    fn keeps_saved_plan(self) -> bool {
        matches!(self, Self::Ask | Self::Verify)
    }
}

fn execution_kind(operation: OperationKind) -> &'static str {
    match operation {
        OperationKind::Generate => "generate",
        OperationKind::Fix => "fix",
        OperationKind::Ask => "ask",
        OperationKind::Replan => "replan",
        OperationKind::Run | OperationKind::BatchRun => "run",
        OperationKind::CreatePr => "create_pr",
        OperationKind::BatchQueued => "batch_queued",
        OperationKind::Mutate => "mutate",
        OperationKind::Verify => "verify",
    }
}

fn finish_session_operation(
    operation: crate::telemetry::Operation,
    result: &Result<SessionState>,
    unresolved_failed_steps: bool,
) {
    match result {
        Err(_) => operation.finish_result(result),
        Ok(state) if unresolved_failed_steps && matches!(&state.phase, SessionPhase::Completed) => {
            operation.set_error_type("step_failed");
            operation.finish("failed");
        }
        Ok(state) => match &state.phase {
            SessionPhase::Failed(_) => {
                operation.set_error_type("step_failed");
                operation.finish("error");
            }
            SessionPhase::PrFailed(_) => {
                operation.set_error_type("pr_publication_failed");
                operation.finish("error");
            }
            SessionPhase::Suspended => operation.finish("cancelled"),
            _ => operation.finish("success"),
        },
    }
}

/// Stable stream names used by plan and run events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventStream {
    Stdout,
    Stderr,
    Info,
}

/// Serializable description of an option exposed to clients. `next_step` is
/// retained so clients can submit a validated `OptionResult` without parsing
/// workflow configuration themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OptionChoiceKind {
    Selector,
    TextInput,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionChoicePayload {
    pub label: String,
    pub kind: OptionChoiceKind,
    pub next_step: Option<String>,
}

/// A single client-neutral event vocabulary shared by the CLI and `WebUI`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "event",
    content = "data",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ApplicationEvent {
    PlanStarted {
        session_id: String,
        operation: OperationKind,
    },
    PlanChunk {
        session_id: String,
        stream: EventStream,
        text: String,
    },
    AskUserRequired {
        session_id: String,
        request_id: String,
        question: String,
    },
    PlanFinished {
        session_id: String,
        phase: String,
    },
    PlanFailed {
        session_id: String,
        error: String,
    },
    PlanCancelled {
        session_id: String,
    },
    RunStarted {
        session_id: String,
    },
    RunPhase {
        session_id: String,
        phase: String,
    },
    StepStarted {
        session_id: String,
        step: String,
    },
    OptionRequired {
        session_id: String,
        request_id: String,
        prompt: String,
        choices: Vec<OptionChoicePayload>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        has_image: bool,
    },
    PrCreated {
        session_id: String,
        url: String,
    },
    RunFinished {
        session_id: String,
        phase: String,
    },
    RunFailed {
        session_id: String,
        error: String,
    },
    RunCancelled {
        session_id: String,
    },
    BatchStarted {
        total: usize,
        parallelism: usize,
    },
    BatchTotalChanged {
        total: usize,
    },
    BatchSessionStarted {
        id: String,
    },
    AutoRequeued {
        session_id: String,
        attempt: u32,
        max_attempts: u32,
        error: String,
    },
    BatchSessionFinished {
        id: String,
        phase: String,
        error: Option<String>,
    },
    BatchFinished {
        cancelled: bool,
    },
    BatchFailed {
        error: String,
    },
    LogChunk {
        session_id: Option<String>,
        stream: EventStream,
        text: String,
        batch: bool,
    },
}

/// Separate output stream for potentially high-volume logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEvent {
    pub session_id: Option<String>,
    pub stream: EventStream,
    pub text: String,
    pub batch: bool,
}

/// Reliable control event sink used by both interactive clients.
pub trait ApplicationEventSink: Send + Sync {
    /// Deliver one control event, returning an error if the receiver is gone.
    ///
    /// # Errors
    ///
    /// Returns an error when the receiver cannot accept the event.
    fn send(&self, event: ApplicationEvent) -> Result<()>;
    /// Called after an operation root is exported, before its terminal event is released.
    ///
    /// # Errors
    ///
    /// Returns an error when the terminal event cannot be delivered.
    fn operation_finished(&self, _session_id: &str) -> Result<()> {
        Ok(())
    }
}

impl<F> ApplicationEventSink for F
where
    F: Fn(ApplicationEvent) -> Result<()> + Send + Sync,
{
    fn send(&self, event: ApplicationEvent) -> Result<()> {
        self(event)
    }
}

/// Optional bounded log sink. Implementations should use `try_send` and
/// increment their own dropped counter when the queue is full.
pub trait LogSink: Send + Sync {
    fn try_send(&self, event: LogEvent) -> bool;
}
impl LogSink for crate::session::SessionLogger {
    fn try_send(&self, event: LogEvent) -> bool {
        let stream = match event.stream {
            EventStream::Stdout => "stdout",
            EventStream::Stderr => "stderr",
            EventStream::Info => "info",
        };
        self.write(&format!("[{stream}] {}", event.text));
        true
    }
}

/// A process-local identity-safe claim for one session operation.
pub struct OperationClaim {
    runtime: Arc<ApplicationRuntime>,
    session_id: String,
    identity: u64,
    token: CancellationToken,
}

impl std::fmt::Debug for OperationClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OperationClaim")
            .field("session_id", &self.session_id)
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl OperationClaim {
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }
    #[must_use]
    pub fn identity(&self) -> u64 {
        self.identity
    }
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    fn pause_requested(&self) -> bool {
        self.runtime
            .pause_requested(&self.session_id, self.identity)
    }

    fn promote_to_batch_run(&self) -> bool {
        self.runtime
            .promote_batch_claim(&self.session_id, self.identity)
    }
}

impl Drop for OperationClaim {
    fn drop(&mut self) {
        self.runtime.release_claim(&self.session_id, self.identity);
    }
}

struct ClaimRecord {
    identity: u64,
    operation: OperationKind,
    token: CancellationToken,
    terminal: bool,
    pause_requested: bool,
    model_fix: Option<ModelFix>,
}

/// Open while a run works on final-check mismatches: a person may then stop that work and
/// have the model fixed instead. Only the run that opened it acts on the request, after
/// its own agent has stopped, so two agents never work at once.
struct ModelFix {
    token: CancellationToken,
    requested: bool,
    /// The check has passed, so there is nothing left to choose.
    closed: bool,
}
struct PendingRequest {
    session_id: String,
    claim_identity: u64,
    kind: PendingKind,
    choices: Option<Vec<OptionChoicePayload>>,
    question: Option<String>,
    image: Option<crate::quint_workflow::Image>,
    image_served: bool,
    sender: mpsc::Sender<PromptResponse>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Ask,
    Option,
}

enum PromptResponse {
    Ask(String),
    Option(OptionResult),
}

/// Shared process runtime. It is the sole owner of claims, cancellation
/// handles, prompt requests, and the one active Run All claim.
pub struct ApplicationRuntime {
    manager: SessionManager,
    claims: Mutex<HashMap<String, ClaimRecord>>,
    pending: Mutex<HashMap<String, PendingRequest>>,
    batch: Mutex<Option<(u64, CancellationToken)>>,
    /// Serializes cancellation with terminal state commits. A successful
    /// terminal commit marks its claim terminal while holding this gate, so a
    /// late cancellation cannot turn a committed operation into Cancelled.
    commit_gate: Mutex<()>,
    next_identity: AtomicU64,
    shutting_down: AtomicBool,
}

impl std::fmt::Debug for ApplicationRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplicationRuntime").finish_non_exhaustive()
    }
}

fn option_choice_payload(choice: &OptionChoice) -> OptionChoicePayload {
    match choice {
        OptionChoice::Selector { label, next } => OptionChoicePayload {
            label: label.clone(),
            kind: OptionChoiceKind::Selector,
            next_step: next.clone(),
        },
        OptionChoice::TextInput { label, next } => OptionChoicePayload {
            label: label.clone(),
            kind: OptionChoiceKind::TextInput,
            next_step: next.clone(),
        },
    }
}

fn read_optional_snapshot(path: &std::path::Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CruiseError::Other(format!(
            "failed to snapshot {}: {error}",
            path.display()
        ))),
    }
}
fn read_log_tail(path: &std::path::Path, limit: usize) -> std::io::Result<String> {
    if limit == 0 {
        return Ok(String::new());
    }
    let mut file = std::fs::File::open(path)?;
    let mut position = file.seek(SeekFrom::End(0))?;
    let mut newline_count = 0usize;
    let mut chunks = Vec::new();
    let mut buffer = [0_u8; 8192];
    while position > 0 && newline_count <= limit {
        let start = position.saturating_sub(buffer.len() as u64);
        file.seek(SeekFrom::Start(start))?;
        let chunk_len = usize::try_from(position - start).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "log chunk is too large")
        })?;
        let read = file.read(&mut buffer[..chunk_len])?;
        if read == 0 {
            break;
        }
        for byte in &buffer[..read] {
            if *byte == b'\n' {
                newline_count += 1;
            }
        }
        chunks.push(buffer[..read].to_vec());
        position = start;
    }
    chunks.reverse();
    let size = chunks.iter().map(Vec::len).sum();
    let mut bytes = Vec::with_capacity(size);
    for chunk in chunks {
        bytes.extend_from_slice(&chunk);
    }
    let start = if position > 0 {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1)
    } else {
        0
    };
    let text = String::from_utf8_lossy(&bytes[start..]);
    let mut lines = text.lines().rev().take(limit).collect::<Vec<_>>();
    lines.reverse();
    Ok(lines.join("\n"))
}
fn cleanup_new_execution_workspace(
    manager: &SessionManager,
    state: &mut SessionState,
    workspace: &crate::workspace::ExecutionWorkspace,
    repo_clone_created: bool,
) -> Result<()> {
    if state.managed_child.is_some() {
        return Ok(());
    }
    if let crate::workspace::ExecutionWorkspace::Worktree { ctx, reused } = workspace
        && !*reused
        && let Err(error) = crate::worktree::cleanup_worktree(ctx)
    {
        if !ctx.path.is_dir() {
            state.worktree_path = None;
        }
        return Err(error);
    }
    if repo_clone_created {
        let clone_path = manager.clones_dir().join(&state.id);
        if clone_path.exists() {
            std::fs::remove_dir_all(clone_path)?;
        }
    }
    if let crate::workspace::ExecutionWorkspace::Worktree { reused, .. } = workspace
        && !*reused
    {
        state.worktree_path = None;
        state.worktree_branch = None;
    }
    Ok(())
}
fn log_execution_workspace_cleanup_failure(
    manager: &SessionManager,
    id: &str,
    error: &CruiseError,
) {
    crate::session::SessionLogger::new(manager.run_log_path(id)).write(&format!(
        "warning: failed to clean up execution workspace: {error}"
    ));
}

fn log_persistence_failure_and_return_original(
    manager: &SessionManager,
    id: &str,
    context: &str,
    persistence_error: &CruiseError,
    original_error: CruiseError,
) -> CruiseError {
    crate::session::SessionLogger::new(manager.run_log_path(id))
        .write(&format!("warning: {context}: {persistence_error}"));
    original_error
}

fn request_working_dir(request: &NewSessionRequest) -> Result<PathBuf> {
    if let Some(context) = request.context.as_ref()
        && !context.cwd.as_os_str().is_empty()
    {
        return Ok(context.cwd.clone());
    }
    webui_working_dir()
}

fn webui_working_dir() -> Result<PathBuf> {
    if let Some(home) = home::home_dir().filter(|home| home.is_dir()) {
        return Ok(home);
    }
    crate::paths::data_dir()
}

fn resolve_request_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn resolve_config_request_path(path: &Path, cwd: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let expanded = crate::new_session_history::expand_tilde(&path.to_string_lossy());
    if expanded == crate::new_session_history::BUILTIN_CONFIG_KEY
        || expanded.starts_with(crate::resolver::BUILTIN_SELECTOR_PREFIX)
    {
        PathBuf::from(expanded)
    } else {
        resolve_request_path(Path::new(&expanded), cwd)
    }
}

fn resolve_new_session_task(
    request: &mut NewSessionRequest,
    repo: Option<&str>,
) -> Result<crate::issue_input::ResolvedTaskInput> {
    if request.issue_number.is_some()
        || request.pr_target.is_some()
        || !request.issue_images.is_empty()
    {
        let images = request
            .issue_images
            .drain(..)
            .map(|image| {
                let extension = match image.extension.as_str() {
                    "png" => "png",
                    "jpg" | "jpeg" => "jpg",
                    "gif" => "gif",
                    "webp" => "webp",
                    _ => {
                        return Err(CruiseError::Other(format!(
                            "unsupported issue image extension: {}",
                            image.extension
                        )));
                    }
                };
                Ok(crate::issue_images::DownloadedImage {
                    extension,
                    bytes: image.bytes,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok(crate::issue_input::ResolvedTaskInput {
            text: request.input.clone(),
            issue_number: request.issue_number,
            images,
        });
    }
    let cwd = request_working_dir(request)?;
    let issue_dir = if request.base_dir.as_os_str().is_empty() {
        cwd
    } else {
        resolve_request_path(&request.base_dir, &cwd)
    };
    crate::issue_input::resolve_task_input(
        &request.input,
        None,
        repo,
        &issue_dir,
        &crate::issue_input::GhGithub,
    )
}

fn create_session_inner(
    manager: &SessionManager,
    mut request: NewSessionRequest,
    id: &str,
) -> Result<SessionState> {
    if request.config_path.is_some() && request.config_yaml.is_some() {
        return Err(CruiseError::Other(
            "config_path and config_yaml cannot both be provided".to_string(),
        ));
    }
    // CLI plan commands choose skips at approval, not during session creation.
    let preserve_existing_skips = request.context.is_some();
    let repo = request
        .repo
        .as_deref()
        .map(str::trim)
        .filter(|repo| !repo.is_empty())
        .map(ToString::to_string);
    if let Some(repo) = &repo {
        crate::repo_clone::validate_repo_spec(repo)?;
    }
    let request_cwd = request_working_dir(&request)?;
    let task = resolve_new_session_task(&mut request, repo.as_deref())?;
    let base_dir = new_session_base_dir(manager, &request, id, repo.as_deref())?;
    let pr_target = match request.pr_target.as_ref() {
        Some(target) => {
            if request
                .pr_number
                .is_some_and(|number| number != target.number)
            {
                return Err(CruiseError::Other(
                    "pull request number does not match resolved pull request".to_string(),
                ));
            }
            Some(target.clone())
        }
        None => request
            .pr_number
            .map(|number| {
                crate::pr_review_fix::resolve_pr_target_in_dir(
                    number,
                    repo.as_deref(),
                    Some(&base_dir),
                )
            })
            .transpose()?,
    };
    let ResolvedNewSessionConfig {
        requested,
        config_ref,
        config,
        skipped_steps,
    } = resolve_new_session_config(
        &mut request,
        &request_cwd,
        repo.as_deref(),
        &base_dir,
        pr_target.is_some(),
    )?;
    let task_text = task.text;
    let mut state =
        SessionState::new_draft(id.to_string(), base_dir, config_ref, task_text.clone());
    state.issue_number = task.issue_number;
    state.workspace_mode = request.workspace_mode;
    state.allow_dirty_working_tree = request.allow_dirty_working_tree;
    state.forge = match repo.as_deref() {
        Some(repo) => Some(crate::forge::resolve_repo_locator_env(repo)?.kind),
        None => None,
    };
    state.repo = repo;
    state.skipped_steps = skipped_steps;
    state.flags = request.flags;
    state.trust_workspace = request.trust_workspace;
    if let Some(target) = pr_target {
        let plan = if request.pr_target.is_some() {
            task_text
        } else {
            crate::pr_review_fix::plan_text(&target, &request.input)
        };
        state.title = plan
            .lines()
            .next()
            .map(|line| line.trim_start_matches("# ").to_string());
        state.pr_url = Some(target.url.clone());
        state.pr_target = Some(target);
        state.workspace_mode = WorkspaceMode::Worktree;
        state.mark_input_as_plan();
        state.phase = SessionPhase::AwaitingApproval;
        manager.create_with_config(&state, &config)?;
        std::fs::write(state.plan_path(&manager.sessions_dir()), plan)?;
    } else {
        manager.create_with_config(&state, &config)?;
    }
    persist_new_session_attachments(
        manager,
        &mut state,
        &request_cwd,
        &request.attachments,
        &task.images,
    )?;
    manager.save(&state)?;
    record_new_session_history(&state, &request.input, requested, preserve_existing_skips);
    Ok(state)
}

fn persist_new_session_attachments(
    manager: &SessionManager,
    state: &mut SessionState,
    request_cwd: &Path,
    attachment_paths: &[PathBuf],
    issue_images: &[crate::issue_images::DownloadedImage],
) -> Result<()> {
    let attachments = attachment_paths
        .iter()
        .map(|path| resolve_request_path(path, request_cwd))
        .collect::<Vec<_>>();
    let session_dir = manager.sessions_dir().join(&state.id);
    state.attachments = crate::attachments::store_downloaded_images(&session_dir, issue_images)?;
    state
        .attachments
        .extend(crate::attachments::copy_images_into_session(
            &session_dir,
            &attachments,
        )?);
    Ok(())
}

struct ResolvedNewSessionConfig {
    requested: Option<String>,
    config_ref: SessionConfigRef,
    config: crate::config::WorkflowConfig,
    skipped_steps: Vec<String>,
}

fn resolve_new_session_config(
    request: &mut NewSessionRequest,
    request_cwd: &Path,
    repo: Option<&str>,
    base_dir: &Path,
    has_pr_target: bool,
) -> Result<ResolvedNewSessionConfig> {
    let requested = request
        .config_path
        .as_ref()
        .map(|path| resolve_config_request_path(path, request_cwd))
        .map(|path| path.to_string_lossy().into_owned())
        .filter(|path| !path.trim().is_empty())
        .or_else(|| {
            (has_pr_target && request.config_yaml.is_none())
                .then(|| crate::pr_review_fix::BUILTIN_SELECTOR.to_string())
        });
    let (yaml, source, config_ref) = if let Some(raw) = request.config_yaml.as_deref() {
        let source = crate::resolver::ConfigSource::Inline;
        (raw.to_string(), source, SessionConfigRef::inline_snapshot())
    } else {
        let (yaml, source) = if request.context.is_some() {
            crate::resolver::resolve_config_in_client_context(requested.as_deref(), base_dir)?
        } else {
            crate::resolver::resolve_config_in_dir(requested.as_deref(), base_dir)?
        };
        let config_ref = SessionConfigRef::from_source(&source, repo.map(|_| base_dir))?;
        (yaml, source, config_ref)
    };
    let project_dir = (repo.is_none() || config_ref.live_path().is_none()).then_some(base_dir);
    let config_env = request
        .context
        .as_ref()
        .map_or(crate::config::ConfigEnv::Process, |context| {
            crate::config::ConfigEnv::Snapshot(&context.config_env)
        });
    let config = crate::resolver::resolve_workflow_config_with_env(
        &yaml,
        &source,
        base_dir,
        project_dir,
        config_env,
    )?;
    if has_pr_target {
        crate::pr_review_fix::validate_workflow(&config)?;
    }
    let requested_skips = std::mem::take(&mut request.skipped_steps);
    let skipped_steps = if repo.is_some() && config_ref.is_snapshot() {
        filter_skipped_steps(&config, requested_skips)?
    } else {
        requested_skips
    };
    crate::flags::validate_names(&config, &request.flags)?;
    let mut nodes = crate::workflow::list_skippable_steps(&config)?;
    nodes.extend(crate::workflow::list_skippable_after_pr_steps(&config)?);
    let skipped_steps = crate::flags::drop_disabled_skips(skipped_steps, &nodes, &request.flags);
    Ok(ResolvedNewSessionConfig {
        requested,
        config_ref,
        config,
        skipped_steps,
    })
}
fn new_session_base_dir(
    manager: &SessionManager,
    request: &NewSessionRequest,
    id: &str,
    repo: Option<&str>,
) -> Result<PathBuf> {
    if let Some(repo) = repo {
        let clone_path = manager.clones_dir().join(id);
        crate::repo_clone::clone_repo(repo, &clone_path)?;
        Ok(clone_path)
    } else {
        let cwd = request_working_dir(request)?;
        if request.base_dir.as_os_str().is_empty() {
            Ok(cwd)
        } else {
            Ok(resolve_request_path(&request.base_dir, &cwd))
        }
    }
}

fn record_new_session_history(
    state: &SessionState,
    input: &str,
    requested: Option<String>,
    preserve_existing_skips: bool,
) {
    let resolved_config_key = state
        .config
        .stable_identity(state.repo.as_deref(), &state.id);
    NewSessionHistory::update_best_effort(|history| {
        let base_dir = state.base_dir.to_string_lossy();
        let scope = state.repo.as_deref().map_or(
            HistoryScope::Directory(base_dir.as_ref()),
            HistoryScope::Repo,
        );
        // Preserve those defaults for CLI sessions; an empty WebUI selection is explicit.
        let skipped_steps = if preserve_existing_skips && state.skipped_steps.is_empty() {
            history
                .latest_entry_for_scope(scope, &resolved_config_key)
                .map_or_else(Vec::new, |entry| entry.skipped_steps.clone())
        } else {
            state.skipped_steps.clone()
        };
        history.record_selection(crate::new_session_history::NewSessionHistoryEntry {
            selected_at: crate::session::current_iso8601(),
            input: input.trim().to_string(),
            requested_config_path: requested,
            working_dir: if state.repo.is_some() {
                String::new()
            } else {
                state.base_dir.to_string_lossy().into_owned()
            },
            repo: state.repo.clone(),
            resolved_config_key,
            skipped_steps,
        });
    });
}

fn filter_skipped_steps(
    config: &crate::config::WorkflowConfig,
    skipped_steps: Vec<String>,
) -> Result<Vec<String>> {
    let mut available = std::collections::HashSet::new();
    collect_skippable_step_ids(
        &crate::workflow::list_skippable_steps(config)?,
        &mut available,
    );
    collect_skippable_step_ids(
        &crate::workflow::list_skippable_after_pr_steps(config)?,
        &mut available,
    );
    Ok(skipped_steps
        .into_iter()
        .filter(|step| available.contains(step))
        .collect())
}

fn collect_skippable_step_ids(
    nodes: &[crate::workflow::SkippableStepNode],
    ids: &mut std::collections::HashSet<String>,
) {
    for node in nodes {
        ids.insert(node.id.clone());
        collect_skippable_step_ids(&node.children, ids);
    }
}

impl ApplicationRuntime {
    #[must_use]
    pub fn new(manager: SessionManager) -> Self {
        Self {
            manager,
            claims: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            batch: Mutex::new(None),
            commit_gate: Mutex::new(()),
            next_identity: AtomicU64::new(1),
            shutting_down: AtomicBool::new(false),
        }
    }

    /// Cancel every active operation and refuse new ones.
    #[must_use]
    pub fn begin_shutdown(&self) -> usize {
        let ids: Vec<String> = {
            let claims = self
                .claims
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.shutting_down.store(true, Ordering::Release);
            claims.keys().cloned().collect()
        };
        let batch = usize::from(self.cancel_batch(None));
        let sessions = ids
            .iter()
            .filter(|id| self.cancel_session_with_pause(id.as_str(), false))
            .count();
        batch + sessions
    }

    /// Whether no session claim and no batch claim is held.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        let claims_empty = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty();
        let batch_empty = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none();
        claims_empty && batch_empty
    }

    /// Count active per-session operations for daemon status reporting.
    #[must_use]
    pub fn active_operations(&self) -> usize {
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// The sessions with an active operation and what each of them does, by session ID.
    pub(crate) fn active_sessions(&self) -> Vec<(String, &'static str)> {
        let mut sessions: Vec<_> = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .map(|(id, record)| (id.clone(), execution_kind(record.operation)))
            .collect();
        sessions.sort_unstable();
        sessions
    }

    /// Begin one session operation. A duplicate never replaces the owner.
    ///
    /// # Errors
    ///
    /// Returns [`CruiseError::Busy`] when the session already has an active
    /// operation claim.
    pub fn try_begin(
        self: &Arc<Self>,
        session_id: impl Into<String>,
        operation: OperationKind,
    ) -> Result<OperationClaim> {
        let session_id = session_id.into();
        self.ensure_not_managed(&session_id)?;
        self.try_begin_unchecked(session_id, operation)
    }

    /// Acquire a claim only when the persisted attempt has the expected owner.
    pub(crate) fn try_begin_managed(
        self: &Arc<Self>,
        session_id: &str,
        owner: &crate::session::ManagedChildOwner,
        operation: OperationKind,
    ) -> Result<OperationClaim> {
        self.ensure_managed_owner(session_id, owner)?;
        self.try_begin_unchecked(session_id.to_owned(), operation)
    }

    fn ensure_managed_owner(
        &self,
        session_id: &str,
        owner: &crate::session::ManagedChildOwner,
    ) -> Result<()> {
        if self.manager.load(session_id)?.managed_child.as_ref() != Some(owner) {
            return Err(CruiseError::Other(format!(
                "session {session_id} has a different Manager owner"
            )));
        }
        Ok(())
    }

    pub(crate) fn pause_managed(
        &self,
        session_id: &str,
        owner: &crate::session::ManagedChildOwner,
    ) -> Result<bool> {
        self.ensure_managed_owner(session_id, owner)?;
        Ok(self.cancel_session_with_pause(session_id, true))
    }

    pub(crate) fn respond_to_managed_ask(
        &self,
        session_id: &str,
        owner: &crate::session::ManagedChildOwner,
        request_id: &str,
        answer: String,
    ) -> Result<()> {
        self.ensure_managed_owner(session_id, owner)?;
        self.respond(
            session_id,
            request_id,
            PendingKind::Ask,
            PromptResponse::Ask(answer),
        )
    }

    pub(crate) fn respond_to_managed_option(
        &self,
        session_id: &str,
        owner: &crate::session::ManagedChildOwner,
        request_id: &str,
        result: OptionResult,
    ) -> Result<()> {
        self.ensure_managed_owner(session_id, owner)?;
        self.respond(
            session_id,
            request_id,
            PendingKind::Option,
            PromptResponse::Option(result),
        )
    }

    fn ensure_not_managed(&self, session_id: &str) -> Result<()> {
        let session_dir = self.manager.sessions_dir().join(session_id);
        if session_dir.join("manager-owner.json").exists() {
            return Err(CruiseError::Other(format!(
                "session {session_id} is owned by a Manager goal"
            )));
        }
        let state_path = session_dir.join("state.json");
        if !state_path.exists() {
            return Ok(());
        }
        if self.manager.load(session_id)?.managed_child.is_some() {
            return Err(CruiseError::Other(format!(
                "session {session_id} is owned by a Manager goal"
            )));
        }
        Ok(())
    }

    fn try_begin_unchecked(
        self: &Arc<Self>,
        session_id: String,
        operation: OperationKind,
    ) -> Result<OperationClaim> {
        let identity = self.next_identity.fetch_add(1, Ordering::Relaxed);
        let token = CancellationToken::new();
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(CruiseError::Interrupted);
        }
        if claims.contains_key(&session_id) {
            return Err(CruiseError::Busy(format!(
                "session {session_id} is already busy"
            )));
        }
        claims.insert(
            session_id.clone(),
            ClaimRecord {
                identity,
                operation,
                token: token.clone(),
                terminal: false,
                pause_requested: false,
                model_fix: None,
            },
        );
        Ok(OperationClaim {
            runtime: Arc::clone(self),
            session_id,
            identity,
            token,
        })
    }

    fn release_claim(&self, session_id: &str, identity: u64) {
        let removed = {
            let mut claims = self
                .claims
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if claims
                .get(session_id)
                .is_some_and(|record| record.identity == identity)
            {
                claims.remove(session_id);
                true
            } else {
                false
            }
        };
        if removed {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.retain(|_, request| {
                !(request.session_id == session_id && request.claim_identity == identity)
            });
        }
    }

    /// Token for the next piece of recovery work, cancelled with the claim or by
    /// [`Self::request_model_fix`] while `accept` allows that choice.
    fn recovery_token(&self, claim: &OperationClaim, accept: bool) -> CancellationToken {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = claims
            .get_mut(&claim.session_id)
            .filter(|record| record.identity == claim.identity)
        else {
            return claim.token.child_token();
        };
        if !accept {
            record.model_fix = None;
            return claim.token.child_token();
        }
        record
            .model_fix
            .get_or_insert_with(|| ModelFix {
                token: claim.token.child_token(),
                requested: false,
                closed: false,
            })
            .token
            .clone()
    }

    /// Take a person's request, if one was made. Without one, `finished` ends the choice.
    fn take_model_fix(&self, claim: &OperationClaim, finished: bool) -> bool {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = claims
            .get_mut(&claim.session_id)
            .filter(|record| record.identity == claim.identity)
        else {
            return false;
        };
        if record.model_fix.as_ref().is_some_and(|fix| fix.requested) {
            record.model_fix = None;
            return true;
        }
        if finished {
            record.model_fix = Some(ModelFix {
                token: claim.token.child_token(),
                requested: false,
                closed: true,
            });
        }
        false
    }

    /// Ask the active run to stop its recovery work and fix the model. `false` means no
    /// operation is active, so the caller may change the saved session itself.
    fn request_model_fix(&self, session_id: &str) -> Result<bool> {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = claims.get_mut(session_id) else {
            return Ok(false);
        };
        let busy = || {
            CruiseError::Busy(format!(
                "session {session_id} is not working on final-check mismatches now"
            ))
        };
        if record.terminal
            || record.token.is_cancelled()
            || !matches!(
                record.operation,
                OperationKind::Run | OperationKind::BatchRun
            )
        {
            return Err(busy());
        }
        // A run that is still starting has not opened the choice, but its saved state says
        // whether it will.
        if record.model_fix.is_none()
            && quint::can_fix_model(&self.manager, &self.manager.load(session_id)?)
        {
            record.model_fix = Some(ModelFix {
                token: record.token.child_token(),
                requested: false,
                closed: false,
            });
        }
        let fix = record
            .model_fix
            .as_mut()
            .filter(|fix| !fix.closed)
            .ok_or_else(busy)?;
        fix.requested = true;
        fix.token.cancel();
        Ok(true)
    }

    fn pause_requested(&self, session_id: &str, identity: u64) -> bool {
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .is_some_and(|claim| claim.identity == identity && claim.pause_requested)
    }

    /// Cancel only the currently owned operation for `session_id`.
    pub fn cancel_session(&self, session_id: &str) -> bool {
        if self.ensure_not_managed(session_id).is_err() {
            return false;
        }
        self.cancel_session_with_pause(session_id, false)
    }

    /// Pause a prompt-driven operation so its root records a paused outcome.
    pub fn pause_session(&self, session_id: &str) -> bool {
        if self.ensure_not_managed(session_id).is_err() {
            return false;
        }
        self.cancel_session_with_pause(session_id, true)
    }

    fn cancel_session_with_pause(&self, session_id: &str, pause: bool) -> bool {
        let _commit_gate = self
            .commit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(claim) = claims.get_mut(session_id) else {
            return false;
        };
        if claim.terminal {
            return false;
        }
        claim.pause_requested |= pause;
        claim.token.cancel();
        let identity = claim.identity;
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.retain(|_, request| {
            !(request.session_id == session_id && request.claim_identity == identity)
        });
        true
    }

    fn cancel_batch(&self, identity: Option<u64>) -> bool {
        let _commit_gate = self
            .commit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let batch = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((active, token)) = batch.as_ref() else {
            return false;
        };
        if identity.is_some_and(|expected| expected != *active) {
            return false;
        }
        token.cancel();
        true
    }

    /// Persist an intermediate snapshot while the operation still owns the session.
    fn persist_if_active<F>(&self, claim: &OperationClaim, persist: F) -> Result<bool>
    where
        F: FnOnce() -> Result<()>,
    {
        let _commit_gate = self
            .commit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = claims.get(&claim.session_id).is_some_and(|record| {
            record.identity == claim.identity && !record.terminal && !record.token.is_cancelled()
        });
        if !active {
            return Ok(false);
        }
        persist()?;
        Ok(true)
    }

    /// Commit a terminal operation only while its identity still owns the
    /// session. Cancellation takes the same gate, making the decision and the
    /// durable state write one atomic ownership transition.
    fn commit_if_active<F>(&self, claim: &OperationClaim, commit: F) -> Result<bool>
    where
        F: FnOnce() -> Result<()>,
    {
        let _commit_gate = self
            .commit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active = claims.get(&claim.session_id).is_some_and(|record| {
            record.identity == claim.identity && !record.terminal && !record.token.is_cancelled()
        });
        if !active {
            return Ok(false);
        }
        commit()?;
        if let Some(record) = claims.get_mut(&claim.session_id)
            && record.identity == claim.identity
        {
            record.terminal = true;
        }
        Ok(true)
    }
    /// Return the active claim identity, useful for status/reconcile views.
    #[must_use]
    pub fn active_identity(&self, session_id: &str) -> Option<u64> {
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .map(|record| record.identity)
    }
    #[must_use]
    pub fn active_operation(&self, session_id: &str) -> Option<OperationKind> {
        self.claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .map(|record| record.operation)
    }

    fn promote_batch_claim(&self, session_id: &str, identity: u64) -> bool {
        let mut claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(record) = claims.get_mut(session_id) else {
            return false;
        };
        if record.identity != identity
            || record.operation != OperationKind::BatchQueued
            || record.token.is_cancelled()
        {
            return false;
        }
        record.operation = OperationKind::BatchRun;
        true
    }

    /// Whether a Run All batch is currently in flight.
    #[must_use]
    pub fn batch_active(&self) -> bool {
        self.batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Begin the process-wide Run All operation.
    ///
    /// # Errors
    ///
    /// Returns [`CruiseError::Busy`] when another Run All operation is active.
    pub fn try_begin_batch(self: &Arc<Self>) -> Result<BatchClaim> {
        let identity = self.next_identity.fetch_add(1, Ordering::Relaxed);
        let token = CancellationToken::new();
        let mut batch = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutting_down.load(Ordering::Acquire) {
            return Err(CruiseError::Interrupted);
        }
        if batch.is_some() {
            return Err(CruiseError::Busy(
                "a Run All operation is already active".to_string(),
            ));
        }
        *batch = Some((identity, token.clone()));
        Ok(BatchClaim {
            runtime: Arc::clone(self),
            identity,
            token,
        })
    }

    fn release_batch(&self, identity: u64) {
        let mut batch = self
            .batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if batch
            .as_ref()
            .is_some_and(|(active, _)| *active == identity)
        {
            *batch = None;
        }
    }

    fn register_prompt(
        &self,
        session_id: &str,
        claim_identity: u64,
        kind: PendingKind,
        question: Option<&str>,
        choices: Option<&[OptionChoice]>,
    ) -> Result<(String, mpsc::Receiver<PromptResponse>)> {
        self.register_prompt_with_image(session_id, claim_identity, kind, question, choices, None)
    }

    fn register_prompt_with_image(
        &self,
        session_id: &str,
        claim_identity: u64,
        kind: PendingKind,
        question: Option<&str>,
        choices: Option<&[OptionChoice]>,
        image: Option<crate::quint_workflow::Image>,
    ) -> Result<(String, mpsc::Receiver<PromptResponse>)> {
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !claims
            .get(session_id)
            .is_some_and(|claim| claim.identity == claim_identity && !claim.token.is_cancelled())
        {
            return Err(CruiseError::Other(
                "operation claim is no longer active".to_string(),
            ));
        }
        let id = format!(
            "prompt-{}-{}",
            self.next_identity.fetch_add(1, Ordering::Relaxed),
            Uuid::new_v4().simple()
        );
        let (sender, receiver) = mpsc::channel();
        let payload = choices.map(|items| items.iter().map(option_choice_payload).collect());
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pending.insert(
            id.clone(),
            PendingRequest {
                session_id: session_id.to_string(),
                claim_identity,
                kind,
                choices: payload,
                question: question.map(str::to_owned),
                image,
                image_served: false,
                sender,
            },
        );
        drop(pending);
        drop(claims);
        let persist = self.manager.load(session_id).and_then(|mut state| {
            if kind == PendingKind::Ask {
                state.phase = SessionPhase::AwaitingInput;
                state.pending_ask_question = question.map(str::to_string);
            } else {
                state.pending_ask_question = None;
            }
            state.awaiting_input = true;
            self.manager.save(&state)
        });
        if let Err(error) = persist {
            self.unregister_prompt(&id, session_id, claim_identity);
            return Err(error);
        }
        Ok((id, receiver))
    }

    fn unregister_prompt(&self, request_id: &str, session_id: &str, claim_identity: u64) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.get(request_id).is_some_and(|request| {
            request.session_id == session_id && request.claim_identity == claim_identity
        }) {
            pending.remove(request_id);
        }
    }

    fn wait_prompt(
        &self,
        session_id: &str,
        request_id: &str,
        claim_identity: u64,
        receiver: &mpsc::Receiver<PromptResponse>,
        token: Option<&CancellationToken>,
    ) -> Result<PromptResponse> {
        loop {
            if token.is_some_and(CancellationToken::is_cancelled) {
                self.unregister_prompt(request_id, session_id, claim_identity);
                return Err(CruiseError::Interrupted);
            }
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(response) => {
                    self.unregister_prompt(request_id, session_id, claim_identity);
                    if token.is_some_and(CancellationToken::is_cancelled) {
                        return Err(CruiseError::Interrupted);
                    }
                    let mut state = self.manager.load(session_id)?;
                    state.clear_pending_input();
                    self.manager.save(&state)?;
                    return Ok(response);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.unregister_prompt(request_id, session_id, claim_identity);
                    if token.is_some_and(CancellationToken::is_cancelled) {
                        return Err(CruiseError::Interrupted);
                    }
                    return Err(CruiseError::Other(
                        "prompt response channel closed".to_string(),
                    ));
                }
            }
        }
    }

    fn respond(
        &self,
        session_id: &str,
        request_id: &str,
        expected: PendingKind,
        response: PromptResponse,
    ) -> Result<()> {
        match &response {
            PromptResponse::Ask(answer) if answer.trim().is_empty() => {
                return Err(CruiseError::Other("answer must not be empty".to_string()));
            }
            PromptResponse::Option(result)
                if result
                    .text_input
                    .as_deref()
                    .is_some_and(|text| text.trim().is_empty()) =>
            {
                return Err(CruiseError::Other(
                    "text input must not be empty".to_string(),
                ));
            }
            _ => {}
        }
        let claims = self
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(request) = pending.get(request_id) else {
            return Err(CruiseError::Other(
                "stale or unknown prompt request".to_string(),
            ));
        };
        let active = claims.get(session_id).is_some_and(|claim| {
            claim.identity == request.claim_identity && !claim.token.is_cancelled()
        });
        if request.session_id != session_id || request.kind != expected || !active {
            return Err(CruiseError::Other(
                "stale prompt request for another session or operation".to_string(),
            ));
        }
        if let PromptResponse::Option(result) = &response {
            if request.image.is_some()
                && result.next_step.as_deref() == Some(quint::APPROVE)
                && !request.image_served
            {
                return Err(CruiseError::Other(
                    "Open the Quint diagram before approving".into(),
                ));
            }
            let valid = request.choices.as_ref().is_some_and(|choices| {
                choices.iter().any(|choice| {
                    let next_matches = choice.next_step == result.next_step;
                    match &choice.kind {
                        OptionChoiceKind::Selector => next_matches && result.text_input.is_none(),
                        OptionChoiceKind::TextInput => next_matches && result.text_input.is_some(),
                    }
                })
            });
            if !valid {
                return Err(CruiseError::Other(
                    "invalid option response for prompt request".to_string(),
                ));
            }
        }
        let Some(request) = pending.remove(request_id) else {
            return Err(CruiseError::Other(
                "stale or unknown prompt request".to_string(),
            ));
        };
        drop(pending);
        drop(claims);
        request
            .sender
            .send(response)
            .map_err(|_| CruiseError::Other("prompt worker is no longer waiting".to_string()))
    }

    /// Respond to a pending `ask_user` request with both identity components.
    ///
    /// # Errors
    ///
    /// Returns an error for an empty answer or a stale, unknown, or inactive
    /// prompt request.
    pub fn respond_to_ask(&self, session_id: &str, request_id: &str, answer: String) -> Result<()> {
        self.ensure_not_managed(session_id)?;
        self.respond(
            session_id,
            request_id,
            PendingKind::Ask,
            PromptResponse::Ask(answer),
        )
    }

    /// Respond to a pending option request.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid text input or a stale, unknown, inactive,
    /// or otherwise invalid option response.
    pub fn respond_to_option(
        &self,
        session_id: &str,
        request_id: &str,
        result: OptionResult,
    ) -> Result<()> {
        self.ensure_not_managed(session_id)?;
        self.respond(
            session_id,
            request_id,
            PendingKind::Option,
            PromptResponse::Option(result),
        )
    }
    pub fn pending_prompts(&self, session_id: &str) -> Vec<PendingPrompt> {
        let requests = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut prompts = requests
            .iter()
            .filter(|&(_request_id, request)| request.session_id == session_id)
            .map(|(request_id, request)| {
                (
                    request_id.clone(),
                    request.kind,
                    request.choices.clone(),
                    request.question.clone(),
                    request.image.is_some(),
                )
            })
            .collect::<Vec<_>>();
        drop(requests);
        prompts.sort_by(|a, b| a.0.cmp(&b.0));
        prompts
            .into_iter()
            .map(
                |(request_id, kind, choices, question, has_image)| PendingPrompt {
                    request_id,
                    session_id: session_id.to_string(),
                    kind: match kind {
                        PendingKind::Ask => PendingPromptKind::Ask,
                        PendingKind::Option => PendingPromptKind::Option,
                    },
                    question,
                    has_image,
                    choices: choices.unwrap_or_default(),
                },
            )
            .collect()
    }
}

/// A batch claim whose child session tokens are linked to its parent.
pub struct BatchClaim {
    runtime: Arc<ApplicationRuntime>,
    identity: u64,
    token: CancellationToken,
}

impl std::fmt::Debug for BatchClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchClaim")
            .field("identity", &self.identity)
            .finish_non_exhaustive()
    }
}

impl BatchClaim {
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }
    pub fn cancel(&self) {
        self.runtime.cancel_batch(Some(self.identity));
    }

    /// Atomically reserve all currently available candidates. Busy IDs are
    /// returned explicitly and are excluded from the reserved total.
    pub fn reserve(&self, candidates: &[SessionState]) -> BatchReservation {
        let mut claims = self
            .runtime
            .claims
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reserved = Vec::new();
        let mut busy = Vec::new();
        for state in candidates {
            if claims.contains_key(&state.id) {
                busy.push(state.id.clone());
                continue;
            }
            let identity = self.runtime.next_identity.fetch_add(1, Ordering::Relaxed);
            let token = self.token.child_token();
            claims.insert(
                state.id.clone(),
                ClaimRecord {
                    identity,
                    operation: OperationKind::BatchQueued,
                    token: token.clone(),
                    terminal: false,
                    pause_requested: false,
                    model_fix: None,
                },
            );
            reserved.push(OperationClaim {
                runtime: Arc::clone(&self.runtime),
                session_id: state.id.clone(),
                identity,
                token,
            });
        }
        BatchReservation { reserved, busy }
    }
}

impl Drop for BatchClaim {
    fn drop(&mut self) {
        self.runtime.release_batch(self.identity);
    }
}

/// Result of an atomic batch reservation.
pub struct BatchReservation {
    pub reserved: Vec<OperationClaim>,
    pub busy: Vec<String>,
}

async fn drain_batch_workers(
    batch: &BatchClaim,
    running: &mut tokio::task::JoinSet<(usize, String, SessionState, Result<SessionState>)>,
) {
    batch.cancel();
    while let Some(joined) = running.join_next().await {
        let _ = joined;
    }
}

/// An issue image downloaded by the CLI before creating a daemon-owned session.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionImage {
    pub extension: String,
    pub bytes: Vec<u8>,
}

/// New-session form input understood by all clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionRequest {
    pub input: String,
    pub base_dir: PathBuf,
    #[serde(default)]
    pub config_path: Option<PathBuf>,
    #[serde(default)]
    pub config_yaml: Option<String>,
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub pr_number: Option<u64>,
    #[serde(default)]
    pub pr_target: Option<crate::pr_review_fix::PrTarget>,
    #[serde(default)]
    pub issue_number: Option<u64>,
    #[serde(default)]
    pub issue_images: Vec<NewSessionImage>,
    #[serde(default)]
    pub workspace_mode: WorkspaceMode,
    #[serde(default)]
    pub allow_dirty_working_tree: bool,
    #[serde(default)]
    pub attachments: Vec<PathBuf>,
    #[serde(default)]
    pub skipped_steps: Vec<String>,
    #[serde(default)]
    pub flags: crate::flags::FlagValues,
    #[serde(default)]
    pub context: Option<crate::request_context::RequestContext>,
    /// `--trust-workspace`, kept with the created session.
    #[serde(default)]
    pub trust_workspace: bool,
}

impl Default for NewSessionRequest {
    fn default() -> Self {
        Self {
            input: String::new(),
            base_dir: PathBuf::new(),
            config_path: None,
            config_yaml: None,
            repo: None,
            pr_number: None,
            pr_target: None,
            issue_number: None,
            issue_images: Vec::new(),
            workspace_mode: WorkspaceMode::default(),
            allow_dirty_working_tree: false,
            attachments: Vec::new(),
            skipped_steps: Vec::new(),
            flags: crate::flags::FlagValues::default(),
            context: None,
            trust_workspace: false,
        }
    }
}

pub const DEFAULT_RATE_LIMIT_RETRIES: usize = 5;

fn default_rate_limit_retries() -> usize {
    DEFAULT_RATE_LIMIT_RETRIES
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    #[serde(default)]
    pub workspace_mode: Option<WorkspaceMode>,
    #[serde(default)]
    pub max_retries: Option<usize>,
    #[serde(default = "default_rate_limit_retries")]
    pub rate_limit_retries: usize,
    #[serde(default)]
    pub flags: Option<crate::flags::FlagValues>,
    #[serde(default)]
    pub cleanup_after_pr: Option<bool>,
    #[serde(default)]
    pub context: Option<crate::request_context::RequestContext>,
    /// `--trust-workspace`, kept with the session from this run on.
    #[serde(default)]
    pub trust_workspace: bool,
}

impl Default for RunRequest {
    fn default() -> Self {
        Self {
            workspace_mode: None,
            max_retries: None,
            rate_limit_retries: DEFAULT_RATE_LIMIT_RETRIES,
            flags: None,
            cleanup_after_pr: None,
            context: None,
            trust_workspace: false,
        }
    }
}

/// Whether this planning request may use interactive planning tools.
///
/// The transparent representation keeps the serialized request field as a
/// boolean while giving the request's planning modes a named type.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Interactive(bool);

impl Interactive {
    #[must_use]
    pub const fn new(enabled: bool) -> Self {
        Self(enabled)
    }

    #[must_use]
    pub const fn is_enabled(self) -> bool {
        self.0
    }
}

impl From<bool> for Interactive {
    fn from(enabled: bool) -> Self {
        Self::new(enabled)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanRequest {
    #[serde(default)]
    pub grill: bool,
    #[serde(default)]
    pub skip_planning: bool,
    /// Disable SDK planning tools for this request, even when the workflow
    /// enables interactive planning. The agent writes the plan file directly.
    #[serde(default)]
    pub no_interactive_planning: bool,
    #[serde(default)]
    pub interactive: Interactive,
    #[serde(default = "default_rate_limit_retries")]
    pub rate_limit_retries: usize,
    #[serde(default)]
    pub feedback: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub context: Option<crate::request_context::RequestContext>,
}

impl Default for PlanRequest {
    fn default() -> Self {
        Self {
            grill: false,
            skip_planning: false,
            no_interactive_planning: false,
            interactive: Interactive::default(),
            rate_limit_retries: DEFAULT_RATE_LIMIT_RETRIES,
            feedback: None,
            question: None,
            context: None,
        }
    }
}

pub use crate::pr_merge::{PrMergeMethod, PrMergeStatus};

/// Result of a human-initiated PR merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePrOutcome {
    /// PR is Closed/Merged and the session and workspace were removed.
    Cleaned,
    /// PR is still Open (for example in a merge queue); the session is kept.
    Pending,
}

/// Exact action policy for one persisted session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SessionAction {
    Generate,
    Answer,
    Cancel,
    Tell,
    Delete,
    Approve,
    Publish,
    Fix,
    Ask,
    Discard,
    RunWorktree,
    RunCurrentBranch,
    EditSettings,
    Retry,
    CreatePr,
    ResetToPlanned,
    EditCurrentStep,
    Resume,
    OpenPr,
    MergePr,
    Verify,
    StageLocalMerge,
    MergeLocally,
    ViewDiff,
    FixModel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirectoryEntry {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionConfigDefaults {
    #[serde(default)]
    pub force_exec: bool,
    pub steps: Vec<crate::workflow::SkippableStepNode>,
    pub after_pr_steps: Vec<crate::workflow::SkippableStepNode>,
    pub default_skipped_steps: Vec<String>,
    pub resolved_config_key: String,
    #[serde(default)]
    pub flags: Vec<crate::flags::FlagChoice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSessionHistorySummary {
    pub last_requested_config_path: Option<String>,
    pub last_working_dir: Option<String>,
    pub recent_working_dirs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PendingPromptKind {
    Ask,
    Option,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPrompt {
    pub request_id: String,
    pub session_id: String,
    pub kind: PendingPromptKind,
    pub question: Option<String>,
    pub choices: Vec<OptionChoicePayload>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_image: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSettingsRequest {
    #[serde(default)]
    pub config_path: Option<String>,
    #[serde(default)]
    pub skipped_steps: Vec<String>,
    #[serde(default)]
    pub current_step_update: CurrentStepUpdateDto,
    #[serde(default)]
    pub flags: Option<crate::flags::FlagValues>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum CurrentStepUpdateDto {
    #[default]
    Unchanged,
    Clear,
    Set(String),
}

pub use crate::local_merge::{LocalMergeMode, LocalMergeOutcome};

/// The shared application façade.
#[derive(Clone)]
pub struct CruiseApplication {
    manager: SessionManager,
    runtime: Arc<ApplicationRuntime>,
}

#[cfg(test)]
thread_local! {
    static NEXT_APP_CONFIG_SAVE_ERROR: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn fail_next_app_config_save() {
    NEXT_APP_CONFIG_SAVE_ERROR.with(|should_fail| should_fail.set(true));
}

#[cfg(test)]
pub(crate) fn clear_app_config_save_failure() {
    NEXT_APP_CONFIG_SAVE_ERROR.with(|should_fail| should_fail.set(false));
}

impl std::fmt::Debug for CruiseApplication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CruiseApplication").finish_non_exhaustive()
    }
}

fn restore_input_plan(
    plan_path: &std::path::Path,
    staged_plan_path: &std::path::Path,
    old_plan: Option<&[u8]>,
) -> Result<()> {
    if let Some(bytes) = old_plan {
        crate::planning::write_plan_atomically(plan_path, bytes)
            .map_err(|error| CruiseError::Other(format!("failed to restore plan: {error}")))?;
    } else if let Err(error) = std::fs::remove_file(plan_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(CruiseError::Other(format!(
            "failed to remove partial plan: {error}"
        )));
    }
    if let Err(error) = std::fs::remove_file(staged_plan_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(CruiseError::Other(format!(
            "failed to remove staged plan: {error}"
        )));
    }
    Ok(())
}

fn commit_input_plan(
    manager: &SessionManager,
    mut state: SessionState,
    plan_path: &std::path::Path,
    staged_plan_path: &std::path::Path,
    old_plan: Option<&[u8]>,
    create_pr: bool,
) -> Result<()> {
    crate::repo_clone::cleanup_after_approval_checked(manager, &mut state, create_pr)?;
    std::fs::rename(staged_plan_path, plan_path)
        .map_err(|error| CruiseError::Other(format!("failed to commit generated plan: {error}")))?;
    if let Err(error) = manager.save(&state) {
        if let Some(bytes) = old_plan {
            crate::planning::write_plan_atomically(plan_path, bytes).map_err(|restore_error| {
                CruiseError::Other(format!(
                    "failed to restore plan after state save failure ({error}): {restore_error}"
                ))
            })?;
        } else if let Err(restore_error) = std::fs::remove_file(plan_path)
            && restore_error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(CruiseError::Other(format!(
                "failed to restore plan after state save failure ({error}): {restore_error}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn use_input_as_plan_inner(
    manager: &SessionManager,
    runtime: &ApplicationRuntime,
    id: &str,
    claim: &OperationClaim,
    mut state: SessionState,
    sink: &dyn ApplicationEventSink,
) -> Result<SessionState> {
    let create_pr = manager.load_config(&state)?.create_pr;
    let before = state.clone();
    let plan_path = state.plan_path(&manager.sessions_dir());
    let staged_plan_path = manager
        .sessions_dir()
        .join(&state.id)
        .join(format!(".plan.{}.staged", claim.identity()));
    let old_plan = read_optional_snapshot(&plan_path)?;
    let _ = std::fs::remove_file(&staged_plan_path);
    sink.send(ApplicationEvent::PlanStarted {
        session_id: id.to_string(),
        operation: OperationKind::Generate,
    })?;
    if let Err(error) =
        crate::planning::write_input_as_plan(&staged_plan_path, &state.input_with_attachments())
            .and_then(|_| state.use_input_as_plan())
    {
        restore_input_plan(&plan_path, &staged_plan_path, old_plan.as_deref())?;
        state = before.clone();
        state.plan_error = Some(error.to_string());
        manager.save(&state)?;
        sink.send(ApplicationEvent::PlanFailed {
            session_id: id.to_string(),
            error: error.to_string(),
        })?;
        return Err(error);
    }
    if let Ok(content) = std::fs::read_to_string(&staged_plan_path) {
        crate::metadata::refresh_session_title_from_plan(&mut state, &content);
    }
    let state_for_commit = state.clone();
    let plan_path_for_commit = plan_path.clone();
    let staged_path_for_commit = staged_plan_path.clone();
    let old_plan_for_commit = old_plan.clone();
    let committed = runtime.commit_if_active(claim, || {
        commit_input_plan(
            manager,
            state_for_commit,
            &plan_path_for_commit,
            &staged_path_for_commit,
            old_plan_for_commit.as_deref(),
            create_pr,
        )
    });
    match committed {
        Ok(true) => {
            if state.repo.is_some() {
                state.worktree_path = None;
            }
            sink.send(ApplicationEvent::PlanFinished {
                session_id: id.to_string(),
                phase: state.phase.label().to_string(),
            })?;
            Ok(state)
        }
        Ok(false) => {
            restore_input_plan(&plan_path, &staged_plan_path, old_plan.as_deref())?;
            state = before;
            manager.save(&state)?;
            sink.send(ApplicationEvent::PlanCancelled {
                session_id: id.to_string(),
            })?;
            Err(CruiseError::Interrupted)
        }
        Err(error) => {
            restore_input_plan(&plan_path, &staged_plan_path, old_plan.as_deref())?;
            state = before;
            state.plan_error = Some(error.to_string());
            manager.save(&state)?;
            sink.send(ApplicationEvent::PlanFailed {
                session_id: id.to_string(),
                error: error.to_string(),
            })?;
            Err(error)
        }
    }
}

struct PlanContext {
    claim: OperationClaim,
    state: SessionState,
    before_state: SessionState,
    plan_path: PathBuf,
    staged_plan_path: PathBuf,
    old_plan: Option<Vec<u8>>,
    key: Option<String>,
    resume: Option<crate::model_selection::SdkSessionId>,
    retain_conversation: bool,
    cleanup: Arc<crate::backend::conversation::DeferredCleanup>,
}

fn planning_operation_allowed(state: &SessionState, operation: OperationKind) -> bool {
    match operation {
        OperationKind::Fix | OperationKind::Ask | OperationKind::Verify => matches!(
            state.phase,
            SessionPhase::AwaitingApproval | SessionPhase::Planned
        ),
        OperationKind::Replan => matches!(
            state.phase,
            SessionPhase::Planned | SessionPhase::AwaitingApproval
        ),
        _ => matches!(
            state.phase,
            SessionPhase::Draft
                | SessionPhase::AwaitingInput
                | SessionPhase::AwaitingApproval
                | SessionPhase::Planned
        ),
    }
}
fn ensure_no_live_foreign_runner(state: &SessionState) -> Result<()> {
    if let Some(pid) = state.live_foreign_runner_pid() {
        return Err(CruiseError::Busy(format!(
            "session {} is being executed by another cruise process (PID {pid})",
            state.id
        )));
    }
    Ok(())
}

fn start_plan_context(
    manager: &SessionManager,
    id: &str,
    operation: OperationKind,
    request: &PlanRequest,
    claim: OperationClaim,
    sink: &dyn ApplicationEventSink,
    execution: Option<&crate::telemetry::Operation>,
) -> Result<PlanContext> {
    let state = manager.load(id)?;
    let setup = (|| {
        ensure_no_live_foreign_runner(&state)?;
        if !planning_operation_allowed(&state, operation) {
            return Err(CruiseError::Other(format!(
                "session {id} is not in a phase for this planning action"
            )));
        }
        preflight_plan_request(manager, &state, request, operation)?;
        let plan_path = state.plan_path(&manager.sessions_dir());
        let staged_plan_path = manager
            .sessions_dir()
            .join(&state.id)
            .join(format!(".plan.{}.staged", claim.identity()));
        let old_plan = read_optional_snapshot(&plan_path)?;
        let _ = std::fs::remove_file(&staged_plan_path);
        sink.send(ApplicationEvent::PlanStarted {
            session_id: id.to_string(),
            operation,
        })?;
        Ok((plan_path, staged_plan_path, old_plan))
    })();
    let (plan_path, staged_plan_path, old_plan) = setup.inspect_err(|_| {
        if let Some(execution) = execution {
            execution.set_session_paths(&state.base_dir, None);
        }
    })?;
    let before_state = state.clone();
    Ok(PlanContext {
        claim,
        state,
        before_state,
        plan_path,
        staged_plan_path,
        old_plan,
        key: None,
        resume: None,
        retain_conversation: false,
        cleanup: Arc::new(crate::backend::conversation::DeferredCleanup::new(
            manager.clone(),
            id.to_string(),
        )),
    })
}

fn restore_planning_plan(context: &PlanContext) -> Result<()> {
    if let Some(bytes) = context.old_plan.as_deref() {
        crate::planning::write_plan_atomically(&context.plan_path, bytes).map_err(|error| {
            CruiseError::Other(format!(
                "failed to restore plan after planning failure: {error}"
            ))
        })?;
    } else if let Err(error) = std::fs::remove_file(&context.plan_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(CruiseError::Other(format!(
            "failed to remove partial plan after planning failure: {error}"
        )));
    }
    if let Err(error) = std::fs::remove_file(&context.staged_plan_path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(CruiseError::Other(format!(
            "failed to remove staged plan after planning failure: {error}"
        )));
    }
    Ok(())
}

fn preserve_plan_checkpoint(manager: &SessionManager, state: &mut SessionState) -> Result<()> {
    let checkpoint = manager.load(&state.id)?;
    state.plan_conversation_id = checkpoint.plan_conversation_id;
    state.plan_conversation_key = checkpoint.plan_conversation_key;
    state.plan_conversation_backend = checkpoint.plan_conversation_backend;
    state.plan_conversation_home = checkpoint.plan_conversation_home;
    Ok(())
}

fn cancel_plan(
    manager: &SessionManager,
    id: &str,
    sink: &dyn ApplicationEventSink,
    context: &mut PlanContext,
) -> Result<SessionState> {
    let base_dir = context.state.base_dir.clone();
    restore_planning_plan(context)?;
    context.state = context.before_state.clone();
    context.state.base_dir = base_dir;
    preserve_plan_checkpoint(manager, &mut context.state)?;
    manager.save(&context.state)?;
    sink.send(ApplicationEvent::PlanCancelled {
        session_id: id.to_string(),
    })?;
    Err(CruiseError::Interrupted)
}

fn fail_plan(
    manager: &SessionManager,
    id: &str,
    operation: OperationKind,
    sink: &dyn ApplicationEventSink,
    context: &mut PlanContext,
    error: CruiseError,
) -> Result<SessionState> {
    if context.claim.token().is_cancelled() {
        return cancel_plan(manager, id, sink, context);
    }
    let message = error.to_string();
    let base_dir = context.state.base_dir.clone();
    restore_planning_plan(context)?;
    context.state = context.before_state.clone();
    context.state.base_dir = base_dir;
    preserve_plan_checkpoint(manager, &mut context.state)?;
    if !operation.keeps_saved_plan() {
        context.state.plan_error = Some(message.clone());
    }
    manager.save(&context.state)?;
    sink.send(ApplicationEvent::PlanFailed {
        session_id: id.to_string(),
        error: message,
    })?;
    Err(error)
}

fn plan_request_config(
    manager: &SessionManager,
    state: &SessionState,
    request: &PlanRequest,
) -> Result<crate::config::WorkflowConfig> {
    let config_env = request
        .context
        .as_ref()
        .map_or(crate::config::ConfigEnv::Process, |context| {
            crate::config::ConfigEnv::Snapshot(&context.config_env)
        });
    let mut config = manager.load_config_with_env(state, config_env)?;
    crate::config::validate_config(&config)?;
    if request.no_interactive_planning {
        config.interactive_planning = false;
    }
    Ok(config)
}

/// Reject planning requests the resolved backend chain cannot honor. Runs before
/// any request effect (events, staged files, workspace, auth, Manager claims).
fn preflight_plan_request(
    manager: &SessionManager,
    state: &SessionState,
    request: &PlanRequest,
    operation: OperationKind,
) -> Result<()> {
    let config = plan_request_config(manager, state, request)?;
    let planning_interactive =
        request.interactive.is_enabled() && crate::planning::sdk_plan_tools_enabled(&config);
    if request.grill && !planning_interactive {
        return Err(CruiseError::Other(
            "grill requires the interactive jcode SDK backend with interactive planning enabled"
                .to_string(),
        ));
    }
    if request.skip_planning {
        return Ok(());
    }
    let resumes_saved_conversation = crate::planning::saved_plan_session(state, &config).is_some();
    let answers_pending_question = matches!(state.phase, SessionPhase::AwaitingInput);
    crate::planning::ensure_planning_chain_supported(
        &config,
        matches!(operation, OperationKind::Ask | OperationKind::Verify),
        resumes_saved_conversation || answers_pending_question,
    )
}

async fn prepare_plan(
    manager: &SessionManager,
    context: &mut PlanContext,
    request: &PlanRequest,
) -> Result<crate::config::WorkflowConfig> {
    let config = plan_request_config(manager, &context.state, request)?;
    let token = context.claim.token();
    let workspace = crate::telemetry::Operation::phase("workspace");
    let workspace_result = async {
        crate::repo_clone::ensure_repo_session_workspace_cancelled(
            manager,
            &mut context.state,
            &token,
        )
        .await?;
        manager.save(&context.state)
    }
    .with_context(workspace.context())
    .await;
    workspace.finish_result(&workspace_result);
    workspace_result?;
    if !request.skip_planning {
        crate::trust::check(Some(&context.state.base_dir))?;
    }
    let identity = context
        .state
        .config
        .stable_identity(context.state.repo.as_deref(), &context.state.id);
    let key = crate::planning::plan_conversation_key(&config, &identity);
    context.resume = crate::planning::saved_plan_session(&context.state, &config);
    context.retain_conversation = crate::planning::sdk_plan_tools_enabled(&config);
    context.key = Some(key);
    // Only the backend checkpoint may associate a key with a conversation ID.
    // Saving a new key here would relabel an old ID if startup fails.
    Ok(config)
}

fn plan_stream_callback(
    sink: Arc<dyn ApplicationEventSink>,
    id: String,
    stream: EventStream,
    failure: Arc<Mutex<Option<String>>>,
) -> impl Fn(&str) + Send + Sync + 'static {
    move |text: &str| {
        if let Err(error) = sink.send(ApplicationEvent::PlanChunk {
            session_id: id.clone(),
            stream,
            text: text.to_string(),
        }) {
            let mut failure = failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if failure.is_none() {
                *failure = Some(error.to_string());
            }
        }
    }
}

fn plan_info_callback(
    logger: crate::session::SessionLogger,
    sink: Arc<dyn ApplicationEventSink>,
    id: String,
    failure: Arc<Mutex<Option<String>>>,
) -> impl Fn(&str) + Send + Sync + 'static {
    move |text: &str| {
        logger.write(&format!("[info] {text}"));
        if let Err(error) = sink.send(ApplicationEvent::LogChunk {
            session_id: Some(id.clone()),
            stream: EventStream::Info,
            text: text.to_string(),
            batch: false,
        }) {
            let mut failure = failure
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if failure.is_none() {
                *failure = Some(error.to_string());
            }
        }
    }
}

fn plan_info_callback_for_session(
    manager: &SessionManager,
    sink: Arc<dyn ApplicationEventSink>,
    id: String,
    failure: Arc<Mutex<Option<String>>>,
) -> impl Fn(&str) + Send + Sync + 'static {
    let logger = crate::session::SessionLogger::new(manager.run_log_path(&id));
    plan_info_callback(logger, sink, id, failure)
}

fn plan_checkpoint_callback(
    manager: SessionManager,
    id: String,
    key: String,
    source_home: Option<PathBuf>,
    token: CancellationToken,
    cleanup: Arc<crate::backend::conversation::DeferredCleanup>,
) -> impl Fn(&crate::model_selection::SdkSessionId) -> Result<()> + Send + Sync + 'static {
    move |conversation: &crate::model_selection::SdkSessionId| {
        let backend_id = conversation.id.as_str();
        let backend = Some(conversation.sdk.as_str().to_owned());
        let source_home = (conversation.sdk == crate::model_selection::Sdk::Jcode)
            .then(|| source_home.clone())
            .flatten();
        if token.is_cancelled() {
            return Err(CruiseError::Interrupted);
        }
        let mut state = manager.load(&id)?;
        if let Some(previous_id) = state.plan_conversation_id.as_deref()
            && (previous_id != backend_id
                || state
                    .plan_conversation_backend
                    .as_deref()
                    .unwrap_or("jcode")
                    != backend.as_deref().unwrap_or("jcode")
                || state.plan_conversation_home != source_home)
        {
            cleanup.defer(&state);
        }
        state.plan_conversation_id = Some(backend_id.to_string());
        state.plan_conversation_backend = backend;
        state.plan_conversation_key = Some(key.clone());
        state.plan_conversation_home = source_home;
        manager.save(&state)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "plan prompt execution wires streams, notice logging, and persistence"
)]
async fn run_plan_prompt(
    runtime: &Arc<ApplicationRuntime>,
    manager: &SessionManager,
    context: &mut PlanContext,
    request: &PlanRequest,
    operation: OperationKind,
    config: &crate::config::WorkflowConfig,
    sink: &Arc<dyn ApplicationEventSink>,
) -> Result<()> {
    let ask = Arc::new(RuntimeAskHandler {
        runtime: Arc::clone(runtime),
        sink: Arc::clone(sink),
        session_id: context.state.id.clone(),
        claim_identity: context.claim.identity(),
        token: context.claim.token(),
    });
    let planning_interactive =
        request.interactive.is_enabled() && crate::planning::sdk_plan_tools_enabled(config);
    if operation == OperationKind::Verify {
        let saved = context
            .old_plan
            .as_deref()
            .ok_or_else(|| CruiseError::Other("cannot verify without a saved plan".into()))?;
        crate::planning::write_plan_atomically(&context.staged_plan_path, saved)?;
    }
    let mut vars = crate::planning::setup_plan_vars(
        context.state.template_input(&manager.sessions_dir()),
        context.staged_plan_path.clone(),
        config,
    );
    if let Some(input) = request.feedback.clone().or(request.question.clone()) {
        vars.set_prev_input(Some(input));
    }
    let stream_failure = Arc::new(Mutex::new(None::<String>));
    let on_stdout = plan_stream_callback(
        Arc::clone(sink),
        context.state.id.clone(),
        EventStream::Stdout,
        Arc::clone(&stream_failure),
    );
    let on_stderr = plan_stream_callback(
        Arc::clone(sink),
        context.state.id.clone(),
        EventStream::Stderr,
        Arc::clone(&stream_failure),
    );
    let on_notice = plan_info_callback_for_session(
        manager,
        Arc::clone(sink),
        context.state.id.clone(),
        Arc::clone(&stream_failure),
    );
    let streams = crate::step::prompt::StreamCallbacks {
        on_stdout: Some(&on_stdout),
        on_stderr: Some(&on_stderr),
    };
    let token = context.claim.token();
    let jcode_source_home = Some(crate::backend::jcode::resolve_source_home(Some(
        &context.state.base_dir,
    )));
    let on_session_id = plan_checkpoint_callback(
        manager.clone(),
        context.state.id.clone(),
        context.key.clone().unwrap_or_default(),
        jcode_source_home,
        token.clone(),
        Arc::clone(&context.cleanup),
    );
    let ctx = crate::planning::PlanPromptCtx {
        usage_session_id: Some(context.state.id.as_str()),
        config,
        ask,
        plan_path: &context.staged_plan_path,
        interactive: planning_interactive,
        progress: crate::planning::PlanProgress::Hidden,
        rate_limit_retries: request.rate_limit_retries,
        working_dir: Some(&context.state.base_dir),
        on_session_id: context.retain_conversation.then_some(&on_session_id),
        on_notice: Some(&on_notice),
        cancel_token: Some(&token),
    };
    if operation == OperationKind::Verify {
        let on_report = |text: &str| {
            sink.send(ApplicationEvent::PlanChunk {
                session_id: context.state.id.clone(),
                stream: EventStream::Stdout,
                text: format!("\n{text}\n"),
            })
        };
        let result = crate::planning::run_verify_flow(
            &ctx,
            &mut vars,
            &mut context.resume,
            Some(&streams),
            &on_report,
        )
        .await;
        if let Some(error) = stream_failure
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            return Err(CruiseError::Other(format!(
                "planning event delivery failed: {error}"
            )));
        }
        return result;
    }
    let template = match operation {
        OperationKind::Fix => crate::planning::fix_plan_template(config),
        OperationKind::Ask => crate::planning::ask_plan_template(config),
        OperationKind::Verify => crate::planning::VERIFY_PLAN_PROMPT_TEMPLATE,
        OperationKind::Replan => crate::planning::plan_template(config),
        _ => crate::planning::initial_plan_template(config, request.grill),
    };
    let label = match operation {
        OperationKind::Fix => "[plan] fixing plan...",
        OperationKind::Ask => "[plan] answering question...",
        OperationKind::Verify => "[plan] generating formal specifications...",
        OperationKind::Replan => "[plan] replanning...",
        _ => "[plan] creating plan...",
    };
    let output = crate::planning::run_plan_prompt_template(
        &ctx,
        &mut vars,
        template,
        label,
        Some(&streams),
        &mut context.resume,
        !operation.keeps_saved_plan(),
    )
    .await?;
    if let Some(error) = stream_failure
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    {
        return Err(CruiseError::Other(format!(
            "planning event delivery failed: {error}"
        )));
    }
    if operation.keeps_saved_plan() {
        return Ok(());
    }
    let plan_content = crate::planning::resolve_generated_plan_content(
        &context.staged_plan_path,
        &output.output,
        &output.stderr,
    )?;
    crate::planning::write_plan_atomically(&context.staged_plan_path, plan_content.as_bytes())
        .map_err(|error| CruiseError::Other(format!("failed to stage generated plan: {error}")))
}

fn commit_generated_plan(
    manager: &SessionManager,
    operation: OperationKind,
    state: &SessionState,
    plan_path: &std::path::Path,
    staged_plan_path: &std::path::Path,
    old_plan: Option<&[u8]>,
) -> Result<()> {
    if !operation.keeps_saved_plan() {
        std::fs::rename(staged_plan_path, plan_path).map_err(|error| {
            CruiseError::Other(format!("failed to commit generated plan: {error}"))
        })?;
    }
    if let Err(error) = manager.save(state) {
        if let Some(bytes) = old_plan {
            crate::planning::write_plan_atomically(plan_path, bytes).map_err(|restore_error| {
                CruiseError::Other(format!(
                    "failed to restore plan after state save failure ({error}): {restore_error}"
                ))
            })?;
        } else if let Err(restore_error) = std::fs::remove_file(plan_path)
            && restore_error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(CruiseError::Other(format!(
                "failed to restore plan after state save failure ({error}): {restore_error}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

fn finish_plan_commit(
    manager: &SessionManager,
    runtime: &ApplicationRuntime,
    id: &str,
    operation: OperationKind,
    sink: &dyn ApplicationEventSink,
    context: &mut PlanContext,
) -> Result<SessionState> {
    let state_for_commit = context.state.clone();
    let plan_path = context.plan_path.clone();
    let staged_path = context.staged_plan_path.clone();
    let old_plan = context.old_plan.clone();
    let committed = runtime.commit_if_active(&context.claim, || {
        commit_generated_plan(
            manager,
            operation,
            &state_for_commit,
            &plan_path,
            &staged_path,
            old_plan.as_deref(),
        )
    });
    match committed {
        Ok(true) => {
            let _ = std::fs::remove_file(&context.staged_plan_path);
            sink.send(ApplicationEvent::PlanFinished {
                session_id: id.to_string(),
                phase: context.state.phase.label().to_string(),
            })?;
            Ok(context.state.clone())
        }
        Ok(false) => cancel_plan(manager, id, sink, context),
        Err(error) => fail_plan(manager, id, operation, sink, context, error),
    }
}

async fn execute_plan(
    manager: &SessionManager,
    runtime: &Arc<ApplicationRuntime>,
    context: &mut PlanContext,
    request: &PlanRequest,
    operation: OperationKind,
    sink: &Arc<dyn ApplicationEventSink>,
    config: &crate::config::WorkflowConfig,
) -> Result<()> {
    if request.skip_planning {
        with_plan_retry_policy(config, async {
            crate::planning::write_input_as_plan(
                &context.staged_plan_path,
                &context.state.input_with_attachments(),
            )
            .and_then(|_| context.state.use_input_as_plan())
        })
        .await
    } else {
        let planning = crate::telemetry::Operation::phase("planning");
        let result = with_plan_retry_policy(config, async {
            run_plan_prompt(runtime, manager, context, request, operation, config, sink).await
        })
        .with_context(planning.context())
        .await;
        planning.finish_result(&result);
        result
    }
}

/// Run one planning operation with the policy belonging to its resolved config.
///
/// Scoping an explicit `None` is important: config resolution also publishes a
/// process-wide fallback policy for non-task callers, but `WebUI` planning requests
/// for different sessions may run concurrently.
async fn with_plan_retry_policy<F, T>(config: &crate::config::WorkflowConfig, future: F) -> T
where
    F: Future<Output = T>,
{
    crate::retry::with_active_policy(
        crate::retry::policy_for_config(config.retry.clone()),
        future,
    )
    .await
}

fn finish_plan(
    manager: &SessionManager,
    runtime: &ApplicationRuntime,
    operation: OperationKind,
    request: &PlanRequest,
    sink: &dyn ApplicationEventSink,
    context: &mut PlanContext,
    result: Result<()>,
) -> Result<SessionState> {
    let id = context.state.id.clone();
    if let Err(error) = result {
        if matches!(&error, &CruiseError::Interrupted) {
            return cancel_plan(manager, &id, sink, context);
        }
        return fail_plan(manager, &id, operation, sink, context, error);
    }
    if context.claim.token().is_cancelled() {
        return cancel_plan(manager, &id, sink, context);
    }
    update_successful_plan_state(manager, &id, operation, request, context)?;

    context.state.plan_error = None;
    if !operation.keeps_saved_plan()
        && let Ok(content) = std::fs::read_to_string(&context.staged_plan_path)
    {
        crate::metadata::refresh_session_title_from_plan(&mut context.state, &content);
    }
    finish_plan_commit(manager, runtime, &id, operation, sink, context)
}
fn update_successful_plan_state(
    manager: &SessionManager,
    id: &str,
    operation: OperationKind,
    request: &PlanRequest,
    context: &mut PlanContext,
) -> Result<()> {
    if request.skip_planning {
        if let Some(session_id) = context.state.plan_conversation_id.as_deref() {
            crate::backend::conversation::cleanup(
                context.state.plan_conversation_backend.as_deref(),
                session_id,
                context.state.plan_conversation_home.as_deref(),
                Some(&context.state.base_dir),
            )?;
        }
        context.state.plan_conversation_id = None;
        context.state.plan_conversation_key = None;
        context.state.plan_conversation_backend = None;
        context.state.plan_conversation_home = None;
        if request.interactive.is_enabled() {
            context.state.phase = SessionPhase::AwaitingApproval;
        }
    } else {
        context.state.phase = if matches!(
            operation,
            OperationKind::Fix | OperationKind::Ask | OperationKind::Replan | OperationKind::Verify
        ) || matches!(
            context.before_state.phase,
            SessionPhase::Planned | SessionPhase::AwaitingApproval
        ) {
            context.before_state.phase.clone()
        } else {
            SessionPhase::AwaitingApproval
        };
        let checkpoint = manager.load(id)?;
        let retained = context
            .resume
            .as_ref()
            .filter(|_| context.retain_conversation);
        let checkpoint_matches = context.retain_conversation
            && checkpoint.plan_conversation_key.as_deref() == context.key.as_deref()
            && retained.is_none_or(|conversation| {
                checkpoint.plan_conversation_id.as_deref() == Some(conversation.id.as_str())
                    && checkpoint.plan_conversation_backend.as_deref()
                        == Some(conversation.sdk.as_str())
            });
        if !checkpoint_matches
            && retained.is_none()
            && let Some(previous_id) = checkpoint.plan_conversation_id.as_deref()
        {
            crate::backend::conversation::cleanup(
                checkpoint.plan_conversation_backend.as_deref(),
                previous_id,
                checkpoint.plan_conversation_home.as_deref(),
                checkpoint
                    .worktree_path
                    .as_deref()
                    .or(Some(&checkpoint.base_dir)),
            )?;
        }
        context.state.plan_conversation_id = retained.map(|session| session.id.clone()).or({
            if checkpoint_matches {
                checkpoint.plan_conversation_id
            } else {
                None
            }
        });
        context.state.plan_conversation_backend = retained
            .map(|session| session.sdk.as_str().to_owned())
            .or(if checkpoint_matches {
                checkpoint.plan_conversation_backend
            } else {
                None
            });
        context.state.plan_conversation_home = if checkpoint_matches
            && context.state.plan_conversation_backend.as_deref() == Some("jcode")
        {
            checkpoint.plan_conversation_home
        } else {
            None
        };
        context.state.plan_conversation_key = if context.retain_conversation {
            context.key.clone()
        } else {
            None
        };
        context.state.clear_pending_input();
    }
    Ok(())
}

impl CruiseApplication {
    /// Construct an application with the process session manager.
    #[must_use]
    pub fn new(manager: SessionManager) -> Self {
        let runtime = Arc::new(ApplicationRuntime::new(manager.clone()));
        Self { manager, runtime }
    }
    /// Read the persisted plan for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the session or its plan cannot be loaded.
    pub fn session_plan(&self, id: &str) -> Result<String> {
        // A planner keeps generated bytes in a private staging path until its
        // state commit. Serialize reads with the final rename/state save so a
        // same-process reader never observes an uncommitted plan.
        let _commit_gate = self
            .runtime
            .commit_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = self.manager.load(id)?;
        std::fs::read_to_string(state.plan_path(&self.manager.sessions_dir()))
            .map_err(|e| CruiseError::Other(format!("failed to read plan for {id}: {e}")))
    }

    /// Read the current branch diff for a session.
    ///
    /// # Errors
    /// Returns an error if the session cannot be loaded or its branch diff cannot be generated.
    pub fn session_branch_diff(&self, id: &str) -> Result<crate::branch_diff::BranchDiff> {
        let state = self.manager.load(id)?;
        crate::branch_diff::session_branch_diff(&state, false)
    }

    /// Report whether a session has non-empty, readable plan markdown.
    #[must_use]
    pub fn session_plan_available(&self, state: &SessionState) -> bool {
        state.has_usable_plan(&self.manager.sessions_dir())
    }

    #[must_use]
    pub fn runtime(&self) -> Arc<ApplicationRuntime> {
        Arc::clone(&self.runtime)
    }

    pub(crate) fn managed_session_store(&self) -> &SessionManager {
        &self.manager
    }

    /// List persisted, non-execution sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the session store cannot be listed or read.
    pub fn list_sessions(&self) -> Result<Vec<SessionState>> {
        Ok(self
            .list_sessions_with_exec()?
            .into_iter()
            .filter(|state| !state.exec)
            .collect())
    }
    /// List all persisted sessions, including transient exec sessions.
    ///
    /// # Errors
    ///
    /// Returns an error when the session store cannot be listed or read.
    pub fn list_sessions_with_exec(&self) -> Result<Vec<SessionState>> {
        self.manager.list()
    }
    /// Read one persisted session.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be loaded.
    pub fn read_session(&self, id: &str) -> Result<SessionState> {
        self.manager.load(id)
    }
    /// Load the workflow config resolved for one persisted session.
    ///
    /// # Errors
    ///
    /// Returns an error when the config cannot be read or parsed.
    pub fn session_config(&self, state: &SessionState) -> Result<crate::config::WorkflowConfig> {
        self.manager.load_config(state)
    }
    #[must_use]
    pub fn discover_configs(&self) -> Vec<crate::configs::ConfigEntry> {
        crate::configs::list_user_configs()
    }

    /// Collect config candidates using the resolver's CLI ordering.
    ///
    /// # Errors
    ///
    /// Returns an error when a configured `CRUISE_CONFIG` path is invalid or
    /// otherwise cannot be accessed.
    pub fn discover_config_candidates(
        &self,
        base_dir: &std::path::Path,
    ) -> Result<Vec<crate::resolver::ConfigCandidate>> {
        crate::resolver::collect_config_candidates(base_dir)
    }

    #[must_use]
    pub fn discover_config_sources(
        &self,
        base_dir: &std::path::Path,
    ) -> Vec<crate::configs::ConfigEntry> {
        let mut entries = crate::configs::list_configs_in(base_dir);
        entries.extend(crate::configs::list_user_configs());
        entries.push(crate::configs::ConfigEntry {
            name: format!(
                "Built-in {}",
                crate::builtin_workflows::DEFAULT_BUILTIN_NAME
            ),
            path: crate::new_session_history::BUILTIN_CONFIG_KEY.to_string(),
            description: None,
        });
        entries.sort_by(|a, b| a.name.cmp(&b.name));
        entries
    }
    /// Build the interactive workflow picker, including installed packages.
    ///
    /// # Errors
    /// Returns an error if application configuration cannot be loaded.
    pub fn workflow_picker_tree(
        &self,
        candidates: &[crate::workflow_categories::PickerCandidate],
    ) -> Result<Vec<crate::workflow_categories::PickerNode>> {
        let config = self.app_config()?;
        config.validate()?;
        let installed: std::collections::HashSet<_> = crate::workflow_packages::list_installed()
            .map_err(|error| CruiseError::Other(error.to_string()))?
            .into_iter()
            .map(|package| {
                std::fs::canonicalize(&package.config_path).unwrap_or(package.config_path)
            })
            .collect();
        let candidates: Vec<_> = candidates
            .iter()
            .map(|candidate| {
                let mut candidate = candidate.clone();
                if !candidate.is_builtin && !candidate.is_local {
                    let path = std::path::PathBuf::from(&candidate.value);
                    let path = std::fs::canonicalize(&path).unwrap_or(path);
                    candidate.is_installed_package = installed.contains(&path);
                }
                candidate
            })
            .collect();
        Ok(crate::workflow_categories::build_picker_tree(
            &candidates,
            &config.workflow_categories,
            config.show_others_category,
            &config.others_category_name,
        ))
    }
    /// Load application configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the application configuration cannot be loaded.
    pub fn app_config(&self) -> Result<crate::app_config::AppConfig> {
        crate::app_config::AppConfig::load()
    }

    /// Load application configuration with process overrides applied.
    ///
    /// # Errors
    /// Returns an error if loading or applying overrides fails.
    pub fn effective_app_config(&self) -> Result<crate::app_config::AppConfig> {
        self.app_config()?.with_env_overrides()
    }

    /// Load runtime configuration without picker-only fields.
    ///
    /// # Errors
    /// Returns an error if runtime configuration cannot be loaded.
    pub fn runtime_config(&self) -> Result<crate::app_config::AppConfig> {
        crate::app_config::AppConfig::load_runtime()?.with_env_overrides()
    }
    /// Load the saved new-session draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the draft cannot be loaded.
    pub fn draft(&self) -> Result<Option<NewSessionDraft>> {
        NewSessionDraft::load()
    }
    /// Save a new-session draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the draft cannot be saved.
    pub fn save_draft(&self, draft: &NewSessionDraft) -> Result<()> {
        draft.with_fresh_timestamp().save()
    }
    /// Load new-session history.
    ///
    /// # Errors
    ///
    /// Returns an error when history cannot be loaded.
    pub fn history(&self) -> Result<NewSessionHistory> {
        NewSessionHistory::load()
    }

    /// Clear the saved new-session draft.
    ///
    /// # Errors
    ///
    /// Returns an error when the draft cannot be cleared.
    pub fn clear_draft(&self) -> Result<()> {
        NewSessionDraft::clear()
    }
    /// Save application configuration.
    ///
    /// # Errors
    ///
    /// Returns an error when the application configuration cannot be saved.
    pub fn save_app_config(&self, config: &crate::app_config::AppConfig) -> Result<()> {
        #[cfg(test)]
        if NEXT_APP_CONFIG_SAVE_ERROR.with(|should_fail| should_fail.replace(false)) {
            return Err(CruiseError::Other(
                "injected application config save failure".to_string(),
            ));
        }
        config.save()
    }

    /// Load or rebuild a session execution graph through the legacy
    /// `session_dag` API name.
    ///
    /// # Errors
    ///
    /// Returns an error when the session, configuration, or workflow cannot be loaded or compiled.
    pub fn session_dag(&self, id: &str) -> Result<Option<crate::graph::ExecutionGraph>> {
        let state = self.manager.load(id)?;
        let after_pr = state.execution_stage == crate::session::SessionExecutionStage::AfterPr;
        let path = if after_pr {
            self.manager.after_pr_dag_path(id)
        } else {
            self.manager.dag_path(id)
        };
        // The checkpoint is authoritative even when state.json was not updated
        // after the graph save.  This also keeps corrupt and legacy files
        // observable instead of silently rebuilding or deleting them.
        if after_pr || state.has_dag || path.exists() {
            return crate::graph::persistence::load_graph(&path).map(Some);
        }
        let config = self.manager.load_config(&state)?;
        let max_retries = crate::config::resolve_effective_max_retries(None, &config);
        crate::workflow::compile(config)
            .and_then(|compiled| crate::graph::build_graph(&compiled, max_retries))
            .map(Some)
    }

    /// Session graph as displayed, with flag-disabled steps hidden. Legacy
    /// unversioned checkpoints are displayed without filtering.
    ///
    /// # Errors
    ///
    /// Returns an error when the session, graph, or workflow cannot be loaded.
    pub fn session_display_dag(&self, id: &str) -> Result<Option<crate::graph::ExecutionGraph>> {
        match self.session_display_dag_with_warning(id)? {
            Some((_, Some(warning))) => Err(CruiseError::Other(warning)),
            Some((graph, None)) => Ok(Some(graph)),
            None => Ok(None),
        }
    }

    /// Display a checkpoint even if its configuration is unavailable, without modifying it.
    /// Legacy unversioned checkpoints are displayed without filtering.
    ///
    /// # Errors
    ///
    /// Returns an error when the session or graph cannot be loaded.
    pub fn session_display_dag_with_warning(
        &self,
        id: &str,
    ) -> Result<Option<(crate::graph::ExecutionGraph, Option<String>)>> {
        let Some(graph) = self.session_dag(id)? else {
            return Ok(None);
        };
        let state = self.manager.load(id)?;
        match self
            .manager
            .load_config(&state)
            .and_then(crate::workflow::compile)
        {
            Ok(compiled) => {
                let compiled =
                    if state.execution_stage == crate::session::SessionExecutionStage::AfterPr {
                        compiled.to_after_pr_compiled()
                    } else {
                        compiled
                    };
                Ok(Some((
                    crate::flags::enabled_graph(&graph, &compiled, &state.flags),
                    None,
                )))
            }
            Err(error)
                if state.has_dag
                    || self.manager.dag_path(id).exists()
                    || self.manager.after_pr_dag_path(id).exists() =>
            {
                Ok(Some((
                    graph,
                    Some(format!(
                        "Flag filtering unavailable; showing persisted graph read-only: {error}"
                    )),
                )))
            }
            Err(error) => Err(error),
        }
    }

    /// Read the most recent session log lines.
    ///
    /// # Errors
    ///
    /// Returns an error when the log cannot be read for a reason other than it being absent.
    pub fn session_log(&self, id: &str, max_lines: Option<usize>) -> Result<String> {
        let limit = max_lines.unwrap_or(10_000);
        match read_log_tail(&self.manager.run_log_path(id), limit) {
            Ok(content) => Ok(content),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(CruiseError::Other(format!(
                "failed to read log for {id}: {error}"
            ))),
        }
    }

    /// List sessions eligible for Run All.
    ///
    /// # Errors
    ///
    /// Returns an error when the session store cannot be queried.
    pub fn run_all_candidates(&self) -> Result<Vec<SessionState>> {
        self.manager.run_all_candidates()
    }

    #[must_use]
    pub fn list_directory(&self, path: &str) -> Vec<DirectoryEntry> {
        let expanded = crate::new_session_history::expand_tilde(path);
        let Ok(entries) = std::fs::read_dir(expanded) else {
            return Vec::new();
        };
        let mut result = entries
            .flatten()
            .filter_map(|entry| {
                let file_type = entry.file_type().ok()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                (file_type.is_dir() && !name.starts_with('.')).then(|| DirectoryEntry {
                    name,
                    path: entry.path().to_string_lossy().into_owned(),
                })
            })
            .collect::<Vec<_>>();
        result.sort_by(|a, b| a.name.cmp(&b.name));
        result.truncate(50);
        result
    }

    /// List repositories visible to the forge CLI (`gh`, or `glab` when `CRUISE_FORGE=gitlab`).
    ///
    /// # Errors
    ///
    /// Returns an error when the forge CLI cannot run or reports failure.
    pub async fn list_repositories(&self) -> Result<Vec<String>> {
        if crate::forge::forge_override_from_env()? == Some(crate::forge::ForgeKind::GitLab) {
            let output = crate::step::command::run_process_output_cancelled(
                "glab",
                &["repo", "list", "--per-page", "100", "--output", "json"],
                None,
                None,
            )
            .await?;
            if !output.status.success() {
                return Err(CruiseError::Other(format!(
                    "glab repo list failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )));
            }
            let value: serde_json::Value = serde_json::from_slice(&output.stdout)
                .map_err(|e| CruiseError::Other(format!("invalid glab repo list output: {e}")))?;
            return Ok(value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("path_with_namespace").and_then(|p| p.as_str()))
                .map(ToString::to_string)
                .collect());
        }
        let output = crate::step::command::run_process_output_cancelled(
            "gh",
            &[
                "repo",
                "list",
                "--limit",
                "200",
                "--json",
                "nameWithOwner",
                "--jq",
                ".[].nameWithOwner",
            ],
            None,
            None,
        )
        .await?;
        if !output.status.success() {
            return Err(CruiseError::Other(format!(
                "gh repo list failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    /// Summarize recent new-session history.
    ///
    /// # Errors
    ///
    /// Returns an error when history cannot be loaded.
    pub fn new_session_history_summary(&self) -> Result<NewSessionHistorySummary> {
        let history = NewSessionHistory::load()?;
        let mut seen = std::collections::HashSet::new();
        let mut recent = Vec::new();
        let mut last_requested = None;
        let mut last_dir = None;
        for entry in &history.entries {
            if entry.working_dir.is_empty()
                || crate::new_session_history::is_temp_working_dir(&entry.working_dir)
            {
                continue;
            }
            if last_dir.is_none() {
                last_requested.clone_from(&entry.requested_config_path);
                last_dir = Some(entry.working_dir.clone());
            }
            if seen.insert(entry.working_dir.clone()) && recent.len() < 5 {
                recent.push(entry.working_dir.clone());
            }
        }
        Ok(NewSessionHistorySummary {
            last_requested_config_path: last_requested,
            last_working_dir: last_dir,
            recent_working_dirs: recent,
        })
    }

    /// Resolve workflow configuration and its session defaults.
    ///
    /// # Errors
    ///
    /// Returns an error when the working directory, configuration, or workflow is invalid.
    pub fn new_session_config_defaults(
        &self,
        base_dir: &std::path::Path,
        config_path: Option<&str>,
        repo: Option<&str>,
    ) -> Result<NewSessionConfigDefaults> {
        let base = if base_dir.as_os_str().is_empty() {
            webui_working_dir()?
        } else {
            PathBuf::from(crate::new_session_history::expand_tilde(
                &base_dir.to_string_lossy(),
            ))
        };
        let config_path = config_path.map(crate::new_session_history::expand_tilde);
        let (yaml, source) = crate::resolver::resolve_config_in_dir(config_path.as_deref(), &base)?;
        let clone_root = (repo.is_some() && base.starts_with(self.manager.clones_dir()))
            .then_some(base.as_path());
        let config_ref = SessionConfigRef::from_source(&source, clone_root)?;
        let project_dir = (repo.is_none() || (clone_root.is_some() && config_ref.is_snapshot()))
            .then_some(base.as_path());
        let config = crate::resolver::resolve_workflow_config(&yaml, &source, &base, project_dir)?;
        crate::config::validate_config(&config)?;
        let resolved_key = config_ref.stable_identity(repo, "defaults");
        let steps = crate::workflow::list_skippable_steps(&config)?;
        let after_pr_steps = crate::workflow::list_skippable_after_pr_steps(&config)?;
        let history = NewSessionHistory::load_best_effort();
        let base_string = base.to_string_lossy().into_owned();
        let default_skipped_steps =
            if let Some(repo) = repo.filter(|value| !value.trim().is_empty()) {
                history.latest_entry_for_scope(
                    crate::new_session_history::HistoryScope::Repo(repo),
                    &resolved_key,
                )
            } else {
                history.latest_entry_for_scope(
                    crate::new_session_history::HistoryScope::Directory(&base_string),
                    &resolved_key,
                )
            }
            .map(|entry| entry.skipped_steps.clone())
            .unwrap_or_default();
        let mut available = std::collections::HashSet::new();
        collect_skippable_step_ids(&steps, &mut available);
        collect_skippable_step_ids(&after_pr_steps, &mut available);
        let default_skipped_steps = default_skipped_steps
            .into_iter()
            .filter(|step| available.contains(step))
            .collect();
        Ok(NewSessionConfigDefaults {
            force_exec: config.force_exec(),
            steps,
            after_pr_steps,
            default_skipped_steps,
            resolved_config_key: resolved_key,
            flags: crate::flags::choices(&config),
        })
    }

    #[must_use]
    pub fn pending_prompts(&self, session_id: &str) -> Vec<PendingPrompt> {
        self.runtime.pending_prompts(session_id)
    }

    pub(crate) fn prompt_image(&self, session_id: &str, request_id: &str) -> Result<Vec<u8>> {
        self.runtime.prompt_image(session_id, request_id)
    }

    /// Update persisted session settings.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, cannot be loaded, or settings cannot be saved.
    pub fn update_settings(
        &self,
        id: &str,
        request: SessionSettingsRequest,
    ) -> Result<SessionState> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let current_step_update = match request.current_step_update {
            CurrentStepUpdateDto::Unchanged => CurrentStepUpdate::Unchanged,
            CurrentStepUpdateDto::Clear => CurrentStepUpdate::Clear,
            CurrentStepUpdateDto::Set(step) => CurrentStepUpdate::Set(step),
        };
        crate::session_edit::update_session_settings(
            &self.manager,
            id,
            SessionSettingsUpdate {
                config_path: request.config_path,
                skipped_steps: request.skipped_steps,
                current_step_update,
                flags: request.flags,
            },
        )
        .map(|(state, _)| state)
    }

    /// Update persisted session settings through the façade alias.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy or settings cannot be saved.
    pub fn edit_settings(&self, id: &str, request: SessionSettingsRequest) -> Result<SessionState> {
        self.update_settings(id, request)
    }

    /// Update the current workflow step for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, cannot be loaded, or the update cannot be saved.
    pub fn edit_current_step(
        &self,
        id: &str,
        update: CurrentStepUpdateDto,
    ) -> Result<SessionState> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let state = self.manager.load(id)?;
        let current_step_update = match update {
            CurrentStepUpdateDto::Unchanged => CurrentStepUpdate::Unchanged,
            CurrentStepUpdateDto::Clear => CurrentStepUpdate::Clear,
            CurrentStepUpdateDto::Set(step) => CurrentStepUpdate::Set(step),
        };
        crate::session_edit::update_session_settings(
            &self.manager,
            id,
            SessionSettingsUpdate {
                config_path: None,
                skipped_steps: state.skipped_steps,
                current_step_update,
                flags: None,
            },
        )
        .map(|(state, _)| state)
    }

    /// Create and persist an editable Draft. Initial persistence happens before
    /// any planning Started event can be emitted.
    ///
    /// # Errors
    ///
    /// Returns an error when the input, repository, configuration, attachments,
    /// or session persistence is invalid.
    pub fn create_session(&self, mut request: NewSessionRequest) -> Result<SessionState> {
        if request.input.trim().is_empty()
            && request.attachments.is_empty()
            && request.pr_number.is_none()
            && request.pr_target.is_none()
        {
            return Err(CruiseError::Other(
                "session input cannot be empty".to_string(),
            ));
        }
        let cwd = request_working_dir(&request)?;
        if !request.base_dir.as_os_str().is_empty() {
            let expanded =
                crate::new_session_history::expand_tilde(&request.base_dir.to_string_lossy());
            request.base_dir = resolve_request_path(Path::new(&expanded), &cwd);
        }
        request.config_path = request
            .config_path
            .as_deref()
            .map(|path| resolve_config_request_path(path, &cwd));
        request.attachments = request
            .attachments
            .iter()
            .map(|path| {
                let expanded = crate::new_session_history::expand_tilde(&path.to_string_lossy());
                resolve_request_path(Path::new(&expanded), &cwd)
            })
            .collect();
        let id = SessionManager::new_session_id();
        let manager = self.manager.clone();
        let result = create_session_inner(&manager, request, &id);
        if result.is_err() {
            // Session creation can fail before the plan endpoint is dispatched. Preserve
            // a plan root with the preallocated ID so this client-visible failure is observable.
            let operation = crate::telemetry::Operation::execution("plan", &id, None);
            operation.finish_result(&result);
        }
        if result.is_err() {
            let _ = manager.delete(&id);
            let clone = manager.clones_dir().join(&id);
            let _ = std::fs::remove_dir_all(clone);
        }
        result
    }

    /// Approve a planned session.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, not awaiting approval, has no usable plan, or cannot be saved.
    pub fn approve(&self, id: &str) -> Result<SessionState> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let mut state = self.manager.load(id)?;
        if !matches!(state.phase, SessionPhase::AwaitingApproval) {
            return Err(CruiseError::Other(format!(
                "session is in '{}' phase and cannot be approved",
                state.phase.label()
            )));
        }
        if state.plan_error.is_some() || !state.has_usable_plan(&self.manager.sessions_dir()) {
            return Err(CruiseError::Other(
                "session has no usable plan to approve".to_string(),
            ));
        }
        let create_pr = self.manager.load_config(&state)?.create_pr;
        state.approve();
        crate::repo_clone::cleanup_after_approval_checked(&self.manager, &mut state, create_pr)?;
        self.manager.save(&state)?;
        Ok(state)
    }
    /// Respond to a pending ask prompt.
    ///
    /// # Errors
    ///
    /// Returns an error when the prompt is stale, invalid, or no longer active.
    pub fn respond_to_ask(&self, session_id: &str, request_id: &str, answer: String) -> Result<()> {
        self.runtime.respond_to_ask(session_id, request_id, answer)
    }

    /// Respond to a pending option prompt.
    ///
    /// # Errors
    ///
    /// Returns an error when the prompt is stale, invalid, or no longer active.
    pub fn respond_to_option(
        &self,
        session_id: &str,
        request_id: &str,
        result: OptionResult,
    ) -> Result<()> {
        self.runtime
            .respond_to_option(session_id, request_id, result)
    }

    /// Use the session input as its plan.
    ///
    /// # Errors
    ///
    /// Returns an error when the session claim, plan staging, persistence, or
    /// event delivery fails.
    pub fn use_input_as_plan(
        &self,
        id: &str,
        sink: &dyn ApplicationEventSink,
    ) -> Result<SessionState> {
        let claim = self.runtime.try_begin(id, OperationKind::Generate)?;
        let state = self.manager.load(id)?;
        use_input_as_plan_inner(&self.manager, &self.runtime, id, &claim, state, sink)
    }

    /// Submit an instruction without acquiring the run's application claim.
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot be loaded or the instruction cannot be accepted.
    pub fn tell(
        &self,
        id: &str,
        content: String,
        origin: crate::instruction_inbox::Origin,
    ) -> Result<crate::instruction_inbox::Receipt> {
        self.runtime.ensure_not_managed(id)?;
        self.manager.load(id)?;
        crate::instruction_inbox::accept(
            &self.manager.sessions_dir(),
            id,
            crate::instruction_inbox::AcceptRequest {
                content,
                origin,
                dedupe_key: None,
            },
        )
    }

    /// Read the instruction ledger summary for a session.
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot be loaded or its instruction ledger cannot be read.
    pub fn pending_summary(&self, id: &str) -> Result<crate::instruction_inbox::InboxSummary> {
        self.manager.load(id)?;
        crate::instruction_inbox::summary(&self.manager.sessions_dir(), id)
    }

    /// Reset a session to its planned state.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, ineligible for reset, or cannot be saved.
    pub fn reset_to_planned(&self, id: &str) -> Result<SessionState> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let mut state = self.manager.load(id)?;
        if !matches!(
            state.phase,
            SessionPhase::Failed(_)
                | SessionPhase::PrFailed(_)
                | SessionPhase::Suspended
                | SessionPhase::Completed
                | SessionPhase::Planned
        ) {
            return Err(CruiseError::Other(format!(
                "session is in '{}' phase and cannot be reset",
                state.phase.label()
            )));
        }
        crate::instruction_inbox::expire_pending(
            &self.manager.sessions_dir(),
            id,
            "reset to planned",
        )?;
        state.reset_to_planned();
        self.manager.save(&state)?;
        step_conversation::clear_session(&self.manager.sessions_dir().join(id));
        Ok(state)
    }

    /// Delete a persisted session and its execution workspace.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, running, or cannot be cleaned up or deleted.
    pub fn delete_session(&self, id: &str) -> Result<()> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let state = self.manager.load(id)?;
        if matches!(state.phase, SessionPhase::Running) {
            return Err(CruiseError::Busy(format!("session {id} is running")));
        }
        self.cleanup_session_workspace(&state)?;
        self.manager.delete(id)
    }

    /// Discard a session awaiting approval.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, not awaiting approval, or cannot be cleaned up or deleted.
    pub fn discard_session(&self, id: &str) -> Result<()> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let state = self.manager.load(id)?;
        if !matches!(state.phase, SessionPhase::AwaitingApproval) {
            return Err(CruiseError::Other(format!(
                "session is in '{}' phase and cannot be discarded",
                state.phase.label()
            )));
        }
        self.cleanup_session_workspace(&state)?;
        self.manager.delete(id)
    }

    fn cleanup_session_workspace(&self, state: &SessionState) -> Result<()> {
        if state.repo.is_some() {
            crate::repo_clone::cleanup_session_workspace(&self.manager, state)
        } else if let (Some(path), Some(branch)) = (&state.worktree_path, &state.worktree_branch) {
            crate::worktree::cleanup_worktree(&crate::worktree::WorktreeContext {
                path: path.clone(),
                branch: branch.clone(),
                original_dir: state.base_dir.clone(),
                owns_branch: state.pr_target.is_none(),
            })
        } else {
            Ok(())
        }
    }

    #[must_use]
    pub fn cancel_session(&self, id: &str) -> bool {
        if self.runtime.ensure_not_managed(id).is_err() {
            return false;
        }
        self.runtime.cancel_session(id)
    }

    #[must_use]
    pub fn pause_session(&self, id: &str) -> bool {
        if self.runtime.ensure_not_managed(id).is_err() {
            return false;
        }
        self.runtime.pause_session(id)
    }

    /// Choose "fix the model" for a session whose final Quint check has found mismatches.
    ///
    /// Returns `true` when the running session stops its current work and drafts the
    /// change itself, and `false` when the choice was saved for the next resume.
    ///
    /// # Errors
    ///
    /// Returns an error before the first mismatch, while a changed model is already being
    /// drafted or reviewed, or when the session cannot be saved.
    pub fn fix_model(&self, id: &str) -> Result<bool> {
        self.runtime.ensure_not_managed(id)?;
        if self.runtime.request_model_fix(id)? {
            return Ok(true);
        }
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let mut state = self.manager.load_saved(id, "fixing the Quint model")?;
        ensure_no_live_foreign_runner(&state)?;
        quint::fix_saved_model(&self.manager, &mut state)?;
        self.manager.save(&state)?;
        Ok(false)
    }

    /// Whether [`Self::fix_model`] currently applies to `state`.
    #[must_use]
    pub fn can_fix_model(&self, state: &SessionState) -> bool {
        state.managed_child.is_none() && quint::can_fix_model(&self.manager, state)
    }

    #[must_use]
    pub fn cancel_run_all(&self) -> bool {
        self.runtime.cancel_batch(None)
    }

    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "central policy for session menu actions"
    )]
    pub fn capabilities(&self, state: &SessionState) -> Vec<SessionAction> {
        if state.managed_child.is_some() {
            return if state.worktree_branch.is_some() {
                vec![SessionAction::ViewDiff]
            } else {
                Vec::new()
            };
        }
        let live_foreign_runner = matches!(
            &state.phase,
            SessionPhase::Planned | SessionPhase::Failed(_) | SessionPhase::Suspended
        ) && state.live_foreign_runner_pid().is_some();
        if state.exec && matches!(state.phase, SessionPhase::Failed(_)) {
            return if live_foreign_runner || self.runtime.active_identity(&state.id).is_some() {
                Vec::new()
            } else {
                let mut actions = vec![SessionAction::Resume, SessionAction::Delete];
                if self.can_fix_model(state) {
                    actions.insert(1, SessionAction::FixModel);
                }
                actions
            };
        }
        let usable_plan =
            state.plan_error.is_none() && state.has_usable_plan(&self.manager.sessions_dir());
        let mut actions = Vec::new();
        if state.worktree_branch.is_some() && !matches!(state.phase, SessionPhase::PrFailed(_)) {
            actions.push(SessionAction::ViewDiff);
        }
        match &state.phase {
            SessionPhase::Draft => actions.extend([SessionAction::Generate, SessionAction::Delete]),
            SessionPhase::AwaitingInput => {
                if state.awaiting_input {
                    actions.push(SessionAction::Answer);
                }
                actions.push(SessionAction::Generate);
                if self.runtime.active_identity(&state.id).is_some() {
                    actions.push(SessionAction::Cancel);
                }
                actions.push(SessionAction::Delete);
            }
            SessionPhase::AwaitingApproval => {
                Self::add_approval_actions(state, usable_plan, &mut actions);
            }
            SessionPhase::Planned => {
                if usable_plan {
                    actions.push(SessionAction::RunWorktree);
                    if state.repo.is_none() && state.pr_target.is_none() {
                        actions.push(SessionAction::RunCurrentBranch);
                    }
                    if state.pr_target.is_none() {
                        actions.push(SessionAction::Publish);
                    }
                    actions.extend([
                        SessionAction::Fix,
                        SessionAction::Ask,
                        SessionAction::Verify,
                    ]);
                }
                actions.extend([SessionAction::EditSettings, SessionAction::Delete]);
            }
            SessionPhase::Running => {
                if self.runtime.active_identity(&state.id).is_some() {
                    actions.push(SessionAction::Cancel);
                }
                if self.runtime.active_identity(&state.id).is_some() || state.is_runner_alive() {
                    actions.push(SessionAction::Tell);
                }
            }
            SessionPhase::Failed(_) => actions.extend([
                SessionAction::Retry,
                SessionAction::ResetToPlanned,
                SessionAction::EditSettings,
                SessionAction::EditCurrentStep,
                SessionAction::Delete,
            ]),
            SessionPhase::PrFailed(_) => {
                actions.push(SessionAction::CreatePr);
                if state.pr_url.is_some() {
                    actions.push(SessionAction::OpenPr);
                }
                if state.worktree_branch.is_some() {
                    actions.push(SessionAction::ViewDiff);
                }
                Self::add_local_merge_actions(state, &mut actions);
                actions.extend([SessionAction::ResetToPlanned, SessionAction::Delete]);
            }
            SessionPhase::Suspended => actions.extend([
                SessionAction::Resume,
                SessionAction::ResetToPlanned,
                SessionAction::EditSettings,
                SessionAction::EditCurrentStep,
                SessionAction::Delete,
            ]),
            SessionPhase::Completed => {
                if state.pr_url.is_some() {
                    actions.push(SessionAction::OpenPr);
                    actions.push(SessionAction::MergePr);
                }
                Self::add_local_merge_actions(state, &mut actions);
                actions.extend([SessionAction::ResetToPlanned, SessionAction::Delete]);
            }
        }
        if live_foreign_runner {
            actions.retain(|action| {
                !matches!(
                    action,
                    SessionAction::RunWorktree
                        | SessionAction::RunCurrentBranch
                        | SessionAction::Resume
                        | SessionAction::Retry
                )
            });
        }
        if !live_foreign_runner && self.can_fix_model(state) {
            actions.push(SessionAction::FixModel);
        }
        if self.has_planning_claim(state) && !actions.contains(&SessionAction::Cancel) {
            actions.push(SessionAction::Cancel);
        }
        actions
    }

    fn has_planning_claim(&self, state: &SessionState) -> bool {
        matches!(
            self.runtime.active_operation(&state.id),
            Some(
                OperationKind::Generate
                    | OperationKind::Fix
                    | OperationKind::Ask
                    | OperationKind::Verify
                    | OperationKind::Replan
                    | OperationKind::Run
                    | OperationKind::CreatePr
            )
        )
    }

    fn add_approval_actions(
        state: &SessionState,
        usable_plan: bool,
        actions: &mut Vec<SessionAction>,
    ) {
        if usable_plan {
            actions.push(SessionAction::Approve);
            if state.pr_target.is_none() {
                actions.push(SessionAction::Publish);
            }
            actions.extend([
                SessionAction::Fix,
                SessionAction::Ask,
                SessionAction::Verify,
            ]);
        } else {
            actions.extend([SessionAction::Fix, SessionAction::Generate]);
        }
        actions.push(SessionAction::Discard);
    }

    fn add_local_merge_actions(state: &SessionState, actions: &mut Vec<SessionAction>) {
        if crate::local_merge::can_stage_locally(state) {
            actions.push(SessionAction::StageLocalMerge);
        }
        if crate::local_merge::can_merge_locally(state) {
            actions.push(SessionAction::MergeLocally);
        }
    }

    fn validate_plan_request_text(operation: OperationKind, request: &PlanRequest) -> Result<()> {
        let has_text = request.feedback.is_some() || request.question.is_some();
        if has_text && !matches!(operation, OperationKind::Fix | OperationKind::Ask) {
            let message = if operation == OperationKind::Replan {
                "replan does not accept feedback; use fix".to_string()
            } else {
                format!("{operation:?} cannot render this planning input")
            };
            return Err(CruiseError::Other(message));
        }
        Ok(())
    }
    async fn plan_with_operation(
        &self,
        id: &str,
        request: PlanRequest,
        sink: Arc<dyn ApplicationEventSink>,
        operation: OperationKind,
    ) -> Result<SessionState> {
        self.plan_with_operation_named(id, request, sink, operation, execution_kind(operation))
            .await
    }

    async fn plan_with_operation_named(
        &self,
        id: &str,
        request: PlanRequest,
        sink: Arc<dyn ApplicationEventSink>,
        operation: OperationKind,
        execution_name: &'static str,
    ) -> Result<SessionState> {
        let claim = self.claim_plan_operation(id, operation, &request)?;
        self.plan_with_claim(id, request, sink, operation, execution_name, claim)
            .await
    }

    pub(crate) fn claim_plan_operation(
        &self,
        id: &str,
        operation: OperationKind,
        request: &PlanRequest,
    ) -> Result<OperationClaim> {
        Self::validate_plan_request_text(operation, request)?;
        if operation == OperationKind::Ask
            && request
                .question
                .as_deref()
                .is_some_and(|question| question.trim().is_empty())
        {
            return Err(CruiseError::Other("question must not be empty".to_string()));
        }
        let claim = self.runtime.try_begin(id, operation)?;
        let state = self.manager.load(id)?;
        ensure_no_live_foreign_runner(&state)?;
        if !planning_operation_allowed(&state, operation) {
            return Err(CruiseError::Other(format!(
                "session {id} is not in a phase for this planning action"
            )));
        }
        if !request.skip_planning
            && let Err(error) =
                crate::trust::check_with(Some(&state.base_dir), state.trust_workspace)
        {
            // Keep the reason on a session that has no plan to fall back to.
            if !state.has_usable_plan(&self.manager.sessions_dir()) {
                let mut state = state;
                state.plan_error = Some(error.to_string());
                self.manager.save(&state)?;
            }
            return Err(error);
        }
        Ok(claim)
    }

    pub(crate) async fn plan_with_claim(
        &self,
        id: &str,
        request: PlanRequest,
        sink: Arc<dyn ApplicationEventSink>,
        operation: OperationKind,
        execution_name: &'static str,
        claim: OperationClaim,
    ) -> Result<SessionState> {
        let execution = crate::telemetry::Operation::execution(execution_name, id, None);
        let trust_workspace = self
            .manager
            .load(id)
            .is_ok_and(|state| state.trust_workspace);
        let operation_future = async {
            let _quiet = crate::console_mode::quiet_guard();
            let preparation = crate::telemetry::Operation::phase("prepare");
            let context_result = async {
                start_plan_context(
                    &self.manager,
                    id,
                    operation,
                    &request,
                    claim,
                    &*sink,
                    Some(&execution),
                )
            }
            .with_context(preparation.context())
            .await;
            if context_result.is_err() {
                preparation.finish_result(&context_result);
                let Err(error) = context_result else {
                    unreachable!()
                };
                sink.send(ApplicationEvent::PlanFailed {
                    session_id: id.to_owned(),
                    error: error.to_string(),
                })?;
                return Err(error);
            }
            let mut context = context_result?;
            execution.set_workflow(&context.state.config);
            let config_result = prepare_plan(&self.manager, &mut context, &request)
                .with_context(preparation.context())
                .await;
            preparation.finish_result(&config_result);
            let workspace_dir = config_result
                .is_ok()
                .then_some(context.state.base_dir.as_path());
            execution.set_session_paths(&context.state.base_dir, workspace_dir);

            let plan_result = match config_result {
                Err(error) => Err(error),
                Ok(config) => {
                    execute_plan(
                        &self.manager,
                        &self.runtime,
                        &mut context,
                        &request,
                        operation,
                        &sink,
                        &config,
                    )
                    .await
                }
            };

            let finalize = crate::telemetry::Operation::phase("finalize");
            let result = async {
                finish_plan(
                    &self.manager,
                    &self.runtime,
                    operation,
                    &request,
                    &*sink,
                    &mut context,
                    plan_result,
                )
            }
            .with_context(finalize.context())
            .await;
            finalize.finish_result(&result);
            result
        }
        .with_context(execution.context());
        let result = crate::trust::scoped(trust_workspace, operation_future).await;
        finish_session_operation(execution, &result, false);
        sink.operation_finished(id)?;
        result
    }
    /// Apply feedback to a session plan.
    ///
    /// # Errors
    ///
    /// Returns an error when planning, session persistence, or event delivery fails.
    pub async fn fix(
        &self,
        id: &str,
        feedback: String,
        context: Option<crate::request_context::RequestContext>,
        sink: Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        let request = PlanRequest {
            feedback: Some(feedback),
            interactive: Interactive::new(true),
            context,
            ..PlanRequest::default()
        };
        self.plan_with_operation(id, request, sink, OperationKind::Fix)
            .await
    }

    /// Ask a planning question and update the session plan.
    ///
    /// # Errors
    ///
    /// Returns an error when the question is empty or planning, persistence, or event delivery fails.
    pub async fn ask(
        &self,
        id: &str,
        question: String,
        context: Option<crate::request_context::RequestContext>,
        sink: Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        if question.trim().is_empty() {
            return Err(CruiseError::Other("question must not be empty".to_string()));
        }
        let request = PlanRequest {
            question: Some(question),
            context,
            ..PlanRequest::default()
        };
        self.plan_with_operation(id, request, sink, OperationKind::Ask)
            .await
    }

    /// Verify formal specifications derived from the saved plan without changing it.
    ///
    /// # Errors
    ///
    /// Returns an error when verification, session persistence, or event delivery fails.
    pub async fn verify(
        &self,
        id: &str,
        context: Option<crate::request_context::RequestContext>,
        sink: Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        self.plan_with_operation(
            id,
            PlanRequest {
                context,
                ..PlanRequest::default()
            },
            sink,
            OperationKind::Verify,
        )
        .await
    }

    /// Replan a session after settings change, without user feedback or questions.
    ///
    /// # Errors
    ///
    /// Returns an error when user text is supplied, planning, persistence, or event delivery fails.
    pub async fn replan(
        &self,
        id: &str,
        request: PlanRequest,
        sink: Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        self.plan_with_operation(id, request, sink, OperationKind::Replan)
            .await
    }
    /// Generate a session plan.
    ///
    /// # Errors
    ///
    /// Returns an error when planning, session persistence, or event delivery fails.
    pub async fn generate(
        &self,
        id: &str,
        request: PlanRequest,
        sink: Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        self.plan_with_operation(id, request, sink, OperationKind::Generate)
            .await
    }

    /// Generate a plan for the `cruise plan` client command.
    ///
    /// # Errors
    ///
    /// Returns an error when planning, session persistence, or event delivery fails.
    pub async fn generate_from_cli(
        &self,
        id: &str,
        request: PlanRequest,
        sink: Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        self.plan_with_operation_named(id, request, sink, OperationKind::Generate, "plan")
            .await
    }

    /// Reconcile persisted running state with the active operation registry.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be loaded.
    pub fn reconcile_session(&self, id: &str) -> Result<SessionState> {
        let mut state = self.manager.load(id)?;
        self.manager
            .reconcile_running_phase(&mut state, self.runtime.active_identity(id).is_some());
        Ok(state)
    }

    /// Opaque token that changes whenever the session view's disk inputs change.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be loaded.
    pub fn session_view_version(&self, id: &str) -> Result<String> {
        use std::hash::{Hash, Hasher};

        let (mut state, mut fingerprint) = self.manager.load_with_fingerprint(id)?;
        if self
            .manager
            .reconcile_running_phase(&mut state, self.runtime.active_identity(id).is_some())
        {
            fingerprint = self.manager.load_with_fingerprint(id)?.1;
        }
        let mut hasher = std::hash::DefaultHasher::new();
        fingerprint.hash(&mut hasher);
        for path in [
            state.plan_path(&self.manager.sessions_dir()),
            self.manager.dag_path(id),
        ] {
            std::fs::metadata(&path)
                .ok()
                .map(|meta| (meta.len(), meta.modified().ok()))
                .hash(&mut hasher);
        }
        self.runtime.active_operation(id).hash(&mut hasher);
        Ok(format!("{:016x}", hasher.finish()))
    }

    /// Publish a session plan as an issue.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy, not publishable, or publishing fails.
    pub fn publish(
        &self,
        id: &str,
        trigger_cruise: bool,
    ) -> Result<crate::issue_publish::PublishedIssue> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let state = self.manager.load(id)?;
        if !matches!(
            state.phase,
            SessionPhase::AwaitingApproval | SessionPhase::Planned
        ) {
            return Err(CruiseError::Other(format!(
                "session is in '{}' phase and cannot be published",
                state.phase.label()
            )));
        }
        if state.plan_error.is_some() || !state.has_usable_plan(&self.manager.sessions_dir()) {
            return Err(CruiseError::Other(
                "session has no usable plan to publish".to_string(),
            ));
        }
        crate::issue_publish::publish_plan_issue_and_delete(&self.manager, state, trigger_cruise)
    }

    /// Clean sessions whose pull requests have been handled.
    ///
    /// # Errors
    ///
    /// Returns an error when sessions cannot be listed or claims cannot be acquired.
    pub fn clean(&self) -> Result<crate::session::CleanupReport> {
        let _quiet = crate::console_mode::quiet_guard();
        let mut skipped = std::collections::HashSet::new();
        let mut claims = Vec::new();
        for state in self.manager.list()? {
            if state.managed_child.is_some() {
                skipped.insert(state.id);
                continue;
            }
            match self.runtime.try_begin(&state.id, OperationKind::Mutate) {
                Ok(claim) => claims.push(claim),
                Err(CruiseError::Busy(_)) => {
                    skipped.insert(state.id);
                }
                Err(error) => return Err(error),
            }
        }
        let report = self.manager.cleanup_by_pr_status_skipping(&skipped);
        drop(claims);
        report
    }

    /// Run one eligible session while forwarding log events to an optional sink.
    ///
    /// # Errors
    ///
    /// Returns an error when parallelism, session setup, execution, or event delivery fails.
    pub async fn run_all_with_parallelism_provider<P>(
        &self,
        parallelism_provider: P,
        context: Option<crate::request_context::RequestContext>,
        sink: Arc<dyn ApplicationEventSink>,
        log_sink: Option<Arc<dyn LogSink>>,
    ) -> Result<Vec<SessionState>>
    where
        P: Fn() -> Result<usize> + Send + Sync + 'static,
    {
        let max_attempts = self.app_config()?.run_all_auto_requeue_max_attempts;
        run::run_all_with_overrides(
            self,
            parallelism_provider,
            max_attempts,
            (context, false),
            sink,
            log_sink,
        )
        .await
    }

    /// Reject a persisted runner owned by another live Cruise process.
    ///
    /// # Errors
    ///
    /// Returns `Busy` when another process is still executing the session.
    pub fn preflight_no_live_foreign_runner(&self, id: &str) -> Result<()> {
        let state = self.manager.load(id)?;
        ensure_no_live_foreign_runner(&state)
    }

    /// Check agent credentials before accepting a run request.
    ///
    /// # Errors
    ///
    /// Returns a configuration or authentication error without changing session state.
    pub fn preflight_run_auth(&self, id: &str, request: &RunRequest) -> Result<()> {
        let state = self.manager.load(id)?;
        ensure_no_live_foreign_runner(&state)?;
        if !matches!(
            state.phase,
            SessionPhase::Planned
                | SessionPhase::Running
                | SessionPhase::Suspended
                | SessionPhase::Failed(_)
        ) || (!state.exec
            && (state.plan_error.is_some() || !state.has_usable_plan(&self.manager.sessions_dir())))
        {
            return Ok(());
        }
        crate::trust::check_with(
            Some(&state.base_dir),
            state.trust_workspace || request.trust_workspace,
        )?;
        let config_env = request
            .context
            .as_ref()
            .map_or(crate::config::ConfigEnv::Process, |context| {
                crate::config::ConfigEnv::Snapshot(&context.config_env)
            });
        let config = self.manager.load_config_with_env(&state, config_env)?;
        ensure_run_agent_auth(
            &self.manager,
            &state,
            &config,
            execution_workspace_mode(&state, request.workspace_mode),
            request.flags.as_ref().unwrap_or(&state.flags),
        )
    }
    /// Run one session while forwarding log events to an optional sink.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is busy or execution, persistence, or event delivery fails.
    pub async fn run_with_log_sink(
        &self,
        id: &str,
        request: RunRequest,
        sink: Arc<dyn ApplicationEventSink>,
        log_sink: Option<Arc<dyn LogSink>>,
    ) -> Result<SessionState> {
        let claim = self.runtime.try_begin(id, OperationKind::Run)?;
        self.run_with_claim_and_log_sink(claim, request, sink, log_sink)
            .await
    }

    pub(crate) async fn run_with_claim_and_log_sink(
        &self,
        claim: OperationClaim,
        request: RunRequest,
        sink: Arc<dyn ApplicationEventSink>,
        log_sink: Option<Arc<dyn LogSink>>,
    ) -> Result<SessionState> {
        let id = claim.session_id().to_owned();
        let state = self.manager.load_saved(&id, "starting a run")?;
        let quint = if state.managed_child.is_some() {
            crate::manager_coordinator::validate_claimed_child(self, &claim, &state)?
        } else {
            None
        };
        let result = self
            .run_claimed(
                &id,
                &claim,
                request,
                Arc::clone(&sink),
                (log_sink, false, quint),
            )
            .await;
        drop(claim);
        sink.operation_finished(&id)?;
        result
    }

    /// Retry publication without executing the workflow again.
    ///
    /// # Errors
    ///
    /// Returns an error if the session cannot be published, saved, or is cancelled.
    pub async fn create_pr(
        &self,
        id: &str,
        context: Option<crate::request_context::RequestContext>,
        sink: Arc<dyn ApplicationEventSink>,
        log_sink: Option<Arc<dyn LogSink>>,
    ) -> Result<SessionState> {
        let prepared = self.prepare_create_pr_operation(id, context).await?;
        self.run_create_pr_operation(id, prepared, sink, log_sink)
            .await
    }

    pub(crate) async fn prepare_create_pr_operation(
        &self,
        id: &str,
        context: Option<crate::request_context::RequestContext>,
    ) -> Result<PreparedCreatePr> {
        let claim = self.runtime().try_begin(id, OperationKind::CreatePr)?;
        let manager = self.manager.clone();
        let setup_context = opentelemetry::Context::current();
        tokio::task::spawn_blocking(move || {
            let _guard = setup_context.attach();
            let session_id = claim.session_id().to_owned();
            let execution = crate::telemetry::Operation::execution("create_pr", &session_id, None);
            match prepare_create_pr(&manager, &session_id, context.as_ref(), &execution) {
                Ok(setup) => Ok(PreparedCreatePr {
                    claim,
                    setup,
                    execution,
                }),
                Err(error) => {
                    let result: Result<PreparedCreatePr> = Err(error);
                    execution.finish_result(&result);
                    result
                }
            }
        })
        .await
        .map_err(|error| CruiseError::Other(format!("Create PR setup worker failed: {error}")))?
    }

    pub(crate) async fn run_create_pr_operation(
        &self,
        id: &str,
        prepared: PreparedCreatePr,
        sink: Arc<dyn ApplicationEventSink>,
        log_sink: Option<Arc<dyn LogSink>>,
    ) -> Result<SessionState> {
        let PreparedCreatePr {
            claim,
            setup,
            execution,
        } = prepared;
        let terminal_sink = Arc::clone(&sink);
        let trust_workspace = setup.state.trust_workspace;
        let publication = self
            .create_pr_claimed(id, &claim, setup, sink, log_sink)
            .with_context(execution.context());
        let result = crate::trust::scoped(trust_workspace, publication).await;
        finish_session_operation(execution, &result, false);
        terminal_sink.operation_finished(id)?;
        result
    }

    async fn create_pr_claimed(
        &self,
        id: &str,
        claim: &OperationClaim,
        mut setup: CreatePrSetup,
        sink: Arc<dyn ApplicationEventSink>,
        log_sink: Option<Arc<dyn LogSink>>,
    ) -> Result<SessionState> {
        let handlers = runtime_run_handlers(claim, &sink, id);
        let logger = crate::session::SessionLogger::new(self.manager.run_log_path(id));
        let on_log = run_log_callback(logger, id.to_string(), log_sink, false);
        let result = async {
            send_create_pr_started(sink.as_ref(), id)?;
            let manager = self.manager.clone();
            let persist =
                |snapshot: &SessionState| persist_create_pr_session(&manager, claim, snapshot);
            ensure_create_pr_execution_id(&mut setup.state, &persist)?;
            crate::retry::with_active_policy(setup.retry_policy.clone(), async {
                self.execute_create_pr_publication(
                    id, claim, &mut setup, &handlers, &on_log, &persist,
                )
                .await
            })
            .await
        }
        .await;
        let CreatePrSetup {
            state,
            compiled,
            ctx,
            ..
        } = setup;
        self.finish_create_pr(id, claim, sink.as_ref(), state, (&compiled, &ctx), result)
    }

    async fn execute_create_pr_publication(
        &self,
        id: &str,
        claim: &OperationClaim,
        setup: &mut CreatePrSetup,
        handlers: &RuntimeRunHandlers,
        on_log: &crate::step::command::StepLogCallback<'_>,
        persist: &(dyn Fn(&SessionState) -> Result<()> + Send + Sync),
    ) -> Result<()> {
        let outcome = crate::worktree_pr::publish_worktree_pr(
            &setup.ctx,
            &setup.compiled,
            &mut setup.vars,
            &mut setup.state,
            DEFAULT_RATE_LIMIT_RETRIES,
            &setup.skipped_steps,
            &setup.flags,
            Some(&claim.token),
            Some(on_log),
            None,
            Some(persist),
        )
        .await?;
        if matches!(outcome, crate::worktree_pr::PublicationOutcome::Created) {
            if !setup.compiled.after_pr.is_empty() {
                setup.state.execution_stage = crate::session::SessionExecutionStage::AfterPr;
                setup.state.current_step = None;
                setup.state.current_step_is_node_id = false;
                persist(&setup.state)?;
            }
            let checkpoint_path = self.manager.after_pr_dag_path(id);
            let checkpoint = |node: &crate::engine::NodeCheckpoint<'_>,
                              graph: &crate::graph::ExecutionGraph| {
                if self.runtime.persist_if_active(claim, || {
                    crate::graph::persistence::save_graph(graph, &checkpoint_path)?;
                    let mut snapshot = self.manager.load(id)?;
                    snapshot.execution_stage = crate::session::SessionExecutionStage::AfterPr;
                    snapshot.current_step = Some(node.node_id.clone());
                    snapshot.current_step_is_node_id = true;
                    self.manager.save(&snapshot)
                })? {
                    Ok(())
                } else {
                    Err(CruiseError::Interrupted)
                }
            };
            let result = crate::worktree_pr::run_after_pr_steps_with_checkpoint(
                &setup.compiled,
                Some(id),
                &mut setup.vars,
                &mut setup.tracker,
                setup.max_retries,
                DEFAULT_RATE_LIMIT_RETRIES,
                &setup.ctx.path,
                &setup.skipped_steps,
                &setup.flags,
                Some(&claim.token),
                &handlers.option,
                Some(on_log),
                None,
                Some(&handlers.ask),
                Some(crate::worktree_pr::AfterPrCheckpoint {
                    execution_id: setup.state.execution_id.as_deref(),
                    resume: None,
                }),
                &checkpoint,
            )
            .await;
            let saved = self.manager.load(id)?;
            setup.state.execution_stage = saved.execution_stage;
            setup.state.current_step = saved.current_step;
            setup.state.current_step_is_node_id = saved.current_step_is_node_id;
            result?;
        }
        Ok(())
    }

    fn finish_create_pr(
        &self,
        id: &str,
        claim: &OperationClaim,
        sink: &dyn ApplicationEventSink,
        mut state: SessionState,
        publication: (
            &crate::workflow::CompiledWorkflow,
            &crate::worktree::WorktreeContext,
        ),
        result: Result<()>,
    ) -> Result<SessionState> {
        let (compiled, ctx) = publication;
        if matches!(result, Err(CruiseError::Interrupted)) || claim.token().is_cancelled() {
            let mut saved = self.manager.load(id)?;
            if saved.execution_stage == crate::session::SessionExecutionStage::AfterPr {
                saved.phase = SessionPhase::Suspended;
                saved.clear_pending_input();
                saved.clear_runner();
                self.manager.save(&saved)?;
            }
            sink.send(ApplicationEvent::RunCancelled {
                session_id: id.to_string(),
            })?;
            return Err(CruiseError::Interrupted);
        }
        if let Err(error) = result {
            state.phase = crate::session::phase_for_run_error(&error);
            state.pr_skipped_reason = None;
            state.completed_at = Some(crate::session::current_iso8601());
            state.clear_pending_input();
            state.clear_runner();
            if !self
                .runtime
                .commit_if_active(claim, || self.manager.save(&state))?
            {
                sink.send(ApplicationEvent::RunCancelled {
                    session_id: id.to_string(),
                })?;
                return Err(CruiseError::Interrupted);
            }
            sink.send(ApplicationEvent::RunFailed {
                session_id: id.to_string(),
                error: error.to_string(),
            })?;
            return Err(error);
        }
        step_conversation::clear_session(&self.manager.sessions_dir().join(id));
        state.phase = SessionPhase::Completed;
        state.completed_at = Some(crate::session::current_iso8601());
        state.clear_runner();
        state.current_step = None;
        preserve_workspace_evidence(&self.manager, id, sink, &mut state, &ctx.path);
        match self.runtime.commit_if_active(claim, || {
            // Persist completion before destructive cleanup, then persist any cleared
            // workspace metadata while the same claim still owns the commit gate.
            self.manager.save(&state)?;
            cleanup_completed_pr(&self.manager, &mut state, compiled, Some(ctx));
            if let Err(error) = self.manager.save(&state) {
                crate::status_eprintln!("warning: failed to save cleanup metadata: {error}");
            }
            Ok(())
        }) {
            Ok(true) => {}
            Ok(false) => {
                sink.send(ApplicationEvent::RunCancelled {
                    session_id: id.to_string(),
                })?;
                return Err(CruiseError::Interrupted);
            }
            Err(error) => {
                let message = match &state.pr_url {
                    Some(url) => {
                        format!("PR created at {url} but saving the session failed: {error}")
                    }
                    None => format!("saving the session after publication failed: {error}"),
                };
                state.phase = SessionPhase::PrFailed(message.clone());
                let _ = self
                    .runtime
                    .commit_if_active(claim, || self.manager.save(&state));
                let _ = sink.send(ApplicationEvent::RunFailed {
                    session_id: id.to_string(),
                    error: message.clone(),
                });
                return Err(CruiseError::PrPublicationFailed(message));
            }
        }
        if let Some(url) = &state.pr_url {
            sink.send(ApplicationEvent::PrCreated {
                session_id: id.to_string(),
                url: url.clone(),
            })?;
        }
        sink.send(ApplicationEvent::RunFinished {
            session_id: id.to_string(),
            phase: state.phase.label().to_string(),
        })?;
        Ok(state)
    }

    /// Fetch the merge status of the session's pull request.
    ///
    /// # Errors
    ///
    /// Returns an error when the session has no pull request or gh fails.
    pub fn inspect_pr_for_merge(&self, id: &str) -> Result<PrMergeStatus> {
        let state = self.manager.load(id)?;
        let url = Self::mergeable_pr_url(&state)?;
        crate::pr_merge::inspect(&url)
    }

    /// Merge the session's pull request with the chosen method.
    ///
    /// # Errors
    ///
    /// Returns an error when the session is not mergeable or gh fails.
    pub fn merge_pr(&self, id: &str, method: PrMergeMethod) -> Result<MergePrOutcome> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let state = self.manager.load(id)?;
        let url = Self::mergeable_pr_url(&state)?;
        let before = crate::pr_merge::inspect(&url)?;
        if before.state != "OPEN" {
            return Err(CruiseError::Other(format!(
                "pull request is {}; run `cruise clean` to remove the session",
                before.state
            )));
        }
        crate::pr_merge::merge(&url, method)?;
        let after = crate::pr_merge::inspect(&url).map_err(|e| {
            CruiseError::Other(format!(
                "merge was requested but the PR state could not be confirmed ({e}); run `cruise clean` to re-check"
            ))
        })?;
        if after.state == "OPEN" {
            return Ok(MergePrOutcome::Pending);
        }
        self.cleanup_session_workspace(&state)?;
        self.manager.delete(id)?;
        Ok(MergePrOutcome::Cleaned)
    }

    /// Squash the session branch into its base checkout, optionally cleaning up.
    ///
    /// # Errors
    /// Returns an error if the session is busy, ineligible, or the merge fails.
    pub fn local_merge(&self, id: &str, mode: LocalMergeMode) -> Result<LocalMergeOutcome> {
        let _claim = self.runtime.try_begin(id, OperationKind::Mutate)?;
        let mut state = self.manager.load(id)?;
        let outcome = crate::local_merge::merge_session(
            &mut state,
            mode,
            |state| self.manager.save(state),
            crate::worktree::cleanup_worktree,
        )?;
        if matches!(outcome, LocalMergeOutcome::Merged) {
            self.manager.delete(id)?;
        }
        Ok(outcome)
    }

    fn mergeable_pr_url(state: &SessionState) -> Result<String> {
        match (&state.phase, &state.pr_url) {
            (SessionPhase::Completed, Some(url)) => Ok(url.clone()),
            _ => Err(CruiseError::Other(format!(
                "session {} is not a completed session with a pull request",
                state.id
            ))),
        }
    }

    /// Return the pull request URL recorded for a session.
    ///
    /// # Errors
    ///
    /// Returns an error when the session cannot be loaded or has no pull request URL.
    pub fn open_pr(&self, id: &str) -> Result<String> {
        let state = self.manager.load(id)?;
        state
            .pr_url
            .ok_or_else(|| CruiseError::Other(format!("session {id} has no pull request")))
    }
    fn persist_setup_failure(
        &self,
        id: &str,
        error: CruiseError,
        sink: &Arc<dyn ApplicationEventSink>,
        workspace_state: Option<&SessionState>,
    ) -> Result<SessionState> {
        let mut state = match self.manager.load(id) {
            Ok(state) => state,
            Err(persist_error) => {
                return Err(log_persistence_failure_and_return_original(
                    &self.manager,
                    id,
                    "failed to load session while persisting setup failure",
                    &persist_error,
                    error,
                ));
            }
        };
        if let Some(workspace) = workspace_state {
            state.worktree_path.clone_from(&workspace.worktree_path);
            state.worktree_branch.clone_from(&workspace.worktree_branch);
            state
                .worktree_base_branch
                .clone_from(&workspace.worktree_base_branch);
            state
                .worktree_base_ref
                .clone_from(&workspace.worktree_base_ref);
        }
        if matches!(state.phase, SessionPhase::PrFailed(_)) {
            return Err(CruiseError::Other(format!(
                "Session {id} is PR Failed. Use Create PR in `cruise list` to retry publishing."
            )));
        }
        let message = error.to_string();
        state.pr_skipped_reason = None;
        if matches!(&error, CruiseError::Interrupted) {
            if !(state.exec && matches!(state.phase, SessionPhase::Failed(_))) {
                state.phase = SessionPhase::Suspended;
                state.clear_pending_input();
                state.clear_runner();
                if let Err(persist_error) = self.manager.save(&state) {
                    return Err(log_persistence_failure_and_return_original(
                        &self.manager,
                        id,
                        "failed to persist setup failure state",
                        &persist_error,
                        error,
                    ));
                }
            }
            sink.send(ApplicationEvent::RunCancelled {
                session_id: id.to_string(),
            })?;
        } else {
            state.phase = SessionPhase::Failed(message.clone());
            state.completed_at = Some(crate::session::current_iso8601());
            state.clear_pending_input();
            state.clear_runner();
            if let Err(persist_error) =
                save_run_failure(&self.manager, id, &**sink, &state, message)
            {
                return Err(log_persistence_failure_and_return_original(
                    &self.manager,
                    id,
                    "failed to persist setup failure state",
                    &persist_error,
                    error,
                ));
            }
        }
        Err(error)
    }

    async fn finish_setup_failure(
        &self,
        id: &str,
        is_exec: bool,
        error: CruiseError,
        sink: &Arc<dyn ApplicationEventSink>,
    ) -> Result<SessionState> {
        let finalize = crate::telemetry::Operation::phase("finalize");
        let result = async {
            if !is_exec
                && matches!(
                    &error,
                    CruiseError::AgentAuthExpired(_)
                        | CruiseError::BaseCiFailed(_)
                        | CruiseError::Untrusted(_)
                )
            {
                sink.send(ApplicationEvent::RunFailed {
                    session_id: id.to_string(),
                    error: error.to_string(),
                })?;
                Err(error)
            } else {
                self.persist_setup_failure(id, error, sink, None)
            }
        }
        .with_context(finalize.context())
        .await;
        finalize.finish_result(&result);
        result
    }

    async fn run_claimed(
        &self,
        id: &str,
        claim: &OperationClaim,
        request: RunRequest,
        sink: Arc<dyn ApplicationEventSink>,
        (log_sink, batch_started, quint): (
            Option<Arc<dyn LogSink>>,
            bool,
            Option<crate::manager::quint::Binding>,
        ),
    ) -> Result<SessionState> {
        let _sleep_guard = crate::sleep_guard::prevent_sleep_for_run();
        let initial_session = self.manager.load(id).ok();
        let is_exec = initial_session.as_ref().is_some_and(|state| state.exec);
        // Exec is a distinct CLI operation even though its session follows the run path.
        let execution =
            crate::telemetry::Operation::execution(if is_exec { "exec" } else { "run" }, id, None);
        let terminal_sink = Arc::clone(&sink);
        if let Some(state) = initial_session.as_ref() {
            execution.set_workflow(&state.config);
        }
        let mut unresolved_failed_steps = false;
        let status_sink = log_sink.as_ref().map(|log_sink| {
            let log_sink = Arc::clone(log_sink);
            let session_id = id.to_owned();
            Arc::new(move |text: &str| {
                let _ = log_sink.try_send(LogEvent {
                    session_id: Some(session_id.clone()),
                    stream: EventStream::Info,
                    text: text.to_owned(),
                    batch: batch_started,
                });
            }) as crate::console_mode::StatusOutputSink
        });
        let trust_workspace = request.trust_workspace
            || initial_session
                .as_ref()
                .is_some_and(|state| state.trust_workspace);
        let run = self.run_claimed_inner(
            claim,
            request,
            sink,
            (log_sink, batch_started, quint.as_ref()),
            &mut unresolved_failed_steps,
            (&execution, initial_session.as_ref()),
        );
        let result = if let Some(status_sink) = status_sink {
            let run = crate::console_mode::scope_status_sink(status_sink, run)
                .with_context(execution.context());
            crate::trust::scoped(trust_workspace, run).await
        } else {
            crate::trust::scoped(trust_workspace, run.with_context(execution.context())).await
        };
        let execution_context = execution.context();
        if claim.pause_requested() && matches!(&result, Err(CruiseError::Interrupted)) {
            execution.finish("paused");
        } else {
            finish_session_operation(execution, &result, unresolved_failed_steps);
        }
        if is_exec && result.is_ok() {
            let _guard = execution_context.attach();
            self.manager.dispose_completed_exec(id);
        }
        if batch_started {
            terminal_sink.operation_finished(id)?;
        }
        result
    }
    #[expect(
        clippy::too_many_lines,
        reason = "run admission and execution share one claim"
    )]
    async fn run_claimed_inner(
        &self,
        claim: &OperationClaim,
        request: RunRequest,
        sink: Arc<dyn ApplicationEventSink>,
        (log_sink, batch_started, quint): (
            Option<Arc<dyn LogSink>>,
            bool,
            Option<&crate::manager::quint::Binding>,
        ),
        unresolved_failed_steps: &mut bool,
        (execution, initial_session): (&crate::telemetry::Operation, Option<&SessionState>),
    ) -> Result<SessionState> {
        let _quiet = crate::console_mode::quiet_guard();
        let id = claim.session_id();
        let prepare = crate::telemetry::Operation::phase("prepare");
        let setup_result = prepare_run_setup(&self.manager, id, claim, &request)
            .with_context(prepare.context())
            .await;
        let Ok(mut setup) = setup_result else {
            prepare.finish_result(&setup_result);
            let Err(error) = setup_result else {
                unreachable!("failed setup cannot succeed")
            };
            if let Some(state) = initial_session {
                execution.set_session_paths(&state.base_dir, None);
            }
            return self
                .finish_setup_failure(
                    id,
                    initial_session.is_some_and(|state| state.exec),
                    error,
                    &sink,
                )
                .await;
        };
        execution.set_session_paths(&setup.state.base_dir, Some(setup.workspace.path()));

        if claim.token().is_cancelled() {
            let cancelled: Result<()> = Err(CruiseError::Interrupted);
            prepare.finish_result(&cancelled);
            let finalize = crate::telemetry::Operation::phase("finalize");
            let result: Result<SessionState> =
                async { self.persist_cancelled_run(id, &mut setup, &*sink) }
                    .with_context(finalize.context())
                    .await;
            finalize.finish_result(&result);
            return result;
        }

        let inputs_result = prepare_run_inputs(&self.manager, &mut setup, claim, quint);
        if inputs_result.is_err() {
            prepare.finish_result(&inputs_result);
            let Err(error) = inputs_result else {
                unreachable!()
            };
            let finalize = crate::telemetry::Operation::phase("finalize");
            let result = async {
                if let Err(cleanup_error) = cleanup_new_execution_workspace(
                    &self.manager,
                    &mut setup.state,
                    &setup.workspace,
                    setup.repo_clone_created,
                ) {
                    log_execution_workspace_cleanup_failure(&self.manager, id, &cleanup_error);
                }
                self.persist_setup_failure(id, error, &sink, Some(&setup.state))
            }
            .with_context(finalize.context())
            .await;
            finalize.finish_result(&result);
            return result;
        }
        let mut inputs = inputs_result?;
        let instructions = crate::instruction_inbox::open_run_inbox(&self.manager, id);
        let started = emit_run_started(&self.manager, id, &*sink, &mut setup, batch_started);
        prepare.finish_result(&started);
        started?;

        let execution_result = execute_run(
            &self.manager,
            claim,
            &mut setup,
            &mut inputs,
            sink.clone(),
            (log_sink, batch_started),
            instructions.as_ref(),
        )
        .await;
        *unresolved_failed_steps = execution_result.as_ref().is_ok_and(|failed| *failed > 0);
        let finalize = crate::telemetry::Operation::phase("finalize");
        let execution_result = execution_result.and_then(|failed| {
            if (setup.state.exec || setup.state.managed_child.is_some()) && failed > 0 {
                Err(CruiseError::Other(format!(
                    "workflow completed with {failed} failed step(s)"
                )))
            } else {
                Ok(())
            }
        });
        let result = async {
            finish_run(
                &self.manager,
                &self.runtime,
                id,
                claim,
                &*sink,
                &mut setup,
                execution_result,
            )
        }
        .with_context(finalize.context())
        .await;
        crate::instruction_inbox::close_run_inbox(
            instructions,
            &setup.state.phase,
            &crate::session::SessionLogger::new(self.manager.run_log_path(id)),
        );
        finalize.finish_result(&result);
        result
    }

    fn persist_cancelled_run(
        &self,
        id: &str,
        setup: &mut RunSetup,
        sink: &dyn ApplicationEventSink,
    ) -> Result<SessionState> {
        if let Err(cleanup_error) = cleanup_new_execution_workspace(
            &self.manager,
            &mut setup.state,
            &setup.workspace,
            setup.repo_clone_created,
        ) {
            log_execution_workspace_cleanup_failure(&self.manager, id, &cleanup_error);
        }
        if !(setup.state.exec && matches!(setup.state.phase, SessionPhase::Failed(_))) {
            setup.state.phase = SessionPhase::Suspended;
            setup.state.pr_skipped_reason = None;
            setup.state.clear_pending_input();
            setup.state.clear_runner();
            if let Err(persist_error) = self.manager.save(&setup.state) {
                return Err(log_persistence_failure_and_return_original(
                    &self.manager,
                    id,
                    "failed to persist cancelled run state",
                    &persist_error,
                    CruiseError::Interrupted,
                ));
            }
        }
        sink.send(ApplicationEvent::RunCancelled {
            session_id: id.to_string(),
        })?;
        Err(CruiseError::Interrupted)
    }
}

fn send_create_pr_started(sink: &dyn ApplicationEventSink, id: &str) -> Result<()> {
    sink.send(ApplicationEvent::RunStarted {
        session_id: id.to_string(),
    })?;
    sink.send(ApplicationEvent::RunPhase {
        session_id: id.to_string(),
        phase: "Creating PR".to_string(),
    })
}

fn persist_create_pr_session(
    manager: &SessionManager,
    claim: &OperationClaim,
    snapshot: &SessionState,
) -> Result<()> {
    if claim
        .runtime
        .persist_if_active(claim, || manager.save(snapshot))?
    {
        Ok(())
    } else {
        Err(CruiseError::Interrupted)
    }
}
fn ensure_create_pr_execution_id(
    state: &mut SessionState,
    persist: &dyn Fn(&SessionState) -> Result<()>,
) -> Result<()> {
    if state.execution_id.is_none() {
        state.execution_id = Some(uuid::Uuid::new_v4().to_string());
        persist(state)?;
    }
    Ok(())
}

struct CreatePrSetup {
    state: SessionState,
    compiled: crate::workflow::CompiledWorkflow,
    ctx: crate::worktree::WorktreeContext,
    max_retries: usize,
    retry_policy: Option<Arc<crate::retry::RetryPolicy>>,
    vars: crate::variable::VariableStore,
    tracker: crate::file_tracker::FileTracker,
    skipped_steps: Vec<String>,
    flags: crate::flags::FlagValues,
}

pub(crate) struct PreparedCreatePr {
    claim: OperationClaim,
    setup: CreatePrSetup,
    execution: crate::telemetry::Operation,
}

fn prepare_create_pr(
    manager: &SessionManager,
    id: &str,
    context: Option<&crate::request_context::RequestContext>,
    execution: &crate::telemetry::Operation,
) -> Result<CreatePrSetup> {
    let state = manager.load(id)?;
    let base_dir = state.base_dir.clone();
    let result = (|| {
        if !matches!(state.phase, SessionPhase::PrFailed(_)) {
            return Err(CruiseError::Other(format!(
                "session {id} is in '{}' phase; Create PR applies only to PR Failed sessions",
                state.phase.label()
            )));
        }
        let config_env = context.map_or(crate::config::ConfigEnv::Process, |context| {
            crate::config::ConfigEnv::Snapshot(&context.config_env)
        });
        let config = manager.load_config_with_env(&state, config_env)?;
        crate::config::validate_config(&config)?;
        let max_retries = crate::config::resolve_effective_max_retries(None, &config);
        crate::config::validate_group_retry_budget(&config, max_retries)?;
        let retry_policy = crate::retry::policy_for_config(config.retry.clone());
        let compiled = crate::workflow::compile(config)?;
        if !compiled.create_pr {
            return Err(CruiseError::Other(
                "pull-request creation is disabled by the workflow config".to_string(),
            ));
        }
        // After-PR steps would otherwise run on the host, whatever the runner is
        // set to by now.
        #[cfg(feature = "microvm-experimental")]
        if state.microvm_imported_ref.is_some() || runner_is_microvm()? {
            ensure_runner_admits(&state, &compiled, WorkspaceMode::Worktree)?;
        }
        let ctx = state.worktree_context().ok_or_else(|| {
            CruiseError::Other(format!(
                "worktree for {id} is missing; use Reset to Planned and Run to recreate it"
            ))
        })?;
        crate::trust::check_with(Some(&ctx.path), state.trust_workspace)?;
        let sessions_dir = manager.sessions_dir();
        let mut vars = state.pr_workflow_vars.clone().unwrap_or_else(|| {
            crate::variable::VariableStore::new(state.template_input(&sessions_dir))
        });
        vars.set_named_file(crate::session::PLAN_VAR, state.plan_path(&sessions_dir));
        vars.set_artifacts_root(state.artifacts_path(&sessions_dir));
        let tracker = crate::file_tracker::FileTracker::with_root(ctx.path.clone());
        let skipped_steps = state.skipped_steps.clone();
        let flags = state.flags.clone();
        Ok(CreatePrSetup {
            state,
            compiled,
            ctx,
            max_retries,
            retry_policy,
            vars,
            tracker,
            skipped_steps,
            flags,
        })
    })();
    let setup = result.inspect_err(|_| execution.set_session_paths(&base_dir, None))?;
    execution.set_session_paths(&setup.state.base_dir, Some(setup.ctx.path.as_path()));
    Ok(setup)
}

struct RunSetup {
    state: SessionState,
    compiled: crate::workflow::CompiledWorkflow,
    workspace: crate::workspace::ExecutionWorkspace,
    repo_clone_created: bool,
    max_retries: usize,
    rate_limit_retries: usize,
    retry_policy: Option<Arc<crate::retry::RetryPolicy>>,
    dag: crate::graph::ExecutionGraph,
    exec_resume: Option<crate::graph::persistence::ExecResume>,
    config_context: Option<crate::request_context::RequestContext>,
    /// The runner, decided once when the run is set up.
    microvm: bool,
}

/// The live config reloader of a run. A microVM run gets none: a reloaded
/// workflow would bring steps the admission matrix never saw, and a prompt
/// step would run on the host.
fn run_config_reloader(
    microvm: bool,
    reference: &crate::session_config::SessionConfigRef,
    defaults_dir: Option<PathBuf>,
    max_retries: usize,
    config_env: Option<std::collections::BTreeMap<String, String>>,
) -> Option<Box<dyn Fn() -> Result<Option<crate::engine::ReloadedWorkflow>> + Send + Sync>> {
    if microvm {
        return None;
    }
    crate::session_config::config_reloader_for_reference(
        reference,
        defaults_dir,
        max_retries,
        config_env,
    )
}

/// Whether the configured runner is the microVM. Read once per run, at setup.
fn runner_is_microvm() -> Result<bool> {
    #[cfg(feature = "microvm-experimental")]
    {
        Ok(crate::app_config::AppConfig::load_runtime()?.runner
            == crate::microvm::config::Runner::Microvm)
    }
    #[cfg(not(feature = "microvm-experimental"))]
    {
        Ok(false)
    }
}

fn prepare_run_workspace(
    manager: &SessionManager,
    runtime_handle: &tokio::runtime::Handle,
    state: &mut SessionState,
    workspace_mode: WorkspaceMode,
    token: &CancellationToken,
) -> Result<(crate::workspace::ExecutionWorkspace, bool)> {
    let repo_clone_created = state.repo.is_some()
        && !state.exec
        && runtime_handle.block_on(crate::repo_clone::ensure_repo_session_workspace_cancelled(
            manager, state, token,
        ))?;
    let workspace =
        match crate::workspace::prepare_execution_workspace(manager, state, workspace_mode) {
            Ok(workspace) => workspace,
            Err(error) => {
                if workspace_mode == WorkspaceMode::Worktree && state.managed_child.is_none() {
                    let _ = std::fs::remove_dir_all(manager.worktrees_dir().join(&state.id));
                }
                if repo_clone_created {
                    let _ = std::fs::remove_dir_all(manager.clones_dir().join(&state.id));
                }
                return Err(error);
            }
        };
    Ok((workspace, repo_clone_created))
}

fn prepare_run_execution_workspace(
    manager: &SessionManager,
    runtime_handle: &tokio::runtime::Handle,
    state: &mut SessionState,
    workspace_mode: WorkspaceMode,
    after_pr: bool,
    token: &CancellationToken,
) -> Result<(crate::workspace::ExecutionWorkspace, bool)> {
    let workspace_phase = crate::telemetry::Operation::phase("workspace");
    let workspace_result = (|| {
        let (workspace, repo_clone_created) = if after_pr {
            let ctx = state
                .worktree_context()
                .filter(|ctx| ctx.path.is_dir())
                .ok_or_else(|| {
                    CruiseError::Other(
                        "Cannot resume after-PR steps without the original worktree".into(),
                    )
                })?;
            if state.pr_url.is_none() {
                return Err(CruiseError::Other(
                    "Cannot resume after-PR steps without a PR URL".into(),
                ));
            }
            (
                crate::workspace::ExecutionWorkspace::Worktree { ctx, reused: true },
                false,
            )
        } else {
            prepare_run_workspace(manager, runtime_handle, state, workspace_mode, token)?
        };
        crate::workspace::update_session_workspace(state, &workspace);
        log_execution_workspace(&workspace);
        state.workspace_mode = workspace_mode;
        Ok((workspace, repo_clone_created))
    })();
    workspace_phase.finish_result(&workspace_result);
    workspace_result
}

fn log_execution_workspace(workspace: &crate::workspace::ExecutionWorkspace) {
    match workspace {
        crate::workspace::ExecutionWorkspace::Worktree { ctx, reused } => {
            let suffix = if *reused { " (reused)" } else { "" };
            crate::status_eprintln!(
                "{} worktree: {}{}",
                console::style("->").cyan(),
                ctx.path.display(),
                suffix
            );
        }
        crate::workspace::ExecutionWorkspace::CurrentBranch { path } => {
            crate::status_eprintln!(
                "{} current branch: {}",
                console::style("->").cyan(),
                path.display()
            );
        }
    }
}

#[derive(Default)]
struct RunSetupOptions {
    requested_mode: Option<WorkspaceMode>,
    max_retries_override: Option<usize>,
    rate_limit_retries: usize,
    flags_override: Option<crate::flags::FlagValues>,
    cleanup_after_pr_override: Option<bool>,
    config_context: Option<crate::request_context::RequestContext>,
    trust_workspace: bool,
}

struct PreparedRunGraph {
    compiled: crate::workflow::CompiledWorkflow,
    max_retries: usize,
    retry_policy: Option<Arc<crate::retry::RetryPolicy>>,
    dag: crate::graph::ExecutionGraph,
    exec_resume: Option<crate::graph::persistence::ExecResume>,
}
fn execution_workspace_mode(
    state: &SessionState,
    requested_mode: Option<WorkspaceMode>,
) -> WorkspaceMode {
    if state.pr_target.is_some()
        || state.execution_stage == crate::session::SessionExecutionStage::AfterPr
    {
        WorkspaceMode::Worktree
    } else if state.exec {
        WorkspaceMode::CurrentBranch
    } else if state.repo.is_some() {
        WorkspaceMode::Worktree
    } else {
        requested_mode.unwrap_or(state.workspace_mode)
    }
}

fn ensure_run_agent_auth(
    manager: &SessionManager,
    state: &SessionState,
    config: &crate::config::WorkflowConfig,
    workspace_mode: WorkspaceMode,
    flags: &crate::flags::FlagValues,
) -> Result<()> {
    let execution_dir = match workspace_mode {
        WorkspaceMode::Worktree => manager.worktrees_dir().join(&state.id),
        WorkspaceMode::CurrentBranch => state.base_dir.clone(),
    };
    crate::agent_auth::ensure_agents_authenticated(
        config,
        crate::agent_auth::AuthScope::Execution {
            flags,
            skipped_steps: &state.skipped_steps,
        },
        Some(&execution_dir),
    )
}
fn setup_run_blocking(
    manager: &SessionManager,
    runtime_handle: &tokio::runtime::Handle,
    id: &str,
    token: &CancellationToken,
    options: RunSetupOptions,
) -> Result<RunSetup> {
    let mut state = manager.load_saved(id, "starting a run")?;
    ensure_no_live_foreign_runner(&state)?;
    if let Some(cleanup) = options.cleanup_after_pr_override {
        state.cleanup_after_pr_override = Some(cleanup);
    }
    if !matches!(
        state.phase,
        SessionPhase::Planned
            | SessionPhase::Running
            | SessionPhase::Suspended
            | SessionPhase::Failed(_)
    ) {
        return Err(CruiseError::Other(format!("session {id} is not runnable")));
    }
    // Exec sessions run without a plan; their `plan.md` is an empty placeholder.
    if !state.exec
        && (state.plan_error.is_some() || !state.has_usable_plan(&manager.sessions_dir()))
    {
        return Err(CruiseError::Other(format!(
            "session {id} has no usable plan; retry planning first"
        )));
    }
    if token.is_cancelled() {
        return Err(CruiseError::Interrupted);
    }
    state.trust_workspace |= options.trust_workspace;
    crate::trust::check_with(Some(&state.base_dir), state.trust_workspace)?;
    let config_env = options
        .config_context
        .as_ref()
        .map_or(crate::config::ConfigEnv::Process, |context| {
            crate::config::ConfigEnv::Snapshot(&context.config_env)
        });
    let config = manager.load_config_with_env(&state, config_env)?;
    if let Some(flags) = options.flags_override {
        crate::flags::validate_names(&config, &flags)?;
        state.flags = flags;
    }
    crate::quint_workflow::configure(&config, &mut state)?;
    if state.pr_target.is_some() {
        crate::pr_review_fix::validate_workflow(&config)?;
    }
    let after_pr = state.execution_stage == crate::session::SessionExecutionStage::AfterPr;
    let workspace_mode = execution_workspace_mode(&state, options.requested_mode);
    quint::ensure_written_code(&state, workspace_mode)?;
    ensure_run_agent_auth(manager, &state, &config, workspace_mode, &state.flags)?;
    let microvm = runner_is_microvm()?;
    let graph = prepare_run_graph(
        manager,
        id,
        &state,
        config,
        after_pr,
        options.max_retries_override,
        microvm || state.microvm_run,
    )?;
    #[cfg(feature = "microvm-experimental")]
    if microvm {
        ensure_runner_admits(&state, &graph.compiled, workspace_mode)?;
    }
    crate::base_ci::ensure_base_ci_not_failing(&state)?;
    if !after_pr && (state.repo.is_some() || state.pr_target.is_some()) {
        crate::forge::ensure_forge_available(crate::forge::session_forge(&state))?;
    }
    let (workspace, repo_clone_created) = prepare_run_execution_workspace(
        manager,
        runtime_handle,
        &mut state,
        workspace_mode,
        after_pr,
        token,
    )?;
    // A clone or a worktree without a back link is judged where it runs.
    crate::trust::check_with(Some(workspace.path()), state.trust_workspace)?;
    Ok(RunSetup {
        state,
        compiled: graph.compiled,
        workspace,
        repo_clone_created,
        max_retries: graph.max_retries,
        rate_limit_retries: options.rate_limit_retries,
        retry_policy: graph.retry_policy,
        dag: graph.dag,
        exec_resume: graph.exec_resume,
        config_context: options.config_context,
        microvm,
    })
}

/// Admission for `runner: microvm` (DESIGN §6), before any workspace exists.
/// Every unsupported feature is listed at once. Off unix the launch path does
/// not exist, so a run that passes the matrix is still refused there.
#[cfg(feature = "microvm-experimental")]
fn ensure_runner_admits(
    state: &SessionState,
    compiled: &crate::workflow::CompiledWorkflow,
    workspace_mode: WorkspaceMode,
) -> Result<()> {
    use crate::microvm::admission;
    let feature_evidence = state.flags.get("evidence") == Some(&true);
    let quint_review = state
        .quint_run
        .as_ref()
        .is_some_and(crate::quint_workflow::Run::enabled);
    let shape = admission::RunShape {
        existing_pr: state.pr_target.is_some(),
        attachments: !state.attachments.is_empty(),
        manager_task: state.managed_child.is_some(),
        ..admission::shape_of(
            compiled,
            workspace_mode,
            state.exec,
            feature_evidence,
            quint_review,
        )
    };
    let refused = admission::refusals(&shape);
    if !refused.is_empty() {
        return Err(CruiseError::Other(admission::refusal_message(&refused)));
    }
    #[cfg(not(unix))]
    {
        return Err(CruiseError::Other(
            "runner: microvm is not available on this platform; set runner: local in the app configuration".into(),
        ));
    }
    #[cfg(unix)]
    Ok(())
}

fn prepare_run_graph(
    manager: &SessionManager,
    id: &str,
    state: &SessionState,
    config: crate::config::WorkflowConfig,
    after_pr: bool,
    max_retries_override: Option<usize>,
    fresh_graph: bool,
) -> Result<PreparedRunGraph> {
    let max_retries = crate::config::resolve_effective_max_retries(
        state.exec_retry_budget(max_retries_override),
        &config,
    );
    crate::config::validate_group_retry_budget(&config, max_retries)?;
    let retry_policy = crate::retry::policy_for_config(config.retry.clone());
    let compiled = crate::workflow::compile(config)?;
    if state.pr_target.is_some() && !after_pr {
        crate::pr_review_fix::validate_effective_workflow(
            &compiled,
            &state.flags,
            &state.skipped_steps,
        )?;
    }
    let mut dag = crate::graph::build_graph(&compiled, max_retries)?;
    let mut exec_resume = None;
    let entry = if after_pr {
        dag.start.clone()
    } else if state.exec
        && !state
            .quint_run
            .as_ref()
            .is_some_and(crate::quint_workflow::Run::finalizing)
    {
        let failed = matches!(state.phase, SessionPhase::Failed(_));
        let selection = crate::graph::prepare_exec_resume(
            &mut dag,
            &manager.dag_path(id),
            state.has_dag || state.current_step.is_some(),
            failed,
            state.execution_id.as_deref(),
        )?;
        let entry = selection.node.clone();
        if failed || selection.rewound {
            exec_resume = Some(selection);
        }
        entry
    } else if fresh_graph {
        // A microVM run starts a fresh VM seeded from the host worktree,
        // which never receives the guest-side effects of earlier steps.
        // Resuming mid-graph would skip steps whose work is not in the VM,
        // so the workflow restarts from its first step. A local run after a
        // microVM run does too, and so gets no guest text from its checkpoint.
        dag.state.execution_id.clone_from(&state.execution_id);
        dag.start.clone()
    } else {
        crate::graph::persistence::prepare_resume(
            &mut dag,
            &manager.dag_path(id),
            state.has_dag,
            state.current_step.as_deref(),
            state.current_step_is_node_id,
            state.execution_id.as_deref(),
        )?
    };
    if !after_pr {
        crate::graph::validation::validate_workflow(
            &compiled,
            &dag,
            &entry,
            &crate::flags::preflight_skips(&compiled, &state.flags, &state.skipped_steps),
        )?;
    }
    Ok(PreparedRunGraph {
        compiled,
        max_retries,
        retry_policy,
        dag,
        exec_resume,
    })
}
async fn prepare_run_setup(
    manager: &SessionManager,
    id: &str,
    claim: &OperationClaim,
    request: &RunRequest,
) -> Result<RunSetup> {
    let runtime_handle = tokio::runtime::Handle::current();
    let setup_manager = manager.clone();
    let setup_token = claim.token();
    let setup_id = id.to_string();
    let options = RunSetupOptions {
        requested_mode: request.workspace_mode,
        max_retries_override: request.max_retries,
        rate_limit_retries: request.rate_limit_retries,
        flags_override: request.flags.clone(),
        cleanup_after_pr_override: request.cleanup_after_pr,
        config_context: request.context.clone(),
        trust_workspace: request.trust_workspace,
    };
    let setup_context = opentelemetry::Context::current();
    let status_sink = crate::console_mode::capture_status_sink();
    tokio::task::spawn_blocking(move || {
        let _guard = setup_context.attach();
        let _status_guard = status_sink.map(crate::console_mode::install_thread_status_sink);
        setup_run_blocking(
            &setup_manager,
            &runtime_handle,
            &setup_id,
            &setup_token,
            options,
        )
    })
    .await
    .map_err(|error| CruiseError::Other(format!("run setup worker failed: {error}")))?
}
struct RunInputs {
    vars: crate::variable::VariableStore,
    tracker: crate::file_tracker::FileTracker,
    skipped_steps: Vec<String>,
    flags: crate::flags::FlagValues,
}

fn prepare_run_inputs(
    manager: &SessionManager,
    setup: &mut RunSetup,
    claim: &OperationClaim,
    quint: Option<&crate::manager::quint::Binding>,
) -> Result<RunInputs> {
    let plan_path = setup.state.plan_path(&manager.sessions_dir());
    let mut vars = setup.state.run_variables(&manager.sessions_dir())?;
    vars.set_named_file(crate::session::PLAN_VAR, plan_path);
    vars.set_artifacts_root(setup.state.artifacts_path(&manager.sessions_dir()));
    if let Some(binding) = quint {
        vars.set_named_file(
            crate::manager::quint::VARIABLE,
            binding.verified_child_file(manager, &setup.state)?,
        );
    }
    let tracker = crate::file_tracker::FileTracker::with_root(setup.workspace.path().to_path_buf());
    let is_exec = setup.state.exec;
    let mut persist = || {
        if let Some(selection) = setup.exec_resume.as_ref().filter(|resume| resume.rewound) {
            // The graph is authoritative even if the display-state save fails.
            crate::graph::persistence::save_graph(&setup.dag, &manager.dag_path(&setup.state.id))?;
            setup.state.current_step = Some(selection.node.clone());
            setup.state.current_step_is_node_id = true;
            setup.state.has_dag = true;
        }
        if setup.state.microvm_run
            && setup.state.execution_stage == crate::session::SessionExecutionStage::Main
        {
            // Once the flag below is cleared, nothing else keeps a run from
            // continuing at the guest's position. So the position goes first.
            match std::fs::remove_file(manager.dag_path(&setup.state.id)) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => {}
            }
            setup.state.current_step = None;
            setup.state.current_step_is_node_id = false;
            setup.state.has_dag = false;
        }
        setup.state.pr_skipped_reason = None;
        // Only this run's own import may be published after it.
        setup.state.microvm_imported_ref = None;
        setup.state.microvm_run = setup.microvm;
        setup.state.phase = SessionPhase::Running;
        setup.state.set_runner_to_current_process();
        manager.save(&setup.state)
    };
    if is_exec {
        if !claim.runtime.persist_if_active(claim, persist)? {
            return Err(CruiseError::Interrupted);
        }
    } else {
        persist()?;
    }
    Ok(RunInputs {
        vars,
        tracker,
        skipped_steps: setup.state.skipped_steps.clone(),
        flags: setup.state.flags.clone(),
    })
}

fn emit_run_started(
    manager: &SessionManager,
    id: &str,
    sink: &dyn ApplicationEventSink,
    setup: &mut RunSetup,
    batch_started: bool,
) -> Result<()> {
    if batch_started
        && let Err(error) = sink.send(ApplicationEvent::BatchSessionStarted { id: id.to_string() })
    {
        setup.state.phase = SessionPhase::Failed(error.to_string());
        setup.state.pr_skipped_reason = None;
        setup.state.completed_at = Some(crate::session::current_iso8601());
        setup.state.clear_pending_input();
        let _ = manager.save(&setup.state);
        return Err(error);
    }
    if let Err(error) = sink.send(ApplicationEvent::RunStarted {
        session_id: id.to_string(),
    }) {
        setup.state.phase = SessionPhase::Failed(error.to_string());
        setup.state.pr_skipped_reason = None;
        setup.state.completed_at = Some(crate::session::current_iso8601());
        setup.state.clear_pending_input();
        let _ = manager.save(&setup.state);
        return Err(error);
    }
    if let Some(selection) = &setup.exec_resume {
        crate::status_eprintln!("Resuming exec at step '{}'.", selection.node);
    }
    Ok(())
}

fn run_log_callback(
    logger: crate::session::SessionLogger,
    id: String,
    log_sink: Option<Arc<dyn LogSink>>,
    batch_started: bool,
) -> impl Fn(&str, &str) + Send + Sync + 'static {
    let status_sink_active = crate::console_mode::has_status_sink();
    move |stream: &str, text: &str| {
        let stream_kind = match stream {
            "stdout" => EventStream::Stdout,
            "stderr" => EventStream::Stderr,
            _ => EventStream::Info,
        };
        logger.write(&format!("[{stream}] {text}"));
        if (stream_kind != EventStream::Info || !status_sink_active)
            && let Some(log_sink) = log_sink.as_ref()
        {
            let _ = log_sink.try_send(LogEvent {
                session_id: Some(id.clone()),
                stream: stream_kind,
                text: text.to_string(),
                batch: batch_started,
            });
        }
    }
}

fn node_checkpoint_callback(
    manager: SessionManager,
    id: String,
    path: PathBuf,
) -> impl for<'a> Fn(&crate::engine::NodeCheckpoint<'a>, &crate::graph::ExecutionGraph) -> Result<()>
+ Send
+ Sync
+ 'static {
    move |checkpoint, checkpoint_dag| {
        crate::graph::persistence::save_graph(checkpoint_dag, &path)?;
        let mut state = manager.load(&id)?;
        state.current_step = Some(checkpoint.node_id.clone());
        state.current_step_is_node_id = true;
        state.has_dag = true;
        manager.save(&state)
    }
}

async fn run_engine_steps(
    ctx: &crate::engine::ExecutionContext<'_>,
    retry_policy: Option<&Arc<crate::retry::RetryPolicy>>,
    vars: &mut crate::variable::VariableStore,
    tracker: &mut crate::file_tracker::FileTracker,
    dag: &mut crate::graph::ExecutionGraph,
    on_node_start: &(
         dyn Fn(&crate::engine::NodeCheckpoint<'_>, &crate::graph::ExecutionGraph) -> Result<()>
             + Send
             + Sync
     ),
    exec: bool,
) -> Result<crate::engine::ExecutionResult> {
    crate::retry::with_active_policy(
        retry_policy.cloned(),
        crate::engine::execute_steps_with_graph_mode(ctx, vars, tracker, dag, on_node_start, exec),
    )
    .await
}

fn persist_after_pr_checkpoint(
    manager: &SessionManager,
    claim: &OperationClaim,
    checkpoint_path: &Path,
    id: &str,
    target_url: Option<&str>,
    node: &crate::engine::NodeCheckpoint<'_>,
    graph: &crate::graph::ExecutionGraph,
) -> Result<()> {
    if claim.runtime.persist_if_active(claim, || {
        crate::graph::persistence::save_graph(graph, checkpoint_path)?;
        let mut state = manager.load(id)?;
        if state.pr_url.is_none() {
            state.pr_url = target_url.map(str::to_owned);
        }
        state.execution_stage = crate::session::SessionExecutionStage::AfterPr;
        state.current_step = Some(node.node_id.clone());
        state.current_step_is_node_id = true;
        manager.save(&state)
    })? {
        Ok(())
    } else {
        Err(CruiseError::Interrupted)
    }
}
fn persist_created_pr(
    manager: &SessionManager,
    claim: &OperationClaim,
    sink: &dyn ApplicationEventSink,
    snapshot: &SessionState,
) -> Result<()> {
    if !claim
        .runtime
        .persist_if_active(claim, || manager.save(snapshot))?
    {
        return Err(CruiseError::Interrupted);
    }
    let url = snapshot
        .pr_url
        .clone()
        .ok_or_else(|| CruiseError::Other("PR creation completed without a URL".to_string()))?;
    sink.send(ApplicationEvent::PrCreated {
        session_id: snapshot.id.clone(),
        url,
    })
}

struct WorktreeRun<'a> {
    instructions: Option<&'a crate::instruction_inbox::RunInbox>,
    manager: &'a SessionManager,
    sink: &'a Arc<dyn ApplicationEventSink>,
    worktree: &'a crate::worktree::WorktreeContext,
    claim: &'a OperationClaim,
    handlers: &'a RuntimeRunHandlers,
}

impl WorktreeRun<'_> {
    async fn execute(
        self,
        setup: &mut RunSetup,
        inputs: &mut RunInputs,
        on_log: &crate::step::command::StepLogCallback<'_>,
    ) -> Result<()> {
        if self.claim.token().is_cancelled() {
            return Err(CruiseError::Interrupted);
        }
        if !setup.compiled.create_pr && setup.state.pr_target.is_none() {
            setup.state.pr_skipped_reason = Some(crate::session::PrSkippedReason::Disabled);
            crate::worktree_pr::log_after_pr_skipped(
                &setup.compiled,
                &inputs.flags,
                &inputs.skipped_steps,
                "pull-request creation is disabled",
            );
            return Ok(());
        }
        setup.state.pr_workflow_vars = Some(inputs.vars.clone());
        if setup.state.execution_id.is_none() {
            setup.state.execution_id = Some(uuid::Uuid::new_v4().to_string());
        }
        if !self
            .claim
            .runtime
            .persist_if_active(self.claim, || self.manager.save(&setup.state))?
        {
            return Err(CruiseError::Interrupted);
        }
        let processing_sink = Arc::clone(self.sink);
        let processing_session_id = setup.state.id.clone();
        let on_pr_processing = move || {
            processing_sink.send(ApplicationEvent::RunPhase {
                session_id: processing_session_id.clone(),
                phase: "Creating PR".to_string(),
            })
        };
        let pr_sink = Arc::clone(self.sink);
        let manager_for_pr = self.manager.clone();
        let persist_pr = |snapshot: &SessionState| {
            persist_created_pr(&manager_for_pr, self.claim, pr_sink.as_ref(), snapshot)
        };
        let checkpoint_path = self.manager.after_pr_dag_path(&setup.state.id);
        let checkpoint_id = setup.state.id.clone();
        let execution_id = setup.state.execution_id.clone();
        let target_url = setup
            .state
            .pr_target
            .as_ref()
            .map(|target| target.url.clone());
        let checkpoint = |node: &crate::engine::NodeCheckpoint<'_>,
                          graph: &crate::graph::ExecutionGraph| {
            persist_after_pr_checkpoint(
                self.manager,
                self.claim,
                &checkpoint_path,
                &checkpoint_id,
                target_url.as_deref(),
                node,
                graph,
            )
        };
        let result = crate::retry::with_active_policy(
            setup.retry_policy.clone(),
            crate::worktree_pr::handle_worktree_pr_with_checkpoint(
                self.worktree,
                &setup.compiled,
                &mut inputs.vars,
                &mut inputs.tracker,
                &mut setup.state,
                setup.rate_limit_retries,
                setup.max_retries,
                &inputs.skipped_steps,
                &inputs.flags,
                Some(&self.claim.token),
                &self.handlers.option,
                Some(on_log),
                Some(&on_pr_processing),
                Some(&persist_pr),
                self.instructions,
                Some(&self.handlers.ask),
                Some(crate::worktree_pr::AfterPrCheckpoint {
                    execution_id: execution_id.as_deref(),
                    resume: None,
                }),
                &checkpoint,
            ),
        )
        .await;
        let saved = self.manager.load(&setup.state.id)?;
        setup.state.execution_stage = saved.execution_stage;
        setup.state.current_step = saved.current_step;
        setup.state.current_step_is_node_id = saved.current_step_is_node_id;
        result
    }
}

async fn resume_after_pr(
    manager: &SessionManager,
    claim: &OperationClaim,
    setup: &mut RunSetup,
    inputs: &mut RunInputs,
    handlers: &RuntimeRunHandlers,
    on_log: &crate::step::command::StepLogCallback<'_>,
    instructions: Option<&crate::instruction_inbox::RunInbox>,
) -> Result<usize> {
    let id = claim.session_id();
    let checkpoint_path = manager.after_pr_dag_path(id);
    let saved_step = setup.state.current_step.clone();
    let is_node_id = setup.state.current_step_is_node_id;
    let execution_id = setup.state.execution_id.clone();
    let checkpoint = |node: &crate::engine::NodeCheckpoint<'_>,
                      graph: &crate::graph::ExecutionGraph| {
        persist_after_pr_checkpoint(manager, claim, &checkpoint_path, id, None, node, graph)
    };
    let result = crate::retry::with_active_policy(
        setup.retry_policy.clone(),
        crate::worktree_pr::run_after_pr_steps_with_checkpoint(
            &setup.compiled,
            Some(id),
            &mut inputs.vars,
            &mut inputs.tracker,
            setup.max_retries,
            setup.rate_limit_retries,
            setup.workspace.path(),
            &inputs.skipped_steps,
            &inputs.flags,
            Some(&claim.token),
            &handlers.option,
            Some(on_log),
            instructions,
            Some(&handlers.ask),
            Some(crate::worktree_pr::AfterPrCheckpoint {
                execution_id: execution_id.as_deref(),
                resume: Some(crate::worktree_pr::AfterPrResume {
                    path: &checkpoint_path,
                    saved_step: saved_step.as_deref(),
                    is_node_id,
                }),
            }),
            &checkpoint,
        ),
    )
    .await;
    let saved = manager.load(id)?;
    setup.state.execution_stage = saved.execution_stage;
    setup.state.current_step = saved.current_step;
    setup.state.current_step_is_node_id = saved.current_step_is_node_id;
    result.map(|()| 0)
}

fn step_start_callback<'a>(
    sink: &'a dyn ApplicationEventSink,
    id: &'a str,
) -> impl Fn(&str) -> Result<()> + 'a {
    move |step| {
        sink.send(ApplicationEvent::StepStarted {
            session_id: id.to_string(),
            step: step.to_string(),
        })
    }
}
struct RuntimeRunHandlers {
    option: RuntimeOptionHandler,
    ask: Arc<dyn AskHandler>,
}

fn runtime_run_handlers(
    claim: &OperationClaim,
    sink: &Arc<dyn ApplicationEventSink>,
    id: &str,
) -> RuntimeRunHandlers {
    RuntimeRunHandlers {
        option: RuntimeOptionHandler {
            runtime: Arc::clone(&claim.runtime),
            sink: Arc::clone(sink),
            session_id: id.to_string(),
            claim_identity: claim.identity(),
            token: claim.token(),
        },
        ask: Arc::new(RuntimeAskHandler {
            runtime: Arc::clone(&claim.runtime),
            sink: Arc::clone(sink),
            session_id: id.to_string(),
            claim_identity: claim.identity(),
            token: claim.token(),
        }),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "Quint review brackets the same workflow and publication claim"
)]
async fn execute_run(
    manager: &SessionManager,
    claim: &OperationClaim,
    setup: &mut RunSetup,
    inputs: &mut RunInputs,
    sink: Arc<dyn ApplicationEventSink>,
    logging: (Option<Arc<dyn LogSink>>, bool),
    instructions: Option<&crate::instruction_inbox::RunInbox>,
) -> Result<usize> {
    let microvm = setup.microvm;
    let (log_sink, batch_started) = logging;
    let id = claim.session_id();
    let handlers = runtime_run_handlers(claim, &sink, id);
    let on_start = step_start_callback(sink.as_ref(), id);
    let logger = crate::session::SessionLogger::new(manager.run_log_path(id));
    let on_log = run_log_callback(logger, id.to_string(), log_sink, batch_started);
    if setup.state.execution_stage == crate::session::SessionExecutionStage::AfterPr {
        return resume_after_pr(
            manager,
            claim,
            setup,
            inputs,
            &handlers,
            &on_log,
            instructions,
        )
        .await;
    }
    quint::begin_review(
        manager,
        claim,
        setup,
        inputs,
        &handlers.option,
        &on_start,
        &on_log,
    )
    .await?;
    let on_node_start =
        node_checkpoint_callback(manager.clone(), id.to_string(), manager.dag_path(id));
    let config_reloader = run_config_reloader(
        microvm,
        &setup.state.config,
        setup.state.workflow_defaults_dir().map(Path::to_path_buf),
        setup.max_retries,
        setup
            .config_context
            .as_ref()
            .map(|context| context.config_env.clone()),
    );
    let workflow = crate::telemetry::Operation::phase("workflow");
    // A microVM run starts its launch before the engine borrows the session.
    // Its steps then cross the tunnel through the guest workspace.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    let guest_launch = if microvm {
        Some(start_guest_launch(manager, id, claim, setup, inputs).await?)
    } else {
        None
    };
    let mut execution = {
        let ctx = crate::engine::ExecutionContext {
            usage_session_id: Some(id),
            compiled: &setup.compiled,
            max_retries: setup.max_retries,
            rate_limit_retries: setup.rate_limit_retries,
            cancel_token: Some(&claim.token),
            option_handler: &handlers.option,
            ask_handler: Some(&handlers.ask),
            config_reloader: config_reloader.as_deref(),
            working_dir: Some(setup.workspace.path()),
            skipped_steps: &inputs.skipped_steps,
            flags: &inputs.flags,
            on_step_log: Some(&on_log),
            on_step_start: &on_start,
            instructions,
        };
        // The main workflow is over once its final check has found mismatches.
        if quint::in_recovery(&setup.state) {
            Ok(crate::engine::ExecutionResult {
                run: 0,
                skipped: 0,
                failed: 0,
                reloaded_workflow: None,
            })
        } else {
            run_engine_steps(
                &ctx,
                setup.retry_policy.as_ref(),
                &mut inputs.vars,
                &mut inputs.tracker,
                &mut setup.dag,
                &on_node_start,
                setup.state.exec,
            )
            .with_context(workflow.context())
            .await
        }
    };
    match &execution {
        Ok(result) if result.failed > 0 => {
            workflow.set_error_type("step_failed");
            workflow.finish("failed");
        }
        _ => workflow.finish_result(&execution),
    }
    #[cfg(all(unix, feature = "microvm-experimental"))]
    if let Some(launch) = guest_launch {
        inputs.vars.set_named_file(
            crate::session::PLAN_VAR,
            setup.state.plan_path(&manager.sessions_dir()),
        );
        finish_guest_launch(manager, launch, &execution, setup, &on_log).await?;
    }
    refresh_run_after_execution(manager, id, setup, inputs, &mut execution);
    if let Ok(result) = &execution {
        quint::finish_review(
            manager,
            claim,
            setup,
            inputs,
            result.failed,
            &handlers.option,
            &on_start,
            &on_log,
        )
        .await?;
    }
    match execution {
        Err(error) => Err(error),
        Ok(_) if claim.token().is_cancelled() => Err(CruiseError::Interrupted),
        Ok(result) if setup.state.exec => Ok(result.failed),
        Ok(result) => {
            let failed = result.failed;
            let worktree = match &setup.workspace {
                crate::workspace::ExecutionWorkspace::CurrentBranch { .. } => return Ok(failed),
                crate::workspace::ExecutionWorkspace::Worktree { ctx, .. } => ctx.clone(),
            };
            WorktreeRun {
                instructions,
                manager,
                sink: &sink,
                worktree: &worktree,
                claim,
                handlers: &handlers,
            }
            .execute(setup, inputs, &on_log)
            .await?;
            Ok(failed)
        }
    }
}
/// Start a microVM run's launch and install its guest workspace as the
/// tracker's workspace. The launch's driver task runs in the background; this
/// task waits only until the VM is ready to run the workflow's steps. Until the
/// launch is finished, `{plan}` names the plan's copy in the guest.
/// A launch that cannot start fails the run before any step runs.
#[cfg(all(unix, feature = "microvm-experimental"))]
async fn start_guest_launch(
    manager: &SessionManager,
    id: &str,
    claim: &OperationClaim,
    setup: &mut RunSetup,
    inputs: &mut RunInputs,
) -> Result<crate::microvm::session::GuestRun> {
    // Checked before the VM starts, because nothing useful could follow.
    let release = if crate::microvm::admission::has_prompt_steps(&setup.compiled) {
        let release = crate::microvm::host_release::HostRelease::locate()?;
        release.verify().map_err(CruiseError::Other)?;
        Some(release)
    } else {
        None
    };
    let plan_text = std::fs::read_to_string(setup.state.plan_path(&manager.sessions_dir()))?;
    let resolved = crate::app_config::AppConfig::load_runtime()?
        .microvm
        .resolve()?;
    let parts = crate::microvm::session::launch_parts(resolved).await?;
    let base = crate::microvm::pack::pin_base(setup.workspace.path())?;
    let plan = crate::microvm::run::LaunchPlan {
        session: id.to_owned(),
        repo: setup.workspace.path().to_path_buf(),
        base,
        // One reference per launch: a re-run never collides with the partial
        // import of its failed or cancelled previous attempt.
        reference: format!("refs/microvm/{id}/{}", uuid::Uuid::new_v4().simple()),
        // The image's entrypoint serves its workspace here.
        guest_workdir: "/workspace".into(),
    };
    let (launch, workspace, guest_plan) = crate::microvm::session::connect_guest(
        parts,
        plan,
        claim.token(),
        crate::microvm::session::StepInputs {
            release,
            plan: Some(plan_text),
        },
    )
    .await?;
    if let Some(path) = guest_plan {
        inputs.vars.set_named_file(crate::session::PLAN_VAR, path);
    }
    inputs.tracker = crate::file_tracker::FileTracker::with_workspace(
        setup.workspace.path().to_path_buf(),
        workspace,
    );
    Ok(launch)
}

/// Report the workflow's outcome to the launch and record its import. A step
/// failure is the workflow's outcome, not the launch's: the launch settles
/// either way and its partial results are collected. The run's own result is
/// decided by the caller.
#[cfg(all(unix, feature = "microvm-experimental"))]
async fn finish_guest_launch(
    manager: &SessionManager,
    launch: crate::microvm::session::GuestRun,
    execution: &Result<crate::engine::ExecutionResult>,
    setup: &mut RunSetup,
    on_log: &(dyn Fn(&str, &str) + Send + Sync),
) -> Result<()> {
    let outcome = match execution {
        Ok(_) => Ok(()),
        Err(error) => Err(format!("the workflow failed: {error}")),
    };
    let finished = launch.finish(outcome).await?;
    let imported = match &finished.imported {
        Some(crate::microvm::pack::ImportOutcome::Imported { reference, commit }) => {
            on_log(
                "info",
                &format!("microVM results imported as {reference} ({commit})"),
            );
            // Load, set the one field and save: the checkpoint callbacks keep
            // writing the record during the run, and saving the pre-run copy
            // here would clobber them. The in-memory copy follows so the
            // run's own reload keeps the reference.
            let mut state = manager.load(&setup.state.id)?;
            state.microvm_imported_ref = Some(reference.clone());
            manager.save(&state)?;
            setup.state.microvm_imported_ref = Some(reference.clone());
            true
        }
        Some(crate::microvm::pack::ImportOutcome::WorkflowChangesStopped { paths }) => {
            let error = crate::worktree_pr::workflow_changes_error(paths);
            on_log("info", &error.to_string());
            if execution.is_ok() {
                return Err(error);
            }
            false
        }
        None => false,
    };
    // A finished workflow only counts when its results actually came back:
    // the launch must be settled and terminated, and the import must have
    // landed. Anything else reports success for work nobody can see.
    if execution.is_ok() {
        let terminated = matches!(
            finished.settled,
            crate::microvm::lifecycle::Settled::Closed(
                crate::microvm::ledger::LaunchState::Terminated
            )
        );
        if !terminated || !imported {
            return Err(CruiseError::Other(format!(
                "microVM launch did not return the workflow's results (settled as {:?}, import {}); the run cannot complete",
                finished.settled,
                if imported { "landed" } else { "missing" }
            )));
        }
    }
    Ok(())
}

fn refresh_run_after_execution(
    manager: &SessionManager,
    id: &str,
    setup: &mut RunSetup,
    inputs: &RunInputs,
    execution: &mut Result<crate::engine::ExecutionResult>,
) {
    if let Ok(result) = execution.as_mut()
        && let Some(reloaded) = result.reloaded_workflow.take()
    {
        setup.compiled = reloaded.compiled;
        setup.retry_policy = reloaded.retry_policy;
    }
    if let Ok(saved) = manager.load(id) {
        setup.state = saved;
    }
    if setup.state.exec {
        crate::worktree_pr::log_after_pr_skipped(
            &setup.compiled,
            &inputs.flags,
            &inputs.skipped_steps,
            "exec sessions do not create pull requests",
        );
    } else if matches!(
        &setup.workspace,
        crate::workspace::ExecutionWorkspace::CurrentBranch { .. }
    ) {
        crate::worktree_pr::log_after_pr_skipped(
            &setup.compiled,
            &inputs.flags,
            &inputs.skipped_steps,
            "current-branch workspaces do not create pull requests",
        );
    }
}

fn cancel_run(
    manager: &SessionManager,
    id: &str,
    sink: &dyn ApplicationEventSink,
    setup: &mut RunSetup,
) -> Result<SessionState> {
    setup.state.phase = SessionPhase::Suspended;
    setup.state.pr_skipped_reason = None;
    setup.state.clear_pending_input();
    setup.state.clear_runner();
    manager.save(&setup.state)?;
    sink.send(ApplicationEvent::RunCancelled {
        session_id: id.to_string(),
    })?;
    Err(CruiseError::Interrupted)
}

/// Copy untracked test evidence out of a worktree or clone before it can be removed.
fn preserve_workspace_evidence(
    manager: &SessionManager,
    id: &str,
    sink: &dyn ApplicationEventSink,
    state: &mut SessionState,
    workspace: &Path,
) {
    let artifacts = state.artifacts_path(&manager.sessions_dir());
    let message = match crate::evidence::preserve(workspace, &artifacts) {
        Ok(None) => return,
        Ok(Some(preserved)) => {
            let message = format!(
                "Saved {} evidence file(s) ({} skipped); manifest: {}",
                preserved.saved,
                preserved.skipped,
                preserved.manifest.display()
            );
            state.evidence_manifest = Some(preserved.manifest);
            message
        }
        Err(error) => format!("warning: failed to save workspace evidence: {error}"),
    };
    crate::session::SessionLogger::new(manager.run_log_path(id))
        .write(&format!("[info] {message}"));
    let _ = sink.send(ApplicationEvent::LogChunk {
        session_id: Some(id.to_string()),
        stream: EventStream::Info,
        text: message,
        batch: false,
    });
}

fn complete_run(
    manager: &SessionManager,
    runtime: &ApplicationRuntime,
    id: &str,
    claim: &OperationClaim,
    sink: &dyn ApplicationEventSink,
    setup: &mut RunSetup,
) -> Result<SessionState> {
    step_conversation::clear_session(&manager.sessions_dir().join(id));
    setup.state.phase = SessionPhase::Completed;
    setup.state.completed_at = Some(crate::session::current_iso8601());
    setup.state.clear_runner();
    setup.state.current_step = None;
    let ctx = match &setup.workspace {
        crate::workspace::ExecutionWorkspace::Worktree { ctx, .. } => Some(ctx),
        crate::workspace::ExecutionWorkspace::CurrentBranch { .. } => None,
    };
    if let Some(ctx) = ctx {
        preserve_workspace_evidence(manager, id, sink, &mut setup.state, &ctx.path);
    }
    let committed = runtime.commit_if_active(claim, || {
        // A published PR must be durably recorded before its workspace is removed.
        manager.save(&setup.state)?;
        if setup.state.pr_url.is_some() {
            cleanup_completed_pr(manager, &mut setup.state, &setup.compiled, ctx);
            if let Err(error) = manager.save(&setup.state) {
                crate::status_eprintln!("warning: failed to save cleanup metadata: {error}");
            }
        }
        Ok(())
    });
    match committed {
        Ok(true) => {
            if let Err(error) = sink.send(ApplicationEvent::RunFinished {
                session_id: id.to_string(),
                phase: setup.state.phase.label().to_string(),
            }) {
                if setup.state.pr_skipped_reason.take().is_some() {
                    let _ = manager.save(&setup.state);
                }
                return Err(error);
            }
            Ok(setup.state.clone())
        }
        Ok(false) => cancel_run(manager, id, sink, setup),
        Err(error) => {
            if let Some(url) = &setup.state.pr_url {
                let message = format!("PR created at {url} but saving the session failed: {error}");
                setup.state.phase = SessionPhase::PrFailed(message.clone());
                setup.state.pr_skipped_reason = None;
                setup.state.clear_pending_input();
                setup.state.clear_runner();
                let _ = runtime.commit_if_active(claim, || manager.save(&setup.state));
                let _ = sink.send(ApplicationEvent::RunFailed {
                    session_id: id.to_string(),
                    error: message.clone(),
                });
                return Err(CruiseError::PrPublicationFailed(message));
            }
            setup.state.phase = SessionPhase::Suspended;
            setup.state.pr_skipped_reason = None;
            setup.state.clear_pending_input();
            setup.state.clear_runner();
            let _ = manager.save(&setup.state);
            let _ = sink.send(ApplicationEvent::RunFailed {
                session_id: id.to_string(),
                error: error.to_string(),
            });
            Err(error)
        }
    }
}

fn cleanup_completed_pr(
    manager: &SessionManager,
    state: &mut SessionState,
    compiled: &crate::workflow::CompiledWorkflow,
    ctx: Option<&crate::worktree::WorktreeContext>,
) {
    if !compiled.create_pr || state.pr_url.is_none() {
        return;
    }
    let cleaned = if state.repo.is_some() {
        crate::repo_clone::cleanup_session_workspace(manager, state).is_ok()
    } else {
        state
            .cleanup_after_pr_override
            .unwrap_or(compiled.cleanup_after_pr)
            && ctx.is_some_and(|ctx| crate::worktree::cleanup_worktree(ctx).is_ok())
    };
    if cleaned {
        state.worktree_path = None;
        state.worktree_branch = None;
    }
}

fn fail_run(
    manager: &SessionManager,
    id: &str,
    sink: &dyn ApplicationEventSink,
    setup: &mut RunSetup,
    error: CruiseError,
) -> Result<SessionState> {
    setup.state.phase = crate::session::phase_for_run_error(&error);
    setup.state.pr_skipped_reason = None;
    setup.state.completed_at = Some(crate::session::current_iso8601());
    setup.state.clear_pending_input();
    setup.state.clear_runner();
    save_run_failure(manager, id, sink, &setup.state, error.to_string())?;
    Err(error)
}

fn save_run_failure(
    manager: &SessionManager,
    id: &str,
    sink: &dyn ApplicationEventSink,
    state: &SessionState,
    message: String,
) -> Result<()> {
    if let Err(error) = manager.save(state) {
        if state.exec {
            sink.send(ApplicationEvent::RunFailed {
                session_id: id.to_string(),
                error: error.to_string(),
            })?;
        }
        return Err(error);
    }
    sink.send(ApplicationEvent::RunFailed {
        session_id: id.to_string(),
        error: message,
    })
}

fn finish_run(
    manager: &SessionManager,
    runtime: &ApplicationRuntime,
    id: &str,
    claim: &OperationClaim,
    sink: &dyn ApplicationEventSink,
    setup: &mut RunSetup,
    result: Result<()>,
) -> Result<SessionState> {
    if result
        .as_ref()
        .is_err_and(|error| matches!(error, &CruiseError::Interrupted))
        || claim.token().is_cancelled()
    {
        return cancel_run(manager, id, sink, setup);
    }
    match result {
        Ok(()) => {
            if claim.token().is_cancelled() {
                cancel_run(manager, id, sink, setup)
            } else {
                complete_run(manager, runtime, id, claim, sink, setup)
            }
        }
        Err(error) => fail_run(manager, id, sink, setup, error),
    }
}
type BatchWorkerResult = (usize, String, SessionState, Result<SessionState>);

struct BatchRunState {
    queued: std::collections::VecDeque<(OperationClaim, SessionState)>,
    seen: std::collections::HashSet<String>,
    running: tokio::task::JoinSet<BatchWorkerResult>,
    finished: Vec<(usize, SessionState)>,
    candidate_total: usize,
    next_index: usize,
}

fn batch_parallelism<P>(provider: &P) -> Result<usize>
where
    P: Fn() -> Result<usize>,
{
    let parallelism = provider()?;
    if parallelism == 0 {
        return Err(CruiseError::Other(
            "parallelism must be at least 1".to_string(),
        ));
    }
    Ok(parallelism)
}

struct BatchRunContext<'a, P> {
    app: &'a CruiseApplication,
    batch: &'a BatchClaim,
    parallelism_provider: &'a P,
    max_attempts: u32,
    context: Option<&'a crate::request_context::RequestContext>,
    trust_workspace: bool,
    sink: &'a Arc<dyn ApplicationEventSink>,
    log_sink: Option<&'a Arc<dyn LogSink>>,
}

async fn schedule_batch_workers<P>(
    context: &BatchRunContext<'_, P>,
    run: &mut BatchRunState,
) -> Result<()>
where
    P: Fn() -> Result<usize> + Send + Sync + 'static,
{
    while !context.batch.token().is_cancelled() {
        let parallelism = match batch_parallelism(context.parallelism_provider) {
            Ok(parallelism) => parallelism,
            Err(error) => {
                drain_batch_workers(context.batch, &mut run.running).await;
                return Err(error);
            }
        };
        if run.running.len() >= parallelism {
            break;
        }
        let Some((claim, scheduled)) = run.queued.pop_front() else {
            break;
        };
        let id = claim.session_id().to_string();
        if claim.token().is_cancelled() {
            context.sink.send(ApplicationEvent::BatchSessionFinished {
                id,
                phase: scheduled.phase.label().to_string(),
                error: Some("session cancelled before start".to_string()),
            })?;
            continue;
        }
        if !claim.promote_to_batch_run() {
            context.sink.send(ApplicationEvent::BatchSessionFinished {
                id,
                phase: scheduled.phase.label().to_string(),
                error: Some("session claim was no longer active".to_string()),
            })?;
            continue;
        }
        let worker_app = context.app.clone();
        let worker_sink = Arc::clone(context.sink);
        let worker_log_sink = context.log_sink.cloned();
        let request_context = context.context.cloned();
        let trust_workspace = context.trust_workspace;
        let max_attempts = context.max_attempts;
        let index = run.next_index;
        run.next_index += 1;
        run.running.spawn(async move {
            let outcome = loop {
                let outcome = if let Ok(outcome) =
                    std::panic::AssertUnwindSafe(worker_app.run_claimed(
                        &id,
                        &claim,
                        RunRequest {
                            context: request_context.clone(),
                            trust_workspace,
                            ..RunRequest::default()
                        },
                        Arc::clone(&worker_sink),
                        (worker_log_sink.clone(), true, None),
                    ))
                    .catch_unwind()
                    .await
                {
                    outcome
                } else {
                    let mut state = worker_app
                        .manager
                        .load(&id)
                        .unwrap_or_else(|_| scheduled.clone());
                    state.phase = SessionPhase::Suspended;
                    state.pr_skipped_reason = None;
                    state.clear_pending_input();
                    state.clear_runner();
                    let _ = worker_app.manager.save(&state);
                    Err(CruiseError::Other("batch worker panicked".to_string()))
                };
                if let Err(error) = &outcome
                    && let Ok(Some(attempt)) = crate::auto_requeue::try_record_requeue(
                        &worker_app.manager,
                        &id,
                        error,
                        max_attempts,
                        claim.token().is_cancelled(),
                    )
                {
                    let _ = worker_sink.send(ApplicationEvent::AutoRequeued {
                        session_id: id.clone(),
                        attempt,
                        max_attempts,
                        error: error.to_string(),
                    });
                    continue;
                }
                break outcome;
            };
            (index, id, scheduled, outcome)
        });
    }
    Ok(())
}

async fn cancel_queued_batch_sessions(
    batch: &BatchClaim,
    run: &mut BatchRunState,
    sink: &Arc<dyn ApplicationEventSink>,
) -> Result<()> {
    while let Some((_claim, scheduled)) = run.queued.pop_front() {
        if let Err(error) = sink.send(ApplicationEvent::BatchSessionFinished {
            id: scheduled.id.clone(),
            phase: scheduled.phase.label().to_string(),
            error: Some("session cancelled before start".to_string()),
        }) {
            drain_batch_workers(batch, &mut run.running).await;
            return Err(error);
        }
    }
    Ok(())
}

async fn queue_late_batch_sessions(
    app: &CruiseApplication,
    batch: &BatchClaim,
    run: &mut BatchRunState,
    sink: &Arc<dyn ApplicationEventSink>,
) -> Result<bool> {
    let late = app.manager.run_all_remaining(&run.seen)?;
    if late.is_empty() {
        return Ok(false);
    }
    let late_map = late
        .iter()
        .map(|state| (state.id.clone(), state.clone()))
        .collect::<HashMap<_, _>>();
    for state in &late {
        run.seen.insert(state.id.clone());
    }
    let additional = batch.reserve(&late);
    for id in &additional.busy {
        if let Err(error) = sink.send(ApplicationEvent::BatchSessionFinished {
            id: id.clone(),
            phase: "Busy".to_string(),
            error: Some("session is already busy".to_string()),
        }) {
            drain_batch_workers(batch, &mut run.running).await;
            return Err(error);
        }
    }
    let added = additional.reserved.len();
    if added > 0 {
        run.candidate_total += added;
        if let Err(error) = sink.send(ApplicationEvent::BatchTotalChanged {
            total: run.candidate_total,
        }) {
            drain_batch_workers(batch, &mut run.running).await;
            return Err(error);
        }
    }
    for claim in additional.reserved {
        if let Some(state) = late_map.get(claim.session_id()).cloned() {
            run.queued.push_back((claim, state));
        }
    }
    Ok(!run.queued.is_empty())
}

async fn finish_batch_worker(
    app: &CruiseApplication,
    batch: &BatchClaim,
    run: &mut BatchRunState,
    sink: &Arc<dyn ApplicationEventSink>,
) -> Result<()> {
    let Some(joined) = run.running.join_next().await else {
        return Ok(());
    };
    let (index, id, scheduled, outcome) = match joined {
        Ok(value) => value,
        Err(error) => {
            drain_batch_workers(batch, &mut run.running).await;
            return Err(CruiseError::Other(format!("batch worker failed: {error}")));
        }
    };
    let state = match &outcome {
        Ok(state) => state.clone(),
        Err(error) => app.manager.load(&id).unwrap_or_else(|_| {
            let mut fallback = scheduled.clone();
            fallback.phase = SessionPhase::Failed(error.to_string());
            fallback.pr_skipped_reason = None;
            fallback.completed_at = Some(crate::session::current_iso8601());
            fallback.clear_runner();
            fallback
        }),
    };
    if let Err(error) = sink.send(ApplicationEvent::BatchSessionFinished {
        id,
        phase: state.phase.label().to_string(),
        error: outcome.as_ref().err().map(ToString::to_string),
    }) {
        drain_batch_workers(batch, &mut run.running).await;
        return Err(error);
    }
    run.finished.push((index, state));
    Ok(())
}

async fn run_batch_loop<P>(context: &BatchRunContext<'_, P>, run: &mut BatchRunState) -> Result<()>
where
    P: Fn() -> Result<usize> + Send + Sync + 'static,
{
    loop {
        schedule_batch_workers(context, run).await?;
        if context.batch.token().is_cancelled() {
            cancel_queued_batch_sessions(context.batch, run, context.sink).await?;
        } else if run.queued.is_empty()
            && queue_late_batch_sessions(context.app, context.batch, run, context.sink).await?
        {
            continue;
        }
        if run.running.is_empty() {
            break;
        }
        finish_batch_worker(context.app, context.batch, run, context.sink).await?;
    }
    Ok(())
}
struct RuntimeAskHandler {
    runtime: Arc<ApplicationRuntime>,
    sink: Arc<dyn ApplicationEventSink>,
    session_id: String,
    claim_identity: u64,
    token: CancellationToken,
}
impl AskHandler for RuntimeAskHandler {
    fn ask_user(&self, question: &str) -> Result<String> {
        self.ask_user_with_cancellation(question, Some(&self.token))
    }
    fn ask_user_with_cancellation(
        &self,
        question: &str,
        token: Option<&CancellationToken>,
    ) -> Result<String> {
        let effective = token.unwrap_or(&self.token);
        let (id, receiver) = self.runtime.register_prompt(
            &self.session_id,
            self.claim_identity,
            PendingKind::Ask,
            Some(question),
            None,
        )?;
        self.sink.send(ApplicationEvent::AskUserRequired {
            session_id: self.session_id.clone(),
            request_id: id.clone(),
            question: question.to_string(),
        })?;
        match self.runtime.wait_prompt(
            &self.session_id,
            &id,
            self.claim_identity,
            &receiver,
            Some(effective),
        )? {
            PromptResponse::Ask(answer) => Ok(answer.trim().to_string()),
            PromptResponse::Option(_) => Err(CruiseError::Other(
                "received option response for ask prompt".to_string(),
            )),
        }
    }
}

struct RuntimeOptionHandler {
    runtime: Arc<ApplicationRuntime>,
    sink: Arc<dyn ApplicationEventSink>,
    session_id: String,
    claim_identity: u64,
    token: CancellationToken,
}
impl OptionHandler for RuntimeOptionHandler {
    fn select_option(&self, choices: &[OptionChoice], plan: Option<&str>) -> Result<OptionResult> {
        self.select_option_with_cancellation(choices, plan, Some(&self.token))
    }
    fn select_option_with_cancellation(
        &self,
        choices: &[OptionChoice],
        plan: Option<&str>,
        token: Option<&CancellationToken>,
    ) -> Result<OptionResult> {
        let effective = token.unwrap_or(&self.token);
        if choices.is_empty() {
            return Ok(OptionResult {
                next_step: None,
                text_input: None,
            });
        }
        let prompt = plan.unwrap_or("Select an option").to_string();
        let payload = choices
            .iter()
            .map(option_choice_payload)
            .collect::<Vec<_>>();
        let (id, receiver) = self.runtime.register_prompt(
            &self.session_id,
            self.claim_identity,
            PendingKind::Option,
            Some(&prompt),
            Some(choices),
        )?;
        self.sink.send(ApplicationEvent::OptionRequired {
            session_id: self.session_id.clone(),
            request_id: id.clone(),
            prompt,
            choices: payload,
            has_image: false,
        })?;
        match self.runtime.wait_prompt(
            &self.session_id,
            &id,
            self.claim_identity,
            &receiver,
            Some(effective),
        )? {
            PromptResponse::Option(result) => Ok(result),
            PromptResponse::Ask(_) => Err(CruiseError::Other(
                "received ask response for option prompt".to_string(),
            )),
        }
    }
    fn select_option_async<'a>(
        &'a self,
        choices: &'a [OptionChoice],
        plan: Option<&'a str>,
        token: Option<&'a CancellationToken>,
    ) -> Pin<Box<dyn Future<Output = Result<OptionResult>> + Send + 'a>> {
        Box::pin(self.select_with_image(choices, plan, token, None))
    }
}

#[cfg(test)]
pub(crate) mod test_managed_prompt;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn webui_request_without_context_defaults_to_home() {
        let _lock = crate::test_support::lock_process();
        let home = tempfile::TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let _home_guards = crate::test_support::set_fake_home(home.path());
        let request = NewSessionRequest::default();

        assert_eq!(
            request_working_dir(&request).unwrap_or_else(|error| panic!("{error}")),
            home.path().to_path_buf()
        );
        let config = home.path().join("workflow.yaml");
        std::fs::write(
            &config,
            "command: [cat]\nsteps:\n  home-step:\n    prompt: home\n",
        )
        .unwrap_or_else(|error| panic!("write home workflow: {error}"));
        let app = CruiseApplication::new(SessionManager::new(home.path().join("data/cruise")));
        let defaults = app
            .new_session_config_defaults(Path::new(""), Some("workflow.yaml"), None)
            .unwrap_or_else(|error| panic!("resolve WebUI home workflow: {error}"));
        assert!(defaults.steps.iter().any(|step| step.id == "home-step"));
    }

    #[cfg(unix)]
    fn verify_test_session(
        app: &CruiseApplication,
        manager: &SessionManager,
        dir: &std::path::Path,
        phase: SessionPhase,
    ) -> SessionState {
        let script = dir.join("verify-backend.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf 'call\\n' >> '{}'\nprintf 'No specifications produced.\\n'\n",
                dir.join("verify-calls").display()
            ),
        )
        .unwrap_or_else(|e| panic!("write backend: {e}"));
        let mut state = app
            .create_session(NewSessionRequest {
                input: "verify test".to_string(),
                base_dir: dir.to_path_buf(),
                config_path: None,
                config_yaml: Some(format!(
                    "command: [sh, '{}']\nsteps:\n  s1:\n    prompt: test\n",
                    script.display()
                )),
                repo: None,
                pr_number: None,
                workspace_mode: WorkspaceMode::Worktree,
                allow_dirty_working_tree: false,
                attachments: vec![],
                skipped_steps: vec![],
                flags: BTreeMap::default(),
                context: None,
                ..NewSessionRequest::default()
            })
            .unwrap_or_else(|e| panic!("create session: {e}"));
        state.phase = phase;
        manager
            .save(&state)
            .unwrap_or_else(|e| panic!("save session: {e}"));
        std::fs::write(
            state.plan_path(&manager.sessions_dir()),
            b"# Original plan\n\nKeep this.\n",
        )
        .unwrap_or_else(|e| panic!("write plan: {e}"));
        state
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verify_no_blocks_preserves_plan_and_phase_without_second_turn() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        for phase in [SessionPhase::AwaitingApproval, SessionPhase::Planned] {
            let dir = temp.path().join(phase.label().replace(' ', "-"));
            std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
            let state = verify_test_session(&app, &manager, &dir, phase.clone());
            let plan = state.plan_path(&manager.sessions_dir());
            let before = std::fs::read(&plan).unwrap_or_else(|e| panic!("{e}"));
            let events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));
            let captured = Arc::clone(&events);
            let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
                captured
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
                Ok(())
            });
            let result = app
                .verify(&state.id, None, sink)
                .await
                .unwrap_or_else(|e| panic!("verify: {e}"));
            assert_eq!(result.phase, phase);
            let saved = manager.load(&state.id).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(saved.phase, phase);
            assert!(saved.plan_error.is_none());
            assert_eq!(
                std::fs::read(plan).unwrap_or_else(|e| panic!("{e}")),
                before
            );
            assert_eq!(
                std::fs::read_to_string(dir.join("verify-calls")).unwrap_or_else(|e| panic!("{e}")),
                "call\n"
            );
            assert!(events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|event| matches!(event, ApplicationEvent::PlanChunk { text, .. } if text.contains("nothing was verified"))));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verify_no_blocks_report_error_preserves_plan_without_setting_plan_error() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let state = verify_test_session(&app, &manager, temp.path(), SessionPhase::Planned);
        let plan = state.plan_path(&manager.sessions_dir());
        let before = std::fs::read(&plan).unwrap_or_else(|e| panic!("{e}"));
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|event| {
            if matches!(event, ApplicationEvent::PlanChunk { text, .. } if text.contains("nothing was verified"))
            {
                Err(CruiseError::Other("report sink failed".to_string()))
            } else {
                Ok(())
            }
        });
        let error = app
            .verify(&state.id, None, sink)
            .await
            .err()
            .unwrap_or_else(|| panic!("expected error"));
        assert!(error.to_string().contains("report sink failed"), "{error}");
        let saved = manager.load(&state.id).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(saved.phase, SessionPhase::Planned);
        assert!(saved.plan_error.is_none());
        assert_eq!(
            std::fs::read(plan).unwrap_or_else(|e| panic!("{e}")),
            before
        );
        assert_eq!(
            std::fs::read_to_string(temp.path().join("verify-calls"))
                .unwrap_or_else(|e| panic!("{e}")),
            "call\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verify_excludes_draft_even_with_saved_plan() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let state = verify_test_session(&app, &manager, temp.path(), SessionPhase::Draft);
        assert!(!app.capabilities(&state).contains(&SessionAction::Verify));
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_| Ok(()));
        assert!(app.verify(&state.id, None, sink).await.is_err());
        assert!(!temp.path().join("verify-calls").exists());
        assert_eq!(
            manager
                .load(&state.id)
                .unwrap_or_else(|e| panic!("{e}"))
                .phase,
            SessionPhase::Draft
        );
    }

    #[tokio::test]
    async fn batch_default_retry_budget_reports_one_final_failure() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _home = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: temp.path().join("missing-workflow.yaml"),
            },
            "batch failure".to_string(),
        );
        state.phase = SessionPhase::Planned;
        manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
        let events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));
        let captured = Arc::clone(&events);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
            captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            Ok(())
        });

        let result = app
            .run_all_with_parallelism_provider(|| Ok(1), None, sink, None)
            .await
            .unwrap_or_else(|e| panic!("batch failed: {e}"));
        assert_eq!(result.len(), 1);
        assert!(matches!(
            manager.load(&id).unwrap_or_else(|e| panic!("{e}")).phase,
            SessionPhase::Failed(_)
        ));
        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(events.iter().filter(|event| matches!(event, ApplicationEvent::BatchSessionFinished { id: event_id, .. } if event_id == &id)).count(), 1);
        assert_eq!(events.iter().filter(|event| matches!(event, ApplicationEvent::RunFailed { session_id, .. } if session_id == &id)).count(), 1);
        assert!(!events.iter().any(|event| {
            serde_json::to_value(event).unwrap_or_else(|e| panic!("{e}"))["event"] == "autoRequeued"
        }));
    }

    // Deserialize through the persisted representation so these contract tests compile
    // even before the new phase and action variants have been implemented.
    fn pr_failed_phase() -> SessionPhase {
        serde_json::from_value(serde_json::json!({"PrFailed": "push failed"})).unwrap_or_else(
            |error| panic!("persisted PR publication failures must be readable: {error}"),
        )
    }

    #[tokio::test]
    async fn create_pr_rejects_other_phases_without_changing_them() {
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        for phase in [
            SessionPhase::Planned,
            SessionPhase::Failed("failed".into()),
            SessionPhase::Completed,
        ] {
            let mut state = SessionState::new(
                SessionManager::new_session_id(),
                temp.path().to_path_buf(),
                crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
                "task".into(),
            );
            state.phase = phase.clone();
            manager
                .create(&state)
                .unwrap_or_else(|error| panic!("create session: {error}"));
            let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
            let error = app
                .create_pr(&state.id, None, sink, None)
                .await
                .err()
                .unwrap_or_else(|| panic!("Create PR should be rejected"));
            assert!(error.to_string().contains(phase.label()));
            assert_eq!(
                manager
                    .load(&state.id)
                    .unwrap_or_else(|error| panic!("load session: {error}"))
                    .phase,
                phase
            );
        }
    }

    #[cfg(unix)]
    fn create_pr_fixture(
        temp: &tempfile::TempDir,
    ) -> (
        CruiseApplication,
        SessionManager,
        SessionState,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let repo = application_reload_test_repo(temp);
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let id = SessionManager::new_session_id();
        let (worktree, _) = crate::worktree::setup_session_worktree(
            &repo,
            &id,
            "publication",
            &temp.path().join("worktrees"),
            None,
            &crate::worktree::WorktreeBase::default(),
        )
        .unwrap_or_else(|error| panic!("create session worktree: {error}"));
        let workflow_marker = temp.path().join("workflow-ran");
        let after_marker = temp.path().join("after-pr-ran");
        let workflow = temp.path().join("workflow.yaml");
        std::fs::write(&workflow, format!(
            "command: [cat]\ncreate_pr: true\ncleanup_after_pr: false\nsteps:\n  implement:\n    command: 'printf workflow >> {}'\nafter-pr:\n  verify:\n    command: 'printf x >> {}'\n",
            workflow_marker.display(), after_marker.display()
        )).unwrap_or_else(|error| panic!("write workflow fixture: {error}"));
        let mut state = SessionState::new(
            id,
            repo,
            crate::session_config::SessionConfigRef::File { path: workflow },
            "publication".into(),
        );
        state.phase = SessionPhase::PrFailed("original error".into());
        state.worktree_path = Some(worktree.path);
        state.worktree_branch = Some(worktree.branch);
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session: {error}"));
        std::fs::write(state.plan_path(&manager.sessions_dir()), "# Plan\n")
            .unwrap_or_else(|error| panic!("write session plan: {error}"));
        (app, manager, state, workflow_marker, after_marker)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worktree_run_persists_after_pr_graph() -> Result<()> {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()?;
        let _home = crate::test_support::set_fake_home(temp.path());
        let repo = application_reload_test_repo(&temp);
        let (bin, _) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin);
        let id = "20261020000005";
        let (app, manager, _) = setup_application_no_pr_reload(&temp, &repo, id);
        std::fs::write(
            temp.path().join("workflow.yaml"),
            "command: [cat]\ncreate_pr: true\ncleanup_after_pr: false\nsteps:\n  implement: {command: 'touch change.txt'}\nafter-pr:\n  verify: {command: 'true'}\n",
        )?;
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
        let result = app
            .run_with_log_sink(id, RunRequest::default(), sink, None)
            .await?;
        assert_eq!(result.phase, SessionPhase::Completed);
        assert_eq!(
            result.execution_stage,
            crate::session::SessionExecutionStage::AfterPr
        );
        assert!(manager.after_pr_dag_path(id).is_file());
        assert!(manager.dag_path(id).is_file());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_resumes_after_pr_without_reexecuting_main_or_publishing() -> Result<()> {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()?;
        let _home = crate::test_support::set_fake_home(temp.path());
        let (app, manager, mut state, workflow_marker, after_marker) = create_pr_fixture(&temp);
        state.phase = SessionPhase::Failed("after PR failure".into());
        state.execution_stage = crate::session::SessionExecutionStage::AfterPr;
        state.pr_url = Some("https://github.com/example/repo/pull/42".into());
        let compiled = crate::workflow::compile(manager.load_config(&state)?)?;
        let mut graph = crate::graph::build_graph(
            &compiled.to_after_pr_compiled(),
            crate::config::DEFAULT_MAX_RETRIES,
        )?;
        graph.state.execution_id.clone_from(&state.execution_id);
        graph.state.current = Some(graph.start.clone());
        state.current_step = Some(graph.start.clone());
        state.current_step_is_node_id = true;
        manager.save(&state)?;
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
        assert!(
            app.run_with_log_sink(&state.id, RunRequest::default(), Arc::clone(&sink), None)
                .await
                .is_err()
        );
        assert!(!workflow_marker.exists());
        assert!(!after_marker.exists());
        crate::graph::persistence::save_graph(&graph, &manager.after_pr_dag_path(&state.id))?;
        let result = app
            .run_with_log_sink(&state.id, RunRequest::default(), sink, None)
            .await?;
        assert_eq!(result.phase, SessionPhase::Completed);
        assert!(!workflow_marker.exists());
        assert_eq!(std::fs::read_to_string(after_marker)?, "x");
        assert_eq!(result.pr_url, state.pr_url);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_recovery_restores_workflow_variables() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let repo = application_reload_test_repo(&temp);
        let (bin, _) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin);
        let id = "20261020000004";
        let (app, manager, _) = setup_application_no_pr_reload(&temp, &repo, id);
        let marker = temp.path().join("workflow-marker");
        let after = temp.path().join("after-marker");
        std::fs::write(temp.path().join("workflow.yaml"), format!(
            "command: [cat]\ncreate_pr: true\ncleanup_after_pr: false\nsteps:\n  implement:\n    command: 'printf x >> {}; touch change.txt'\nafter-pr:\n  verify:\n    command: 'printf %s {{prev.success}} > {}'\n",
            marker.display(), after.display()
        )).unwrap_or_else(|error| panic!("write workflow fixture: {error}"));
        crate::test_support::run_git_ok(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "/nonexistent/cruise-pr-test.git",
            ],
        );
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
        assert!(
            app.run_with_log_sink(id, RunRequest::default(), Arc::clone(&sink), None)
                .await
                .is_err()
        );
        assert!(matches!(
            manager
                .load(id)
                .unwrap_or_else(|error| panic!("load session: {error}"))
                .phase,
            SessionPhase::PrFailed(_)
        ));
        assert_eq!(
            std::fs::read_to_string(&marker)
                .unwrap_or_else(|error| panic!("read test output: {error}")),
            "x"
        );
        let origin = temp.path().join("origin.git");
        crate::test_support::run_git_ok(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                origin
                    .to_str()
                    .unwrap_or_else(|| panic!("origin path must be valid UTF-8")),
            ],
        );
        let result = app
            .create_pr(id, None, sink, None)
            .await
            .unwrap_or_else(|error| panic!("retry PR creation: {error}"));
        assert_eq!(result.phase, SessionPhase::Completed);
        assert_eq!(
            std::fs::read_to_string(marker)
                .unwrap_or_else(|error| panic!("read test output: {error}")),
            "x"
        );
        assert_eq!(
            std::fs::read_to_string(after)
                .unwrap_or_else(|error| panic!("read test output: {error}")),
            "true"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn completed_pr_cleanup_keeps_workspace_evidence_in_session_record() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let repo = application_reload_test_repo(&temp);
        let (bin, _) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin);
        let id = "20261020000005";
        let (app, manager, artifacts) = setup_application_no_pr_reload(&temp, &repo, id);
        std::fs::write(
            temp.path().join("workflow.yaml"),
            "command: [cat]\ncreate_pr: true\ncleanup_after_pr: true\nsteps:\n  e2e:\n    command: \"printf 'test-results/\\\\n' > .gitignore; mkdir -p test-results/flow; printf png > test-results/flow/done.png; printf report > test-results/report.md\"\n",
        )
        .unwrap_or_else(|error| panic!("write workflow fixture: {error}"));
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));

        let result = app
            .run_with_log_sink(id, RunRequest::default(), sink, None)
            .await
            .unwrap_or_else(|error| panic!("run session: {error}"));

        assert_eq!(result.phase, SessionPhase::Completed);
        assert!(result.pr_url.is_some());
        let saved = manager.load(id).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            saved.worktree_path, None,
            "cleanup_after_pr removes the worktree"
        );
        assert!(!manager.worktrees_dir().join(id).exists());
        let evidence = artifacts.join(crate::evidence::EVIDENCE_DIR);
        assert_eq!(
            std::fs::read_to_string(evidence.join("test-results/flow/done.png")).ok(),
            Some("png".to_string())
        );
        assert_eq!(
            std::fs::read_to_string(evidence.join("test-results/report.md")).ok(),
            Some("report".to_string())
        );
        assert_eq!(
            saved.evidence_manifest,
            Some(artifacts.join(crate::evidence::MANIFEST))
        );
        assert!(
            std::fs::read_to_string(manager.run_log_path(id))
                .unwrap_or_else(|e| panic!("{e}"))
                .contains("Saved 2 evidence file(s)")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_success_publishes_without_rerunning_workflow() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let (bin, gh_log) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin);
        let (app, manager, state, workflow_marker, after_marker) = create_pr_fixture(&temp);
        let worktree = state
            .worktree_path
            .as_ref()
            .unwrap_or_else(|| panic!("session must have a worktree"));
        std::fs::write(worktree.join("change.txt"), "change")
            .unwrap_or_else(|error| panic!("write worktree change: {error}"));
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&events);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
            received
                .lock()
                .unwrap_or_else(|error| panic!("lock received events: {error}"))
                .push(event);
            Ok(())
        });

        let result = app
            .create_pr(&state.id, None, sink, None)
            .await
            .unwrap_or_else(|error| panic!("retry PR creation: {error}"));
        assert_eq!(result.phase, SessionPhase::Completed);
        assert_eq!(
            result.pr_url.as_deref(),
            Some("https://github.com/test/repo/pull/1")
        );
        assert_eq!(result.pr_skipped_reason, None);
        assert_eq!(
            manager
                .load(&state.id)
                .unwrap_or_else(|error| panic!("load session: {error}"))
                .phase,
            SessionPhase::Completed
        );
        assert!(!workflow_marker.exists(), "workflow must not run again");
        assert_eq!(
            std::fs::read_to_string(after_marker)
                .unwrap_or_else(|error| panic!("read test output: {error}")),
            "x"
        );
        assert!(
            std::fs::read_to_string(gh_log)
                .unwrap_or_else(|error| panic!("read test output: {error}"))
                .contains("pr create")
        );
        assert!(
            events
                .lock()
                .unwrap_or_else(|error| panic!("lock received events: {error}"))
                .iter()
                .any(|e| matches!(e, ApplicationEvent::PrCreated { .. }))
        );
        assert_ne!(
            application_test_git_head(worktree),
            application_test_git_head(&state.base_dir)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_no_commits_completes_without_forge_call() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let (bin, gh_log) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin);
        let (app, manager, state, workflow_marker, after_marker) = create_pr_fixture(&temp);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
        let result = app
            .create_pr(&state.id, None, sink, None)
            .await
            .unwrap_or_else(|error| panic!("retry PR creation: {error}"));
        assert_eq!(result.phase, SessionPhase::Completed);
        assert_eq!(
            result.pr_skipped_reason,
            Some(crate::session::PrSkippedReason::NoCommits)
        );
        assert!(result.pr_url.is_none());
        assert_eq!(
            manager
                .load(&state.id)
                .unwrap_or_else(|error| panic!("load session: {error}"))
                .phase,
            SessionPhase::Completed
        );
        assert!(!gh_log.exists());
        assert!(!workflow_marker.exists());
        assert!(!after_marker.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_push_failure_retains_pr_failed_and_workspace() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let (bin, _) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin);
        let (app, manager, mut state, workflow_marker, after_marker) = create_pr_fixture(&temp);
        state.pr_url = Some("https://example.com/previous-pr".into());
        manager
            .save(&state)
            .unwrap_or_else(|error| panic!("save session: {error}"));
        let worktree = state
            .worktree_path
            .as_ref()
            .unwrap_or_else(|| panic!("session must have a worktree"));
        std::fs::write(worktree.join("change.txt"), "change")
            .unwrap_or_else(|error| panic!("write worktree change: {error}"));
        crate::test_support::run_git_ok(
            &state.base_dir,
            &[
                "remote",
                "set-url",
                "origin",
                "/nonexistent/cruise-pr-test.git",
            ],
        );
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&events);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
            received
                .lock()
                .unwrap_or_else(|error| panic!("lock received events: {error}"))
                .push(event);
            Ok(())
        });
        let error = app
            .create_pr(&state.id, None, sink, None)
            .await
            .err()
            .unwrap_or_else(|| panic!("Create PR should fail"));
        assert!(
            matches!(error, CruiseError::PrPublicationFailed(_)),
            "{error:?}"
        );
        let saved = manager
            .load(&state.id)
            .unwrap_or_else(|error| panic!("load session: {error}"));
        assert!(
            matches!(saved.phase, SessionPhase::PrFailed(ref message) if message.contains("push"))
        );
        assert_eq!(saved.pr_url, state.pr_url);
        assert!(worktree.exists());
        assert!(!workflow_marker.exists());
        assert!(!after_marker.exists());
        assert!(
            events
                .lock()
                .unwrap_or_else(|error| panic!("lock received events: {error}"))
                .iter()
                .any(|e| matches!(e, ApplicationEvent::RunFailed { .. }))
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_pr_after_pr_cancellation_suspends_saved_checkpoint() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let (app, manager, mut state, _, _) = create_pr_fixture(&temp);
        state.execution_stage = crate::session::SessionExecutionStage::AfterPr;
        state.current_step = Some("verify".into());
        state.current_step_is_node_id = true;
        state.pr_url = Some("https://github.com/example/repo/pull/1".into());
        manager
            .save(&state)
            .unwrap_or_else(|error| panic!("save after-PR session: {error}"));
        let config = manager
            .load_config(&state)
            .unwrap_or_else(|error| panic!("load after-PR config: {error}"));
        let compiled = crate::workflow::compile(config)
            .unwrap_or_else(|error| panic!("compile after-PR config: {error}"));
        let ctx = state
            .worktree_context()
            .unwrap_or_else(|| panic!("session fixture has no worktree context"));
        let claim = app
            .runtime
            .try_begin(&state.id, OperationKind::CreatePr)
            .unwrap_or_else(|error| panic!("claim create-PR operation: {error}"));
        let sink = |_: ApplicationEvent| Ok(());
        let result = app.finish_create_pr(
            &state.id,
            &claim,
            &sink,
            state.clone(),
            (&compiled, &ctx),
            Err(CruiseError::Interrupted),
        );
        assert!(matches!(result, Err(CruiseError::Interrupted)));
        let saved = manager
            .load(&state.id)
            .unwrap_or_else(|error| panic!("reload suspended session: {error}"));
        assert_eq!(saved.phase, SessionPhase::Suspended);
        assert_eq!(saved.execution_stage, state.execution_stage);
        assert_eq!(saved.current_step, state.current_step);
        assert!(saved.current_step_is_node_id);
        assert_eq!(saved.pr_url, state.pr_url);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_pr_cancellation_retains_pr_failed() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let (app, manager, state, workflow_marker, after_marker) = create_pr_fixture(&temp);
        let runtime = Arc::clone(&app.runtime);
        let id = state.id.clone();
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&events);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
            if matches!(event, ApplicationEvent::RunPhase { .. }) {
                assert!(runtime.cancel_session(&id));
            }
            received
                .lock()
                .unwrap_or_else(|error| panic!("lock received events: {error}"))
                .push(event);
            Ok(())
        });
        let error = app
            .create_pr(&state.id, None, sink, None)
            .await
            .err()
            .unwrap_or_else(|| panic!("Create PR should fail"));
        assert!(matches!(error, CruiseError::Interrupted));
        assert_eq!(
            manager
                .load(&state.id)
                .unwrap_or_else(|error| panic!("load session: {error}"))
                .phase,
            state.phase
        );
        assert!(
            state
                .worktree_path
                .unwrap_or_else(|| panic!("session must have a worktree"))
                .exists()
        );
        assert!(!workflow_marker.exists());
        assert!(!after_marker.exists());
        assert!(
            events
                .lock()
                .unwrap_or_else(|error| panic!("lock received events: {error}"))
                .iter()
                .any(|e| matches!(e, ApplicationEvent::RunCancelled { .. }))
        );
    }

    #[test]
    fn capabilities_planned_offers_plan_review_actions_for_usable_plan() {
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let mut state = SessionState::new(
            "planned-capabilities".to_string(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        state.phase = SessionPhase::Planned;
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session: {error}"));
        std::fs::write(state.plan_path(&manager.sessions_dir()), "# plan")
            .unwrap_or_else(|error| panic!("write plan: {error}"));

        assert_eq!(
            app.capabilities(&state),
            vec![
                SessionAction::RunWorktree,
                SessionAction::RunCurrentBranch,
                SessionAction::Publish,
                SessionAction::Fix,
                SessionAction::Ask,
                SessionAction::Verify,
                SessionAction::EditSettings,
                SessionAction::Delete,
            ]
        );
    }

    #[test]
    fn capabilities_pr_failed_offers_only_publication_and_terminal_actions() {
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager);
        let mut state = SessionState::new(
            "pr-failed-capabilities".to_string(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        state.phase = pr_failed_phase();
        for (url, expected) in [
            (None, vec!["createPr", "resetToPlanned", "delete"]),
            (
                Some("https://example.com/pr/1"),
                vec!["createPr", "openPr", "resetToPlanned", "delete"],
            ),
        ] {
            state.pr_url = url.map(str::to_string);
            let actions = serde_json::to_value(app.capabilities(&state))
                .unwrap_or_else(|error| panic!("serialize capabilities: {error}"));
            assert_eq!(actions, serde_json::json!(expected));
        }
        state.worktree_branch = Some("feature".to_string());
        let actions = app.capabilities(&state);
        assert_eq!(actions[0], SessionAction::CreatePr);
        assert!(actions.contains(&SessionAction::ViewDiff));
    }

    #[test]
    fn reset_to_planned_accepts_persisted_pr_failed_session() {
        let temp = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let mut state = SessionState::new(
            SessionManager::new_session_id(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        state.phase = pr_failed_phase();
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session: {error}"));
        let reset = app
            .reset_to_planned(&state.id)
            .unwrap_or_else(|error| panic!("reset session to planned: {error}"));
        assert_eq!(reset.phase, SessionPhase::Planned);
        assert_eq!(
            manager
                .load(&state.id)
                .unwrap_or_else(|error| panic!("load session: {error}"))
                .phase,
            SessionPhase::Planned
        );
    }

    #[test]
    fn session_display_dag_uses_after_pr_checkpoint_and_flags() -> Result<()> {
        let temp = tempfile::TempDir::new()?;
        let manager = SessionManager::new(temp.path().join("sessions"));
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "after PR graph".to_string(),
        );
        manager.create(&state)?;
        std::fs::write(
            manager.sessions_dir().join(&id).join("config.yaml"),
            "command: [echo]\nflags:\n  optional: {}\nsteps:\n  main: {command: 'true'}\nafter-pr:\n  first: {command: 'true'}\n  hidden: {flag: optional, command: 'true'}\n",
        )?;
        let config = manager.load_config(&state)?;
        let compiled = crate::workflow::compile(config)?;
        let graph = crate::graph::build_graph(
            &compiled.to_after_pr_compiled(),
            crate::config::DEFAULT_MAX_RETRIES,
        )?;
        crate::graph::persistence::save_graph(&graph, &manager.after_pr_dag_path(&id))?;
        state.execution_stage = crate::session::SessionExecutionStage::AfterPr;
        manager.save(&state)?;
        let app = CruiseApplication::new(manager.clone());
        assert_eq!(app.session_dag(&id)?, Some(graph));
        let display = app
            .session_display_dag(&id)?
            .ok_or_else(|| CruiseError::Other("missing displayed graph".into()))?;
        assert_eq!(
            display
                .nodes
                .values()
                .map(|node| node.step_name.as_str())
                .collect::<Vec<_>>(),
            ["first"]
        );
        std::fs::remove_file(manager.after_pr_dag_path(&id))?;
        assert!(
            app.session_dag(&id).is_err(),
            "missing active checkpoint must not rebuild main graph"
        );
        Ok(())
    }

    #[test]
    fn session_display_dag_hides_disabled_steps_without_changing_raw_graph() {
        let temp = tempfile::TempDir::new()
            .unwrap_or_else(|error| panic!("create session DAG test directory: {error}"));
        let manager = SessionManager::new(temp.path().join("sessions"));
        let id = SessionManager::new_session_id();
        let state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "display graph".to_string(),
        );
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session DAG test session: {error}"));
        std::fs::write(
            manager.sessions_dir().join(&id).join("config.yaml"),
            "command: [echo]\nflags:\n  optional: {}\nsteps:\n  a:\n    command: 'true'\n  x:\n    flag: optional\n    command: 'true'\n  b:\n    command: 'true'\n",
        )
        .unwrap_or_else(|error| panic!("write session DAG test config: {error}"));
        let app = CruiseApplication::new(manager.clone());
        let raw = app
            .session_dag(&id)
            .unwrap_or_else(|error| panic!("load raw session DAG: {error}"))
            .unwrap_or_else(|| panic!("raw session DAG should exist"));
        assert_eq!(raw.nodes.len(), 3);
        assert!(raw.nodes.values().any(|node| node.step_name == "x"));
        crate::graph::persistence::save_graph(&raw, &manager.dag_path(&id))
            .unwrap_or_else(|error| panic!("save raw session DAG checkpoint: {error}"));
        let checkpoint = std::fs::read(manager.dag_path(&id))
            .unwrap_or_else(|error| panic!("read raw session DAG checkpoint: {error}"));

        let display = app
            .session_display_dag(&id)
            .unwrap_or_else(|error| panic!("load displayed session DAG: {error}"))
            .unwrap_or_else(|| panic!("displayed session DAG should exist"));
        let names: Vec<_> = display
            .nodes
            .values()
            .map(|node| node.step_name.as_str())
            .collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(
            app.session_dag(&id)
                .unwrap_or_else(|error| panic!("reload raw session DAG: {error}"))
                .unwrap_or_else(|| panic!("raw session DAG should still exist")),
            raw
        );
        assert_eq!(
            std::fs::read(manager.dag_path(&id))
                .unwrap_or_else(|error| panic!("reread raw session DAG checkpoint: {error}")),
            checkpoint
        );
    }

    #[test]
    fn session_display_dag_falls_back_to_checkpoint_when_config_is_invalid() {
        let temp = tempfile::TempDir::new()
            .unwrap_or_else(|error| panic!("create session DAG test directory: {error}"));
        let manager = SessionManager::new(temp.path().join("sessions"));
        let id = SessionManager::new_session_id();
        let state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "display graph".to_string(),
        );
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session DAG test session: {error}"));
        let config_path = manager.sessions_dir().join(&id).join("config.yaml");
        std::fs::write(
            &config_path,
            "command: [echo]\nsteps:\n  a: {command: 'true'}\n",
        )
        .unwrap_or_else(|error| panic!("write valid session DAG test config: {error}"));
        let app = CruiseApplication::new(manager.clone());
        let graph = app
            .session_dag(&id)
            .unwrap_or_else(|error| panic!("load checkpoint session DAG: {error}"))
            .unwrap_or_else(|| panic!("checkpoint session DAG should exist"));
        let path = manager.dag_path(&id);
        crate::graph::persistence::save_graph(&graph, &path)
            .unwrap_or_else(|error| panic!("save session DAG checkpoint: {error}"));
        let checkpoint = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("read session DAG checkpoint: {error}"));
        std::fs::write(&config_path, "invalid: [")
            .unwrap_or_else(|error| panic!("write invalid session DAG test config: {error}"));

        let (display, warning) = app
            .session_display_dag_with_warning(&id)
            .unwrap_or_else(|error| panic!("load displayed session DAG with warning: {error}"))
            .unwrap_or_else(|| panic!("displayed session DAG should exist"));
        assert_eq!(display, graph);
        assert!(
            warning
                .unwrap_or_else(|| panic!("invalid config should produce a warning"))
                .contains("Flag filtering unavailable")
        );
        assert_eq!(
            std::fs::read(&path)
                .unwrap_or_else(|error| panic!("reread session DAG checkpoint: {error}")),
            checkpoint
        );
    }

    fn isolate_application_config(home: &std::path::Path) -> Vec<crate::test_support::EnvGuard> {
        let mut guards = crate::test_support::set_fake_home(home);
        guards.extend(crate::test_support::clear_config_override_envs());
        guards
    }

    #[test]
    fn app_output_defaults_resolve_in_session_snapshots_and_request_environment() -> Result<()> {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new()?;
        let _config = isolate_application_config(temp.path());
        let app_config_dir = crate::paths::config_dir()?;
        std::fs::create_dir_all(&app_config_dir)?;
        std::fs::write(
            app_config_dir.join("config.json"),
            r#"{"languages":{"plan":"App plan","pr":"App PR"},"commit_message_template":"App commit","pr_body_template":"App body"}"#,
        )?;
        let project = temp.path().join("project");
        std::fs::create_dir_all(project.join(".cruise"))?;
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let create_snapshot = |settings: &str| {
            app.create_session(NewSessionRequest {
                input: "app output defaults".into(),
                base_dir: project.clone(),
                config_yaml: Some(format!(
                    "command: [echo]\nsteps:\n  main:\n    prompt: hello\n{settings}"
                )),
                ..NewSessionRequest::default()
            })
        };
        let assert_outputs = |config: &crate::config::WorkflowConfig, expected: [&str; 4]| {
            let [plan, pr, commit, body] = expected;
            assert_eq!(config.effective_plan_language(), plan);
            assert_eq!(config.effective_pr_language(), pr);
            assert_eq!(config.commit_message_template.as_deref(), Some(commit));
            assert_eq!(config.pr_body_template.as_deref(), Some(body));
        };

        let app_only = create_snapshot("")?;
        assert_outputs(
            &manager.load_config(&app_only)?,
            ["App plan", "App PR", "App commit", "App body"],
        );

        std::fs::write(
            app_config_dir.join("default.yaml"),
            "languages: {plan: User plan, pr: User PR}\ncommit_message_template: User commit\npr_body_template: User body\n",
        )?;
        std::fs::write(
            project.join(".cruise/default.yaml"),
            "languages: {plan: Project plan}\npr_body_template: Project body\n",
        )?;
        let partial = create_snapshot("languages: {pr: Workflow PR}\n")?;
        assert_outputs(
            &manager.load_config(&partial)?,
            ["Project plan", "Workflow PR", "User commit", "Project body"],
        );
        let legacy = create_snapshot(
            "plan_language: Legacy plan\ncommit_message_template: Workflow commit\n",
        )?;
        assert_outputs(
            &manager.load_config(&legacy)?,
            ["Legacy plan", "User PR", "Workflow commit", "Project body"],
        );

        let request_env = BTreeMap::from([
            ("CRUISE_LANGUAGE_PLAN".into(), "Request plan".into()),
            ("CRUISE_LANGUAGE_PR".into(), "Request PR".into()),
            (
                "CRUISE_COMMIT_MESSAGE_TEMPLATE".into(),
                "Request commit".into(),
            ),
            ("CRUISE_PR_BODY_TEMPLATE".into(), "Request body".into()),
        ]);
        assert_outputs(
            &manager.load_config_with_env(
                &app_only,
                crate::config::ConfigEnv::Snapshot(&request_env),
            )?,
            [
                "Request plan",
                "Request PR",
                "Request commit",
                "Request body",
            ],
        );
        assert_outputs(
            &manager.load_config(&app_only)?,
            ["App plan", "App PR", "App commit", "App body"],
        );
        Ok(())
    }

    #[test]
    fn app_output_defaults_reject_invalid_effective_template_without_saving_state() -> Result<()> {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new()?;
        let _config = isolate_application_config(temp.path());
        let app_config_dir = crate::paths::config_dir()?;
        std::fs::create_dir_all(&app_config_dir)?;
        std::fs::write(
            app_config_dir.join("config.json"),
            r#"{"pr_body_template":"{typo}"}"#,
        )?;
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project)?;
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let request = |settings: &str| NewSessionRequest {
            input: "invalid app template".into(),
            base_dir: project.clone(),
            config_yaml: Some(format!(
                "command: [echo]\nsteps:\n  main:\n    prompt: hello\n{settings}"
            )),
            ..NewSessionRequest::default()
        };
        let Err(error) = app.create_session(request("")) else {
            panic!("invalid effective app template should be rejected");
        };
        assert!(
            error.to_string().contains("unknown variable `{typo}`"),
            "{error}"
        );
        let sessions = manager.list()?;
        assert_eq!(sessions.first().map(|session| session.id.as_str()), None);

        let state = app.create_session(request("pr_body_template: '{title}'\n"))?;
        assert_eq!(
            manager.load_config(&state)?.pr_body_template.as_deref(),
            Some("{title}")
        );
        Ok(())
    }

    #[test]
    fn request_context_config_loads_use_each_snapshot() {
        let yaml = "command: [echo]\nmodel: base/model\nsteps:\n  run:\n    command: 'true'\n";
        let defaults = crate::workflow_defaults::WorkflowDefaults::default();
        let first_context = crate::request_context::RequestContext {
            cwd: PathBuf::from("."),
            config_env: BTreeMap::from([("CRUISE_MODEL".to_string(), "client/first".to_string())]),
        };
        let second_context = crate::request_context::RequestContext {
            cwd: PathBuf::from("."),
            config_env: BTreeMap::from([("CRUISE_MODEL".to_string(), "client/second".to_string())]),
        };
        let first = crate::workflow_call::resolve_yaml_with_env(
            yaml,
            ".",
            &defaults,
            crate::config::ConfigEnv::Snapshot(&first_context.config_env),
        )
        .unwrap_or_else(|error| panic!("resolve first context config: {error}"));
        let second = crate::workflow_call::resolve_yaml_with_env(
            yaml,
            ".",
            &defaults,
            crate::config::ConfigEnv::Snapshot(&second_context.config_env),
        )
        .unwrap_or_else(|error| panic!("resolve second context config: {error}"));

        assert_eq!(
            first.model,
            Some(crate::config::ModelSpec::Single("client/first".into()))
        );
        assert_eq!(
            second.model,
            Some(crate::config::ModelSpec::Single("client/second".into()))
        );
    }

    #[test]
    fn request_context_ignores_unprovided_process_override() {
        let _lock = crate::test_support::lock_process();
        let _model = crate::test_support::EnvGuard::set("CRUISE_MODEL", "process/model");
        let mut config = crate::config::WorkflowConfig::from_yaml(
            "command: [echo]\nmodel: workflow/model\nsteps:\n  run:\n    command: 'true'\n",
        )
        .unwrap_or_else(|error| panic!("parse workflow config: {error}"));
        config
            .apply_env_overrides_with(crate::config::ConfigEnv::Snapshot(&BTreeMap::new()))
            .unwrap_or_else(|error| panic!("apply request config env: {error}"));

        assert_eq!(
            config.model,
            Some(crate::config::ModelSpec::Single("workflow/model".into()))
        );
    }

    #[test]
    fn relative_new_session_base_dir_uses_request_context_cwd() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let _config = isolate_application_config(temp.path());
        let context_cwd = temp.path().join("client");
        let expected_base = context_cwd.join("project");
        std::fs::create_dir_all(&expected_base)
            .unwrap_or_else(|error| panic!("create client project: {error}"));
        let app = CruiseApplication::new(SessionManager::new(temp.path().join("sessions")));
        let state = app
            .create_session(NewSessionRequest {
                input: "relative context base".to_string(),
                base_dir: PathBuf::from("project"),
                config_yaml: Some("command: [cat]\nsteps:\n  run:\n    prompt: task\n".to_string()),
                context: Some(crate::request_context::RequestContext {
                    cwd: context_cwd,
                    config_env: BTreeMap::new(),
                }),
                ..NewSessionRequest::default()
            })
            .unwrap_or_else(|error| panic!("create context session: {error}"));

        assert_eq!(state.base_dir, expected_base);
    }

    #[cfg(unix)]
    fn issue_test_request(base_dir: &std::path::Path, input: &str) -> NewSessionRequest {
        NewSessionRequest {
            input: input.to_string(),
            base_dir: base_dir.to_path_buf(),
            config_path: None,
            config_yaml: Some("command: [cat]\nsteps:\n  s1:\n    prompt: plan\n".to_string()),
            repo: None,
            pr_number: None,
            workspace_mode: WorkspaceMode::Worktree,
            allow_dirty_working_tree: false,
            attachments: vec![],
            skipped_steps: vec![],
            flags: BTreeMap::new(),
            context: None,
            ..NewSessionRequest::default()
        }
    }

    #[cfg(unix)]
    fn issue_test_repo(
        root: &std::path::Path,
        remote: &str,
        script: &str,
    ) -> crate::test_support::EnvGuard {
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("create test repo: {e}"));
        for args in [
            &["init", "-q"][..],
            &["remote", "add", "origin", remote][..],
        ] {
            assert!(
                std::process::Command::new("git")
                    .args(args)
                    .current_dir(&repo)
                    .status()
                    .unwrap_or_else(|e| panic!("run git: {e}"))
                    .success()
            );
        }
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap_or_else(|e| panic!("create test bin: {e}"));
        let gh = bin.join("gh");
        std::fs::write(&gh, script).unwrap_or_else(|e| panic!("write fake gh: {e}"));
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755))
            .unwrap_or_else(|e| panic!("make fake gh executable: {e}"));
        let path = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        crate::test_support::EnvGuard::set("PATH", path)
    }

    #[cfg(unix)]
    #[test]
    fn create_session_issue_input_formats_and_preserves_history() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("create temp dir: {e}"));
        let _home = isolate_application_config(temp.path());
        let _path = issue_test_repo(
            temp.path(),
            "https://github.com/example/project.git",
            r#"#!/bin/sh
case "$*" in
  *issues/42/comments*) printf '%s\n' '[{"user":{"login":"alice"},"body":"A comment"}]' ;;
  *issues/42*) printf '%s\n' '{"number":42,"title":"Fix the bug","body":"Issue body","html_url":"https://github.com/example/project/issues/42","labels":[{"name":"bug"}]}' ;;
  --version) echo 'gh version 2.0' ;;
  *) exit 1 ;;
esac
"#,
        );
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let raw = "#42\nFocus on tests";
        let state = app
            .create_session(issue_test_request(&temp.path().join("repo"), raw))
            .unwrap_or_else(|e| panic!("create issue session: {e}"));
        let expected = "# Fix the bug\n\nIssue #42: https://github.com/example/project/issues/42\n\nIssue body\n\n### Labels\n\nbug\n\n### Comments\n\n**alice**: A comment\n\n## Additional instructions\n\nFocus on tests";
        assert_eq!(state.input, expected);
        assert_eq!(
            manager
                .load(&state.id)
                .unwrap_or_else(|e| panic!("load session: {e}"))
                .input,
            expected
        );
        let history = app
            .history()
            .unwrap_or_else(|e| panic!("load history: {e}"));
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].input, raw);
    }

    #[cfg(unix)]
    #[test]
    fn create_session_issue_fetch_failure_leaves_no_session_or_history() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("create temp dir: {e}"));
        let _home = isolate_application_config(temp.path());
        let _path = issue_test_repo(
            temp.path(),
            "https://github.com/example/project.git",
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'gh version 2.0'; exit 0; fi\necho 'issue unavailable' >&2\nexit 1\n",
        );
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        assert!(
            app.create_session(issue_test_request(&temp.path().join("repo"), "#42"))
                .is_err()
        );
        assert_eq!(
            manager
                .list()
                .unwrap_or_else(|e| panic!("list sessions: {e}"))
                .len(),
            0
        );
        assert_eq!(
            app.history()
                .unwrap_or_else(|e| panic!("load history: {e}"))
                .entries
                .len(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_session_issue_input_rejects_gitlab() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("create temp dir: {e}"));
        let _home = isolate_application_config(temp.path());
        let _path = issue_test_repo(
            temp.path(),
            "https://gitlab.com/example/project.git",
            "#!/bin/sh\nexit 1\n",
        );
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let error = app
            .create_session(issue_test_request(&temp.path().join("repo"), "#42"))
            .err()
            .unwrap_or_else(|| panic!("expected unsupported GitLab repository error"));
        assert!(
            error.to_string().contains("GitHub repositories only"),
            "{error}"
        );
        assert_eq!(
            manager
                .list()
                .unwrap_or_else(|e| panic!("list sessions: {e}"))
                .len(),
            0
        );
        assert_eq!(
            app.history()
                .unwrap_or_else(|e| panic!("load history: {e}"))
                .entries
                .len(),
            0
        );
    }

    #[test]
    fn create_session_preserves_unreadable_history() -> Result<()> {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new()?;
        let _config = isolate_application_config(temp.path());
        let state_dir = crate::paths::state_dir()?;
        std::fs::create_dir_all(&state_dir)?;
        let history = state_dir.join("history.json");
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        for bytes in [b"{".as_slice(), br#"{"entries":[{}]}"#, b"\xff"] {
            std::fs::write(&history, bytes)?;
            let session = app.create_session(NewSessionRequest {
                input: "keep the history file".into(),
                base_dir: temp.path().to_path_buf(),
                config_yaml: Some("steps:\n  check:\n    command: 'true'\n".into()),
                ..NewSessionRequest::default()
            })?;
            assert_eq!(manager.load(&session.id)?.input, "keep the history file");
            assert_eq!(std::fs::read(&history)?, bytes);
        }
        Ok(())
    }

    fn assert_create_session_flag_skips(flags: &crate::flags::FlagValues, expected: &[&str]) {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let skipped = [
            "build",
            "optional",
            "review",
            "review/check",
            "publish",
            "notify",
            "notify/check",
            "unknown-step",
        ];
        let session = app
            .create_session(NewSessionRequest {
                input: "flag skip pruning".to_string(),
                base_dir: temp.path().to_path_buf(),
                config_path: None,
                config_yaml: Some(
                    "command: [echo]
flags:
  optional: {}
groups:
  checks:
    steps:
      check:
        command: 'true'
steps:
  build:
    command: 'true'
  optional:
    flag: optional
    command: 'true'
  review:
    flag: optional
    group: checks
after-pr:
  publish:
    flag: optional
    command: 'true'
  notify:
    flag: optional
    group: checks
"
                    .to_string(),
                ),
                repo: None,
                pr_number: None,
                workspace_mode: WorkspaceMode::Worktree,
                allow_dirty_working_tree: false,
                attachments: vec![],
                skipped_steps: skipped.into_iter().map(str::to_string).collect(),
                flags: flags.clone(),
                context: None,
                ..NewSessionRequest::default()
            })
            .unwrap_or_else(|e| panic!("create session: {e}"));
        assert_eq!(session.skipped_steps, expected);
        assert_eq!(&session.flags, flags);
        let saved = manager.load(&session.id).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(saved.skipped_steps, expected);
        let history = app
            .history()
            .unwrap_or_else(|e| panic!("load history: {e}"));
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].skipped_steps, expected);
    }

    #[test]
    fn create_session_prunes_flag_disabled_skips_and_history() {
        assert_create_session_flag_skips(&BTreeMap::new(), &["build", "unknown-step"]);
    }

    #[test]
    fn create_session_prunes_explicitly_off_flag_skips_and_history() {
        assert_create_session_flag_skips(
            &BTreeMap::from([("optional".to_string(), false)]),
            &["build", "unknown-step"],
        );
    }

    #[test]
    fn create_session_retains_flag_enabled_skips_and_history() {
        assert_create_session_flag_skips(
            &BTreeMap::from([("optional".to_string(), true)]),
            &[
                "build",
                "optional",
                "review",
                "review/check",
                "publish",
                "notify",
                "notify/check",
                "unknown-step",
            ],
        );
    }

    fn write_relative_auth_fixture(
        base_dir: &std::path::Path,
        worktree: &std::path::Path,
        mode: WorkspaceMode,
        selected_expired: bool,
    ) {
        for (dir, expired) in [
            (
                base_dir,
                if mode == WorkspaceMode::CurrentBranch {
                    selected_expired
                } else {
                    !selected_expired
                },
            ),
            (
                worktree,
                if mode == WorkspaceMode::Worktree {
                    selected_expired
                } else {
                    !selected_expired
                },
            ),
        ] {
            std::fs::create_dir_all(dir.join("relative-auth")).unwrap_or_else(|e| panic!("{e}"));
            let expires = if expired { 1_i64 } else { 8_000_000_000_000 };
            std::fs::write(
                dir.join("relative-auth/auth.json"),
                format!(r#"{{"anthropic_accounts":[{{"expires":{expires}}}]}}"#),
            )
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }
    #[cfg(unix)]
    fn create_runner_guard_session(temp: &tempfile::TempDir) -> (SessionManager, SessionState) {
        let base_dir = temp.path().join("repo");
        std::fs::create_dir_all(&base_dir).unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(&base_dir);
        let config_path = temp.path().join("workflow.yaml");
        std::fs::write(
            &config_path,
            "command: [cat]\nsteps:\n  main:\n    prompt: run\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));

        let manager = SessionManager::new(temp.path().join("data"));
        let mut state = SessionState::new(
            "20261118000001".to_string(),
            base_dir,
            crate::session_config::SessionConfigRef::File { path: config_path },
            "foreign runner guard".to_string(),
        );
        state.phase = SessionPhase::Planned;
        state.workspace_mode = WorkspaceMode::CurrentBranch;
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(state.plan_path(&manager.sessions_dir()), "# Guard test\n")
            .unwrap_or_else(|error| panic!("{error}"));
        (manager, state)
    }

    #[cfg(unix)]
    fn start_foreign_runner(
        manager: &SessionManager,
        state: &mut SessionState,
    ) -> std::process::Child {
        let child = std::process::Command::new("sleep")
            .arg("60")
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("spawn foreign runner: {error}"));
        state.set_runner_to_process(child.id());
        manager
            .save(state)
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(
            manager
                .load(&state.id)
                .unwrap_or_else(|error| panic!("{error}"))
                .is_runner_alive()
        );
        child
    }

    #[cfg(unix)]
    fn run_setup_for_guard_test(
        manager: &SessionManager,
        runtime: &tokio::runtime::Runtime,
        id: &str,
    ) -> Result<RunSetup> {
        setup_run_blocking(
            manager,
            runtime.handle(),
            id,
            &CancellationToken::new(),
            RunSetupOptions {
                requested_mode: Some(WorkspaceMode::CurrentBranch),
                ..RunSetupOptions::default()
            },
        )
    }

    #[cfg(unix)]
    fn assert_foreign_runner_busy<T>(result: Result<T>, id: &str, pid: u32, operation: &str) {
        let expected =
            format!("session {id} is being executed by another cruise process (PID {pid})");
        match result {
            Err(CruiseError::Busy(message)) => assert_eq!(message, expected),
            Err(error) => panic!("expected Busy for {operation}, got {error}"),
            Ok(_) => panic!("expected Busy for {operation}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_run_blocking_rejects_live_foreign_runner_without_state_changes() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let _home = isolate_application_config(temp.path());
        let _skip_auth = crate::test_support::EnvGuard::set("CRUISE_SKIP_AGENT_AUTH_CHECK", "1");
        let (manager, mut state) = create_runner_guard_session(&temp);
        let id = state.id.clone();
        let mut child = start_foreign_runner(&manager, &mut state);
        let pid = child.id();
        let app = CruiseApplication::new(manager.clone());

        assert_foreign_runner_busy(
            app.preflight_no_live_foreign_runner(&id),
            &id,
            pid,
            "preflight",
        );
        let planned_actions = app.capabilities(&state);
        assert!(!planned_actions.contains(&SessionAction::RunWorktree));
        assert!(!planned_actions.contains(&SessionAction::RunCurrentBranch));
        let mut suspended = state.clone();
        suspended.phase = SessionPhase::Suspended;
        assert!(
            !app.capabilities(&suspended)
                .contains(&SessionAction::Resume)
        );

        let before = std::fs::read(manager.state_path(&id))
            .unwrap_or_else(|error| panic!("read initial state: {error}"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| panic!("build runtime: {error}"));
        let run_result = run_setup_for_guard_test(&manager, &runtime, &id);
        let plan_runtime = std::sync::Arc::new(ApplicationRuntime::new(manager.clone()));
        let plan_claim = plan_runtime
            .try_begin(&id, OperationKind::Replan)
            .unwrap_or_else(|error| panic!("claim planning operation: {error}"));
        let plan_result = start_plan_context(
            &manager,
            &id,
            OperationKind::Replan,
            &PlanRequest::default(),
            plan_claim,
            &|_| Ok(()),
            None,
        );
        assert_foreign_runner_busy(plan_result, &id, pid, "planning");
        let after_busy = std::fs::read(manager.state_path(&id))
            .unwrap_or_else(|error| panic!("read state after busy rejection: {error}"));
        child
            .kill()
            .unwrap_or_else(|error| panic!("stop foreign runner: {error}"));
        child
            .wait()
            .unwrap_or_else(|error| panic!("reap foreign runner: {error}"));

        assert_foreign_runner_busy(run_result, &id, pid, "run");
        assert_eq!(after_busy, before, "Busy must not mutate state.json");
        let setup = run_setup_for_guard_test(&manager, &runtime, &id)
            .unwrap_or_else(|error| panic!("run should proceed after runner exits: {error}"));
        assert_eq!(setup.state.phase, SessionPhase::Planned);
    }

    #[test]
    fn setup_run_blocking_rejects_skipped_or_flag_disabled_pr_review() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("create temp dir: {e}"));
        let _home = isolate_application_config(temp.path());
        let _skip_auth = crate::test_support::EnvGuard::set("CRUISE_SKIP_AGENT_AUTH_CHECK", "1");
        let manager = SessionManager::new(temp.path().join("data"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("build runtime: {e}"));
        let config = include_str!("../builtin/pr-review-fix.yaml")
            .replace("create_pr: true", "flags:\n  review: {}\ncreate_pr: true")
            .replace("  address-review:", "  address-review:\n    flag: review");
        for (id, skipped, enabled) in [
            ("20261024000013", true, true),
            ("20261024000014", false, false),
        ] {
            let mut state = SessionState::new(
                id.to_string(),
                temp.path().to_path_buf(),
                crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
                "review".into(),
            );
            state.phase = SessionPhase::Planned;
            state.pr_target = Some(crate::pr_review_fix::PrTarget {
                number: 1,
                title: "test".into(),
                url: "https://github.com/a/b/pull/1".into(),
                head_branch: "feature".into(),
                base_branch: "main".into(),
            });
            state.flags.insert("review".into(), enabled);
            if skipped {
                state.skipped_steps.push("address-review".into());
            }
            manager
                .create(&state)
                .unwrap_or_else(|e| panic!("create session: {e}"));
            let session_dir = manager.sessions_dir().join(id);
            std::fs::write(session_dir.join("config.yaml"), &config)
                .unwrap_or_else(|e| panic!("write config: {e}"));
            std::fs::write(session_dir.join("plan.md"), "# Plan\n")
                .unwrap_or_else(|e| panic!("write plan: {e}"));
            let result = setup_run_blocking(
                &manager,
                runtime.handle(),
                id,
                &CancellationToken::new(),
                RunSetupOptions::default(),
            );
            let Err(error) = result else {
                panic!("unavailable review must reject application execution")
            };
            assert!(
                error
                    .to_string()
                    .contains("enabled, unskipped github-review"),
                "{error}"
            );
        }
        assert!(!manager.worktrees_dir().exists());
    }

    #[test]
    fn setup_run_blocking_resolves_relative_auth_in_prospective_workspace() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _home = isolate_application_config(temp.path());
        let _auth_home = crate::test_support::EnvGuard::set("JCODE_HOME", "relative-auth");
        let _skip = crate::test_support::EnvGuard::remove("CRUISE_SKIP_AGENT_AUTH_CHECK");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("{e}"));
        for mode in [WorkspaceMode::Worktree, WorkspaceMode::CurrentBranch] {
            for selected_expired in [false, true] {
                let case = tempfile::tempdir_in(temp.path()).unwrap_or_else(|e| panic!("{e}"));
                let base_dir = case.path().join("not-a-repository");
                let manager = SessionManager::new(case.path().join("data"));
                let id = "20261024000004";
                let worktree = manager.worktrees_dir().join(id);
                write_relative_auth_fixture(&base_dir, &worktree, mode, selected_expired);
                let mut state = SessionState::new(
                    id.to_string(),
                    base_dir,
                    crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
                    "relative auth application contract".to_string(),
                );
                state.phase = SessionPhase::Suspended;
                state.current_step = Some("agent".into());
                state.has_dag = true;
                state.workspace_mode = mode;
                state.worktree_path = Some(worktree.clone());
                state.worktree_branch = Some("retained-planning-worktree".into());
                manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
                let session_dir = manager.sessions_dir().join(id);
                std::fs::write(session_dir.join("config.yaml"),
                    "sdk: jcode\nmodel: claude/test-model\nsteps:\n  agent:\n    prompt: never dispatch\n",
                ).unwrap_or_else(|e| panic!("{e}"));
                std::fs::write(session_dir.join("plan.md"), "# Plan\n")
                    .unwrap_or_else(|e| panic!("{e}"));
                let compiled = crate::workflow::compile(
                    manager
                        .load_config(&state)
                        .unwrap_or_else(|e| panic!("{e}")),
                )
                .unwrap_or_else(|e| panic!("{e}"));
                let dag = crate::graph::build_graph(&compiled, crate::config::DEFAULT_MAX_RETRIES)
                    .unwrap_or_else(|e| panic!("{e}"));
                crate::graph::persistence::save_graph(&dag, &manager.dag_path(id))
                    .unwrap_or_else(|e| panic!("{e}"));
                let before =
                    std::fs::read(session_dir.join("state.json")).unwrap_or_else(|e| panic!("{e}"));
                let credentials = std::fs::read(worktree.join("relative-auth/auth.json"))
                    .unwrap_or_else(|e| panic!("{e}"));
                let result = setup_run_blocking(
                    &manager,
                    runtime.handle(),
                    id,
                    &CancellationToken::new(),
                    RunSetupOptions {
                        requested_mode: Some(mode),
                        ..RunSetupOptions::default()
                    },
                );
                let Err(error) = result else {
                    panic!("non-repository sentinel must reject setup");
                };
                assert_eq!(
                    error.telemetry_type() == "agent_auth_expired",
                    selected_expired,
                    "{error}"
                );
                if selected_expired {
                    assert_eq!(
                        std::fs::read(session_dir.join("state.json"))
                            .unwrap_or_else(|e| panic!("{e}")),
                        before
                    );
                    assert_eq!(
                        std::fs::read(worktree.join("relative-auth/auth.json"))
                            .unwrap_or_else(|e| panic!("{e}")),
                        credentials
                    );
                    assert!(!manager.clones_dir().exists());
                    assert_eq!(
                        std::fs::read_dir(&worktree)
                            .unwrap_or_else(|e| panic!("{e}"))
                            .count(),
                        1
                    );
                } else {
                    assert!(
                        error.to_string().contains("git")
                            || error.to_string().contains("repository"),
                        "{error}"
                    );
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_run_blocking_rejects_failing_base_ci_before_workspace() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let _home = isolate_application_config(temp.path());
        let _skip_auth = crate::test_support::EnvGuard::set("CRUISE_SKIP_AGENT_AUTH_CHECK", "1");
        let _forge = crate::test_support::EnvGuard::remove("CRUISE_FORGE");
        let _path = issue_test_repo(
            temp.path(),
            "https://github.com/owner/repo.git",
            r#"#!/bin/sh
case "$*" in
  --version) echo 'gh version 2.0' ;;
  *graphql*) printf '%s\n' '{"data":{"repository":{"defaultBranchRef":{"name":"main","target":{"oid":"abc123456789","statusCheckRollup":{"state":"FAILURE"}}}}}}' ;;
  *) exit 1 ;;
esac
"#,
        );
        let manager = SessionManager::new(temp.path().join("data"));
        let id = "20261024000005";
        let mut state = SessionState::new(
            id.to_string(),
            temp.path().join("repo"),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "application base CI wiring".to_string(),
        );
        state.phase = SessionPhase::Planned;
        state.workspace_mode = WorkspaceMode::Worktree;
        manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
        let session_dir = manager.sessions_dir().join(id);
        std::fs::write(
            session_dir.join("config.yaml"),
            "command: [cat]\nsteps:\n  agent:\n    prompt: never invoke an agent\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(session_dir.join("plan.md"), "# Application base CI test\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let before =
            std::fs::read(session_dir.join("state.json")).unwrap_or_else(|e| panic!("{e}"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("{e}"));
        let result = setup_run_blocking(
            &manager,
            runtime.handle(),
            id,
            &CancellationToken::new(),
            RunSetupOptions {
                requested_mode: Some(WorkspaceMode::Worktree),
                ..RunSetupOptions::default()
            },
        );
        let Err(error) = result else {
            panic!("failing base CI must reject application execution");
        };
        assert_eq!(error.telemetry_type(), "base_ci_failed", "{error}");
        assert!(error.to_string().contains("main"), "{error}");
        assert!(!manager.worktrees_dir().exists());
        assert!(!manager.clones_dir().exists());
        assert_eq!(
            std::fs::read(session_dir.join("state.json")).unwrap_or_else(|e| panic!("{e}")),
            before
        );
    }

    #[test]
    fn execution_auth_only_checks_enabled_unskipped_advisors() -> Result<()> {
        use crate::test_support::EnvGuard;
        fn flag_values(enabled: bool) -> crate::flags::FlagValues {
            [("advisor".into(), enabled)].into_iter().collect()
        }
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::tempdir()?;
        let _home = isolate_application_config(temp.path());
        let auth_home = temp.path().join("jcode");
        let _auth_home = EnvGuard::set("JCODE_HOME", &auth_home);
        let _skip = EnvGuard::remove("CRUISE_SKIP_AGENT_AUTH_CHECK");
        let _anthropic_key = EnvGuard::remove("ANTHROPIC_API_KEY");
        let _openai_key = EnvGuard::set("OPENAI_API_KEY", "test-normal-provider-key");
        std::fs::create_dir(&auth_home)?;
        std::fs::write(
            auth_home.join("auth.json"),
            r#"{"anthropic_accounts":[{"access":"expired","expires":1}]}"#,
        )?;
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo)?;
        crate::test_support::init_git_repo(&repo);
        let manager = SessionManager::new(temp.path().join("data"));
        let app = CruiseApplication::new(manager.clone());
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            repo,
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "auth test".into(),
        );
        state.phase = SessionPhase::Planned;
        state.workspace_mode = WorkspaceMode::CurrentBranch;
        manager.create(&state)?;
        let session = manager.sessions_dir().join(&id);
        std::fs::write(session.join("plan.md"), "# Auth test\n")?;
        std::fs::write(
            session.join("config.yaml"),
            r"
sdk: jcode
model: openai/normal
advisor_model: claude/advice
flags:
  advisor: {}
steps:
  ordinary:
    prompt: Implement
  inspect:
    advisor: true
    flag: advisor
    prompt: Inspect
    output_file: advice.md
",
        )?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        for (stored, requested, skip, rejected) in [
            (false, None, false, false),
            (true, None, true, false),
            (true, None, false, true),
            (true, Some(false), false, false),
            (false, Some(true), false, true),
        ] {
            state.flags = flag_values(stored);
            state.skipped_steps = if skip {
                vec!["inspect".into()]
            } else {
                Vec::new()
            };
            manager.save(&state)?;
            let request = RunRequest {
                flags: requested.map(flag_values),
                ..RunRequest::default()
            };
            let early = app.preflight_run_auth(&id, &request);
            let setup = setup_run_blocking(
                &manager,
                runtime.handle(),
                &id,
                &CancellationToken::new(),
                RunSetupOptions {
                    flags_override: request.flags,
                    ..RunSetupOptions::default()
                },
            )
            .map(|_| ());
            for result in [early, setup] {
                if rejected {
                    let error = result
                        .err()
                        .unwrap_or_else(|| panic!("expired advisor auth was accepted"));
                    assert_eq!(error.telemetry_type(), "agent_auth_expired", "{error}");
                } else {
                    result?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn setup_run_blocking_rejects_expired_agent_auth_before_workspace() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _home = isolate_application_config(temp.path());
        let auth_home = temp.path().join("jcode");
        let _auth_home = crate::test_support::EnvGuard::set("JCODE_HOME", &auth_home);
        let _skip = crate::test_support::EnvGuard::remove("CRUISE_SKIP_AGENT_AUTH_CHECK");
        std::fs::create_dir_all(&auth_home).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            auth_home.join("auth.json"),
            r#"{"anthropic_accounts":[{"access":"expired-app-test-token","expires":1}]}"#,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        // If the preflight is missing, git rejects this directory before any SDK can run.
        let base_dir = temp.path().join("not-a-repository");
        std::fs::create_dir_all(&base_dir).unwrap_or_else(|e| panic!("{e}"));
        let manager = SessionManager::new(temp.path().join("data"));
        let id = "20261024000003";
        let mut state = SessionState::new(
            id.to_string(),
            base_dir.clone(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "application auth wiring".to_string(),
        );
        state.phase = SessionPhase::Planned;
        state.workspace_mode = WorkspaceMode::Worktree;
        manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
        let session_dir = manager.sessions_dir().join(id);
        std::fs::write(
            session_dir.join("config.yaml"),
            "sdk: jcode\nmodel: claude/test-model\nsteps:\n  agent:\n    prompt: never invoke an agent\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(session_dir.join("plan.md"), "# Application auth test\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|e| panic!("{e}"));
        let result = setup_run_blocking(
            &manager,
            runtime.handle(),
            id,
            &CancellationToken::new(),
            RunSetupOptions {
                requested_mode: Some(WorkspaceMode::Worktree),
                ..RunSetupOptions::default()
            },
        );
        let Err(error) = result else {
            panic!("expired credentials must reject application execution");
        };
        assert_eq!(error.telemetry_type(), "agent_auth_expired", "{error}");
        assert!(!error.to_string().contains("expired-app-test-token"));
        assert!(!manager.worktrees_dir().exists());
        assert!(!manager.clones_dir().exists());
        assert_eq!(
            std::fs::read_dir(&base_dir)
                .unwrap_or_else(|e| panic!("{e}"))
                .count(),
            0
        );
    }

    #[test]
    fn jcode_checkpoints_defer_cleanup_until_terminal_restoration() -> Result<()> {
        use crate::model_selection::{Sdk, SdkSessionId};
        let _lock = crate::test_support::lock_process();
        for outcome in ["success", "failure", "cancel"] {
            let tmp = tempfile::tempdir()?;
            let _config = isolate_application_config(tmp.path());
            let manager = SessionManager::new(tmp.path().join("data"));
            std::fs::write(
                tmp.path().join("cruise.yaml"),
                "sdk: jcode\ninteractive_planning: true\nsteps:\n  plan:\n    prompt: plan\n",
            )?;
            let source = tmp.path().join("jcode");
            let home = source.join(".cruise-sdk-sessions/original");
            std::fs::create_dir_all(&home)?;
            std::fs::write(home.join(".cruise-session-id"), "original")?;
            std::fs::write(home.join("history"), "original history")?;
            let obsolete = source.join(".cruise-sdk-sessions/obsolete");
            std::fs::create_dir_all(&obsolete)?;
            std::fs::write(obsolete.join(".cruise-session-id"), "obsolete")?;
            let mut state = crate::test_support::make_session("20261023000004", tmp.path());
            state.plan_conversation_id = Some("original".into());
            state.plan_conversation_backend = Some("jcode".into());
            state.plan_conversation_home = Some(source.clone());
            manager.create(&state)?;
            let runtime = Arc::new(ApplicationRuntime::new(manager.clone()));
            let claim = runtime
                .try_begin(&state.id, OperationKind::Generate)
                .unwrap_or_else(|error| panic!("claim checkpoint test plan: {error}"));
            let sink = |_: ApplicationEvent| Ok(());
            let mut context = start_plan_context(
                &manager,
                &state.id,
                OperationKind::Generate,
                &PlanRequest::default(),
                claim,
                &sink,
                None,
            )?;
            let checkpoint = plan_checkpoint_callback(
                manager.clone(),
                state.id.clone(),
                "key".into(),
                Some(source),
                context.claim.token(),
                Arc::clone(&context.cleanup),
            );
            checkpoint(&SdkSessionId {
                sdk: Sdk::Jcode,
                id: "foreign".into(),
            })?;
            assert_eq!(
                std::fs::read_to_string(home.join("history"))
                    .unwrap_or_else(|error| panic!("read original conversation history: {error}")),
                "original history"
            );
            for id in ["obsolete", "original"] {
                checkpoint(&SdkSessionId {
                    sdk: Sdk::Jcode,
                    id: id.into(),
                })?;
            }
            drop(checkpoint);
            match outcome {
                "failure" => {
                    assert!(
                        fail_plan(
                            &manager,
                            &state.id,
                            OperationKind::Generate,
                            &sink,
                            &mut context,
                            CruiseError::Other("failure".into())
                        )
                        .is_err()
                    );
                }
                "cancel" => {
                    context.claim.token().cancel();
                    assert!(cancel_plan(&manager, &state.id, &sink, &mut context).is_err());
                }
                _ => {
                    preserve_plan_checkpoint(&manager, &mut context.state)?;
                    manager.save(&context.state)?;
                }
            }
            assert!(obsolete.exists(), "cleanup follows final restoration");
            drop(context);
            assert!(home.exists(), "final saved conversation must survive");
            assert!(!obsolete.exists(), "only obsolete storage is removed");
        }
        Ok(())
    }

    #[test]
    fn save_failure_hooks_are_resettable() {
        clear_app_config_save_failure();
        fail_next_app_config_save();
        clear_app_config_save_failure();
    }

    #[test]
    fn a_microvm_run_never_reloads_a_workflow_with_a_host_prompt_step() {
        let _lock = crate::test_support::lock_process();
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
        let _home = isolate_application_config(dir.path());
        let _sdk = crate::test_support::EnvGuard::remove("CRUISE_SDK");
        let path = dir.path().join("workflow.yaml");
        std::fs::write(
            &path,
            "command: [echo]\nsteps:\n  first:\n    command: 'true'\n",
        )
        .unwrap_or_else(|e| panic!("write initial config failed: {e}"));
        let reference = crate::session_config::SessionConfigRef::File { path: path.clone() };
        let local = run_config_reloader(false, &reference, None, 3, None)
            .unwrap_or_else(|| panic!("a local run reloads"));
        assert!(
            run_config_reloader(true, &reference, None, 3, None).is_none(),
            "a microVM run gets no reloader"
        );

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &path,
            "command: [echo]\nsteps:\n  first:\n    command: 'true'\n  second:\n    prompt: 'runs on the host'\n",
        )
        .unwrap_or_else(|e| panic!("write updated config failed: {e}"));
        let reloaded = local()
            .unwrap_or_else(|e| panic!("reload failed: {e}"))
            .unwrap_or_else(|| panic!("a local run sees the edited step"));
        assert!(reloaded.compiled.steps.contains_key("second"));
    }

    #[test]
    fn config_reloader_rejects_invalid_updated_config() {
        let _lock = crate::test_support::lock_process();
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
        // This test targets timeout validation, not inherited model selection.
        let _home = isolate_application_config(dir.path());
        let _sdk = crate::test_support::EnvGuard::remove("CRUISE_SDK");
        let path = dir.path().join("workflow.yaml");
        std::fs::write(
            &path,
            "command: [echo]\nsteps:\n  first:\n    command: 'true'\n",
        )
        .unwrap_or_else(|e| panic!("write initial config failed: {e}"));
        let reloader = crate::session_config::config_reloader_for_reference(
            &crate::session_config::SessionConfigRef::File { path: path.clone() },
            None,
            3,
            None,
        )
        .unwrap_or_else(|| panic!("expected a config reloader"));

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            &path,
            "command: [echo]\nsteps:\n  first:\n    command: 'true'\n    timeout: invalid\n",
        )
        .unwrap_or_else(|e| panic!("write updated config failed: {e}"));

        let error = reloader()
            .err()
            .unwrap_or_else(|| panic!("invalid updated config was accepted"));
        assert!(error.to_string().contains("invalid timeout"), "{error}");
    }

    #[test]
    fn same_session_claim_is_busy_and_raii_release_is_identity_safe() {
        let manager = SessionManager::new(
            std::env::temp_dir().join(format!("cruise-{}", Uuid::new_v4().simple())),
        );
        let runtime = Arc::new(ApplicationRuntime::new(manager));
        let first = runtime
            .try_begin("s", OperationKind::Run)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            runtime.try_begin("s", OperationKind::Fix),
            Err(CruiseError::Busy(_))
        ));
        assert!(runtime.cancel_session("s"));
        drop(first);
        assert!(runtime.try_begin("s", OperationKind::Fix).is_ok());
    }
    #[test]
    fn prompt_responses_reject_empty_text_before_lookup() {
        let manager = SessionManager::new(
            std::env::temp_dir().join(format!("cruise-{}", Uuid::new_v4().simple())),
        );
        let runtime = ApplicationRuntime::new(manager);
        let ask = runtime.respond_to_ask("session", "request", "  ".to_string());
        assert!(ask.is_err());
        let option = runtime.respond_to_option(
            "session",
            "request",
            OptionResult {
                next_step: None,
                text_input: Some("\n".to_string()),
            },
        );
        assert!(option.is_err());
    }

    fn shutdown_runtime() -> Arc<ApplicationRuntime> {
        Arc::new(ApplicationRuntime::new(SessionManager::new(
            std::env::temp_dir().join(format!("cruise-{}", Uuid::new_v4().simple())),
        )))
    }

    #[test]
    fn begin_shutdown_cancels_all_claims_and_batch() {
        let runtime = shutdown_runtime();
        let a = runtime
            .try_begin("a", OperationKind::Run)
            .unwrap_or_else(|e| panic!("{e}"));
        let b = runtime
            .try_begin("b", OperationKind::Fix)
            .unwrap_or_else(|e| panic!("{e}"));
        let batch = runtime.try_begin_batch().unwrap_or_else(|e| panic!("{e}"));

        let signalled = runtime.begin_shutdown();

        assert!(a.token().is_cancelled());
        assert!(b.token().is_cancelled());
        assert!(batch.token().is_cancelled());
        assert_eq!(signalled, 3);
    }

    #[test]
    fn begin_shutdown_refuses_new_claims() {
        let runtime = shutdown_runtime();
        let _ = runtime.begin_shutdown();
        assert!(matches!(
            runtime.try_begin("late", OperationKind::Run),
            Err(CruiseError::Interrupted)
        ));
        assert!(matches!(
            runtime.try_begin_batch(),
            Err(CruiseError::Interrupted)
        ));
    }

    #[test]
    fn begin_shutdown_skips_committed_claims() {
        let runtime = shutdown_runtime();
        let claim = runtime
            .try_begin("done", OperationKind::Run)
            .unwrap_or_else(|e| panic!("{e}"));
        let committed = runtime
            .commit_if_active(&claim, || Ok(()))
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(committed);

        let signalled = runtime.begin_shutdown();

        assert_eq!(signalled, 0);
        assert!(!claim.token().is_cancelled());
    }

    #[test]
    fn is_idle_tracks_claim_and_batch_release() {
        let runtime = shutdown_runtime();
        assert!(runtime.is_idle());
        let claim = runtime
            .try_begin("s", OperationKind::Run)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!runtime.is_idle());
        drop(claim);
        assert!(runtime.is_idle());
        let batch = runtime.try_begin_batch().unwrap_or_else(|e| panic!("{e}"));
        assert!(!runtime.is_idle());
        drop(batch);
        assert!(runtime.is_idle());
    }

    #[test]
    fn fixing_the_model_stops_only_the_recovery_work_of_its_run()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let manager = SessionManager::new(temp.path().join("data"));
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::InlineSnapshot,
            "task".to_string(),
        );
        state.phase = SessionPhase::Running;
        let mut run: crate::quint_workflow::Run = serde_json::from_value(serde_json::json!({
            "mode": "on",
            "stage": {"status": "running", "finalizing": true, "preview":
                {"model_sha256": "m", "image": {"name": "p.png", "sha256": "p"}}}
        }))?;
        state.quint_run = Some(run.clone());
        manager.create(&state)?;
        let runtime = Arc::new(ApplicationRuntime::new(manager));
        assert!(!runtime.request_model_fix(&id)?, "nothing is running");
        let claim = runtime.try_begin(&id, OperationKind::Run)?;
        assert!(
            runtime.request_model_fix(&id).is_err(),
            "the first check has found nothing yet"
        );

        run.mismatch_found("list".into())?;
        run.ai_fixes_code()?;
        state.quint_run = Some(run);
        runtime.manager.save(&state)?;
        // The run is still starting, then opens work that is already stopped.
        assert!(runtime.request_model_fix(&id)?);
        assert!(runtime.recovery_token(&claim, true).is_cancelled());
        assert!(runtime.take_model_fix(&claim, false));

        let fixing = runtime.recovery_token(&claim, true);
        assert!(!fixing.is_cancelled());
        assert!(!runtime.take_model_fix(&claim, false));
        assert!(runtime.request_model_fix(&id)?);
        assert!(fixing.is_cancelled());
        assert!(!claim.token().is_cancelled(), "the run itself continues");
        // A request made while the last check was passing still counts.
        assert!(runtime.take_model_fix(&claim, true));
        assert!(!runtime.recovery_token(&claim, true).is_cancelled());
        assert!(!runtime.take_model_fix(&claim, true));
        assert!(runtime.request_model_fix(&id).is_err(), "the check passed");

        let checking = runtime.recovery_token(&claim, true);
        assert!(runtime.cancel_session(&id));
        assert!(checking.is_cancelled());
        assert!(runtime.request_model_fix(&id).is_err());
        Ok(())
    }

    #[test]
    fn cancelled_prompt_wait_returns_interrupted() {
        let temp =
            tempfile::TempDir::new().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let manager = SessionManager::new(temp.path().join("data"));
        let id = SessionManager::new_session_id();
        let state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "prompt".to_string(),
        );
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("failed to create session: {error}"));
        let runtime = Arc::new(ApplicationRuntime::new(manager));
        let claim = runtime
            .try_begin(&id, OperationKind::Run)
            .unwrap_or_else(|e| panic!("{e}"));
        let (request_id, receiver) = runtime
            .register_prompt(&id, claim.identity(), PendingKind::Ask, Some("q?"), None)
            .unwrap_or_else(|e| panic!("{e}"));
        let token = claim.token();
        let identity = claim.identity();
        let (done_tx, done_rx) = mpsc::channel();
        let waiter = {
            let runtime = Arc::clone(&runtime);
            let id = id.clone();
            std::thread::spawn(move || {
                let result =
                    runtime.wait_prompt(&id, &request_id, identity, &receiver, Some(&token));
                let _ = done_tx.send(result.map(|_| ()));
            })
        };
        std::thread::sleep(Duration::from_millis(120));

        let _ = runtime.begin_shutdown();

        let result = done_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("prompt wait did not finish: {e}"));
        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "{result:?}"
        );
        let _ = waiter.join();
    }

    #[test]
    fn plan_request_no_interactive_planning_defaults_and_roundtrips() {
        let request: PlanRequest = serde_json::from_str("{}").unwrap_or_else(|e| panic!("{e}"));
        assert!(!request.no_interactive_planning);
        let request = PlanRequest {
            no_interactive_planning: true,
            ..PlanRequest::default()
        };
        let value = serde_json::to_value(request).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(value["noInteractivePlanning"], true);
    }

    /// Build a session whose workflow file holds `yaml`, for `preflight_plan_request`.
    fn plan_preflight_session(
        temp: &tempfile::TempDir,
        yaml: &str,
        phase: SessionPhase,
    ) -> (SessionManager, SessionState) {
        std::fs::write(temp.path().join("cruise.yaml"), yaml)
            .unwrap_or_else(|error| panic!("write preflight workflow: {error}"));
        let manager = SessionManager::new(temp.path().join("data"));
        let mut state = crate::test_support::make_session("20261203000001", temp.path());
        state.phase = phase;
        (manager, state)
    }

    const COMMAND_PLAN_CHAIN: &str = "sdk: jcode\ninteractive_planning: false\nplan_model: [{model: external, command: [runner]}]\nsteps:\n  plan:\n    prompt: plan\n";

    #[test]
    fn preflight_rejects_interactive_planning_with_command_candidate() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, state) = plan_preflight_session(
            &temp,
            "sdk: jcode\ninteractive_planning: true\nplan_model: [{model: external, command: [runner]}]\nsteps:\n  plan:\n    prompt: plan\n",
            SessionPhase::Draft,
        );
        let Err(error) = preflight_plan_request(
            &manager,
            &state,
            &PlanRequest::default(),
            OperationKind::Generate,
        ) else {
            panic!("interactive planning with a command candidate must be rejected");
        };
        assert!(
            error.to_string().contains("interactive_planning: false"),
            "{error}"
        );
    }

    #[test]
    fn preflight_rejects_grill_with_command_candidate() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, state) = plan_preflight_session(
            &temp,
            "sdk: jcode\ninteractive_planning: true\nplan_model: [{model: external, command: [runner]}]\nsteps:\n  plan:\n    prompt: plan\n",
            SessionPhase::Draft,
        );
        let request = PlanRequest {
            grill: true,
            interactive: Interactive::new(true),
            ..PlanRequest::default()
        };
        let Err(error) =
            preflight_plan_request(&manager, &state, &request, OperationKind::Generate)
        else {
            panic!("grill with a command candidate must be rejected");
        };
        assert!(error.to_string().contains("grill requires"), "{error}");
    }

    #[test]
    fn preflight_accepts_noninteractive_command_candidate_planning() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, state) =
            plan_preflight_session(&temp, COMMAND_PLAN_CHAIN, SessionPhase::Draft);
        preflight_plan_request(
            &manager,
            &state,
            &PlanRequest::default(),
            OperationKind::Generate,
        )
        .unwrap_or_else(|error| panic!("non-interactive command planning must pass: {error}"));
    }

    /// Given: a stale `plan_conversation_id` left by earlier interactive SDK planning
    /// When: a non-interactive command-capable chain runs Fix or Replan
    /// Then: preflight passes, because no SDK conversation is resumed
    #[test]
    fn preflight_ignores_stale_plan_conversation_id_without_resume() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, mut state) =
            plan_preflight_session(&temp, COMMAND_PLAN_CHAIN, SessionPhase::AwaitingApproval);
        state.plan_conversation_id = Some("stale-sdk-conversation".into());
        for operation in [OperationKind::Fix, OperationKind::Replan] {
            preflight_plan_request(&manager, &state, &PlanRequest::default(), operation)
                .unwrap_or_else(|error| {
                    panic!("{operation:?} with a stale conversation ID must pass: {error}")
                });
        }
    }

    /// Given: a non-interactive command-capable chain and an SDK question awaiting an answer
    /// When: planning is requested
    /// Then: preflight rejects it before any request effect
    #[test]
    fn preflight_rejects_pending_sdk_question_with_command_candidate() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, state) =
            plan_preflight_session(&temp, COMMAND_PLAN_CHAIN, SessionPhase::AwaitingInput);
        let Err(error) = preflight_plan_request(
            &manager,
            &state,
            &PlanRequest::default(),
            OperationKind::Generate,
        ) else {
            panic!("a pending SDK question must block a command-capable chain");
        };
        assert!(error.to_string().contains("awaiting an answer"), "{error}");
    }

    /// Given: a legacy top-level `command` with a string model list and a stale conversation ID
    /// When: planning is requested while an SDK question is awaiting an answer
    /// Then: preflight does not gate it, keeping the existing command planning behavior
    #[test]
    fn preflight_does_not_gate_legacy_command_configuration() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, mut state) = plan_preflight_session(
            &temp,
            "command: [echo]\nmodel: [a, b]\nsteps:\n  plan:\n    prompt: plan\n",
            SessionPhase::AwaitingInput,
        );
        state.plan_conversation_id = Some("stale-sdk-conversation".into());
        preflight_plan_request(
            &manager,
            &state,
            &PlanRequest::default(),
            OperationKind::Generate,
        )
        .unwrap_or_else(|error| panic!("legacy command planning must not be gated: {error}"));
    }

    #[test]
    fn preflight_rejects_verify_keeping_sdk_conversation_with_mixed_chain() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _config = isolate_application_config(temp.path());
        let (manager, state) = plan_preflight_session(
            &temp,
            "sdk: jcode\ninteractive_planning: false\nplan_model: [{model: external, command: [runner]}, {model: planner, sdk: jcode}]\nsteps:\n  plan:\n    prompt: plan\n",
            SessionPhase::AwaitingApproval,
        );
        let Err(error) = preflight_plan_request(
            &manager,
            &state,
            &PlanRequest::default(),
            OperationKind::Verify,
        ) else {
            panic!("Verify keeps an SDK conversation and must reject a mixed chain");
        };
        assert!(error.to_string().contains("Ask and Verify"), "{error}");
    }

    #[tokio::test]
    async fn planning_policy_scope_isolated_between_concurrent_sessions() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let with_fallback = crate::workflow_call::resolve_workflow_calls_with_defaults(
            crate::config::WorkflowConfig::from_yaml(
                "model: [primary, fallback]\nsteps:\n  plan:\n    prompt: hi\n",
            )
            .unwrap_or_else(|e| panic!("{e}")),
            ".",
            &crate::workflow_defaults::WorkflowDefaults::default(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let without_fallback = crate::workflow_call::resolve_workflow_calls_with_defaults(
            crate::config::WorkflowConfig::from_yaml("steps:\n  plan:\n    prompt: hi\n")
                .unwrap_or_else(|e| panic!("{e}")),
            ".",
            &crate::workflow_defaults::WorkflowDefaults::default(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let stale_policy = crate::retry::policy_for_config(with_fallback.retry.clone())
            .unwrap_or_else(|| panic!("array model should create a retry policy"));
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let result = crate::retry::with_active_policy(Some(stale_policy), async {
            let first = {
                let barrier = Arc::clone(&barrier);
                with_plan_retry_policy(&with_fallback, async move {
                    barrier.wait().await;
                    crate::retry::active_policy().is_some()
                })
            };
            let second = {
                let barrier = Arc::clone(&barrier);
                with_plan_retry_policy(&without_fallback, async move {
                    barrier.wait().await;
                    crate::retry::active_policy().is_none()
                })
            };
            tokio::join!(first, second)
        })
        .await;

        assert_eq!(result, (true, true));
    }

    #[cfg(unix)]
    #[test]
    fn setup_failure_persists_branch_when_workspace_cleanup_fails() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let repo = application_reload_test_repo(&temp);
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            repo.clone(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "cleanup failure regression".into(),
        );
        state.phase = SessionPhase::Planned;
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session: {error}"));

        let workspace = crate::workspace::prepare_execution_workspace(
            &manager,
            &mut state,
            WorkspaceMode::Worktree,
        )
        .unwrap_or_else(|error| panic!("create session worktree: {error}"));
        crate::workspace::update_session_workspace(&mut state, &workspace);
        let crate::workspace::ExecutionWorkspace::Worktree { ctx, reused: false } = &workspace
        else {
            panic!("expected newly created worktree");
        };
        let branch = ctx.branch.clone();
        state.worktree_base_branch = Some("main".into());
        state.worktree_base_ref = Some("refs/heads/main".into());
        let other_worktree = temp.path().join("other-worktree");
        crate::test_support::run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--force",
                other_worktree
                    .to_str()
                    .unwrap_or_else(|| panic!("worktree path")),
                &branch,
            ],
        );

        let cleanup_result =
            cleanup_new_execution_workspace(&manager, &mut state, &workspace, false);
        let Err(cleanup_error) = cleanup_result else {
            panic!("cleanup should fail while the branch is checked out elsewhere");
        };
        log_execution_workspace_cleanup_failure(&manager, &id, &cleanup_error);
        assert!(
            cleanup_error.to_string().contains("git branch -D failed"),
            "{cleanup_error}"
        );
        assert!(!ctx.path.exists());

        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
        let failure_result = app.persist_setup_failure(
            &id,
            CruiseError::Other("simulated setup failure".into()),
            &sink,
            Some(&state),
        );
        let Err(error) = failure_result else {
            panic!("setup failure should remain the returned error");
        };
        assert_eq!(error.to_string(), "simulated setup failure");

        let saved = manager
            .load(&id)
            .unwrap_or_else(|error| panic!("load failed session: {error}"));
        assert_eq!(saved.worktree_path, None);
        assert_eq!(saved.worktree_branch.as_deref(), Some(branch.as_str()));
        assert_eq!(saved.worktree_base_branch.as_deref(), Some("main"));
        assert_eq!(saved.worktree_base_ref.as_deref(), Some("refs/heads/main"));
        assert!(
            std::fs::read_to_string(manager.run_log_path(&id))
                .unwrap_or_else(|error| panic!("read session run log: {error}"))
                .contains("git branch -D failed")
        );
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_run_persists_branch_when_workspace_cleanup_fails() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let _home = isolate_application_config(temp.path());
        let _skip_auth = crate::test_support::EnvGuard::set("CRUISE_SKIP_AGENT_AUTH_CHECK", "1");
        let repo = application_reload_test_repo(&temp);
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let id = SessionManager::new_session_id();
        let workflow = temp.path().join("workflow.yaml");
        std::fs::write(
            &workflow,
            "command: [cat]\nsteps:\n  main:\n    command: 'true'\n",
        )
        .unwrap_or_else(|error| panic!("write workflow: {error}"));
        let mut state = SessionState::new(
            id.clone(),
            repo.clone(),
            crate::session_config::SessionConfigRef::File { path: workflow },
            "cancel cleanup failure regression".into(),
        );
        state.phase = SessionPhase::Planned;
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create session: {error}"));
        std::fs::write(state.plan_path(&manager.sessions_dir()), "# Plan\n")
            .unwrap_or_else(|error| panic!("write plan: {error}"));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap_or_else(|error| panic!("build runtime: {error}"));
        let mut setup = setup_run_blocking(
            &manager,
            runtime.handle(),
            &id,
            &CancellationToken::new(),
            RunSetupOptions {
                requested_mode: Some(WorkspaceMode::Worktree),
                ..RunSetupOptions::default()
            },
        )
        .unwrap_or_else(|error| panic!("setup run: {error}"));
        let crate::workspace::ExecutionWorkspace::Worktree { ctx, reused: false } =
            &setup.workspace
        else {
            panic!("expected newly created worktree");
        };
        let branch = ctx.branch.clone();
        let other_worktree = temp.path().join("other-worktree");
        crate::test_support::run_git_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--force",
                other_worktree
                    .to_str()
                    .unwrap_or_else(|| panic!("worktree path")),
                &branch,
            ],
        );

        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_: ApplicationEvent| Ok(()));
        let cancel_result = app.persist_cancelled_run(&id, &mut setup, &*sink);
        let Err(error) = cancel_result else {
            panic!("cancelled run should remain the returned error");
        };
        assert!(matches!(&error, CruiseError::Interrupted), "{error}");

        let saved = manager
            .load(&id)
            .unwrap_or_else(|error| panic!("load cancelled session: {error}"));
        assert_eq!(saved.worktree_branch.as_deref(), Some(branch.as_str()));
        assert_eq!(saved.worktree_path, None);
    }

    #[cfg(unix)]
    fn skip_planning_app(
        temp: &tempfile::TempDir,
        input: &str,
    ) -> (CruiseApplication, SessionState) {
        let app = CruiseApplication::new(SessionManager::new(temp.path().join("sessions")));
        let session = app
            .create_session(NewSessionRequest {
                input: input.to_string(),
                base_dir: temp.path().to_path_buf(),
                config_path: None,
                config_yaml: Some("command: [cat]\nsteps:\n  s1:\n    prompt: plan\n".to_string()),
                repo: None,
                pr_number: None,
                workspace_mode: WorkspaceMode::Worktree,
                allow_dirty_working_tree: false,
                attachments: vec![],
                skipped_steps: vec![],
                flags: BTreeMap::default(),
                context: None,
                ..NewSessionRequest::default()
            })
            .unwrap_or_else(|e| panic!("{e}"));
        (app, session)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generate_skip_planning_persists_empty_input_and_keeps_text_in_plan() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap_or_else(|e| panic!("{e}"));
        let _home = crate::test_support::set_fake_home(&home);
        let (app, session) = skip_planning_app(&temp, "skip planning original task");
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_event: ApplicationEvent| Ok(()));

        app.generate(
            &session.id,
            PlanRequest {
                skip_planning: true,
                ..PlanRequest::default()
            },
            sink,
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        let loaded = SessionManager::new(temp.path().join("sessions"))
            .load(&session.id)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(loaded.input, "");
        assert!(loaded.input_as_plan);
        assert!(
            loaded
                .title
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
        );
        assert_eq!(
            app.session_plan(&session.id)
                .unwrap_or_else(|e| panic!("{e}")),
            "skip planning original task"
        );
    }

    #[cfg(unix)]
    fn application_reload_test_repo(temp: &tempfile::TempDir) -> std::path::PathBuf {
        let repo = temp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        crate::test_support::init_git_repo(&repo);
        crate::test_support::run_git_ok(temp.path(), &["init", "--bare", "origin.git"]);
        crate::test_support::run_git_ok(
            &repo,
            &[
                "remote",
                "add",
                "origin",
                temp.path()
                    .join("origin.git")
                    .to_str()
                    .unwrap_or_else(|| panic!("path")),
            ],
        );
        repo
    }

    #[cfg(unix)]
    fn install_application_test_gh(
        temp: &tempfile::TempDir,
    ) -> (std::path::PathBuf, std::path::PathBuf) {
        let bin_dir = temp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e}"));
        let gh_log = temp.path().join("gh.log");
        let gh = bin_dir.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'gh version test'; exit 0; fi\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"pr\" ] && [ \"$2\" = \"create\" ]; then echo 'https://github.com/test/repo/pull/1'; fi\nif [ \"$1\" = \"pr\" ] && [ \"$2\" = \"view\" ]; then echo '{{\"state\":\"OPEN\"}}'; fi\n",
                gh_log.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut permissions = std::fs::metadata(&gh)
            .unwrap_or_else(|e| panic!("{e}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&gh, permissions).unwrap_or_else(|e| panic!("{e}"));
        (bin_dir, gh_log)
    }

    #[cfg(unix)]
    fn setup_application_no_pr_reload(
        temp: &tempfile::TempDir,
        repo: &std::path::Path,
        id: &str,
    ) -> (CruiseApplication, SessionManager, std::path::PathBuf) {
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let workflow_path = temp.path().join("workflow.yaml");
        let reload_script = temp.path().join("reload-workflow.sh");
        let updated_config = r#"command: [cat]
create_pr: false
cleanup_after_pr: true
steps:
  report:
    command: "printf report > local-report.txt; printf logged"
after-pr:
  forbidden:
    command: "touch after-pr-ran.txt"
"#;
        let script = format!(
            "#!/bin/sh\nprintf switched > switched.txt\ncat > '{}' <<'EOF'\n{}\nEOF\n",
            workflow_path.display(),
            updated_config
        );
        std::fs::write(&reload_script, script).unwrap_or_else(|e| panic!("{e}"));
        let mut permissions = std::fs::metadata(&reload_script)
            .unwrap_or_else(|e| panic!("{e}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&reload_script, permissions).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(
            &workflow_path,
            format!(
                "command: [cat]\ncreate_pr: true\ncleanup_after_pr: true\nsteps:\n  switch:\n    command: \"sh {}\"\n  report:\n    command: \"printf report > local-report.txt; printf logged\"\nafter-pr:\n  forbidden:\n    command: \"touch after-pr-ran.txt\"\n",
                reload_script.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut state = SessionState::new(
            id.to_string(),
            repo.to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: workflow_path,
            },
            "report without PR".to_string(),
        );
        state.phase = SessionPhase::Planned;
        state.workspace_mode = WorkspaceMode::Worktree;
        manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(state.plan_path(&manager.sessions_dir()), "# Plan\n")
            .unwrap_or_else(|e| panic!("{e}"));
        let artifacts = state.artifacts_path(&manager.sessions_dir());
        std::fs::create_dir_all(&artifacts).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(artifacts.join("report.md"), "retained report")
            .unwrap_or_else(|e| panic!("{e}"));
        (app, manager, artifacts)
    }

    #[cfg(unix)]
    fn application_test_git_head(dir: &std::path::Path) -> String {
        let output = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap_or_else(|e| panic!("git rev-parse failed to start: {e}"));
        assert!(output.status.success(), "git rev-parse HEAD failed");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn application_worktree_accepted_no_pr_reload_suppresses_pr_side_effects() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap_or_else(|e| panic!("{e}"));
        let _home = crate::test_support::set_fake_home(&home);
        let repo = application_reload_test_repo(&temp);
        let (bin_dir, gh_log) = install_application_test_gh(&temp);
        let _path = crate::test_support::prepend_to_path(&bin_dir);
        let id = "20261020000003";
        let (app, manager, artifacts) = setup_application_no_pr_reload(&temp, &repo, id);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_event: ApplicationEvent| Ok(()));

        let result = app
            .run_with_log_sink(id, RunRequest::default(), sink, None)
            .await;

        assert!(
            result.is_ok(),
            "accepted no-PR reload should complete: {result:?}"
        );
        let saved = manager.load(id).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(saved.phase, SessionPhase::Completed));
        assert!(saved.pr_url.is_none());
        assert_eq!(
            saved.pr_skipped_reason,
            Some(crate::session::PrSkippedReason::Disabled)
        );
        let worktree_path = saved
            .worktree_path
            .as_ref()
            .unwrap_or_else(|| panic!("completed session should retain its worktree path"));
        assert!(worktree_path.is_dir());
        assert!(worktree_path.join("local-report.txt").is_file());
        assert!(!worktree_path.join("after-pr-ran.txt").exists());
        assert_eq!(
            std::fs::read_to_string(artifacts.join("report.md")).unwrap_or_else(|e| panic!("{e}")),
            "retained report"
        );
        assert!(
            std::fs::read_to_string(manager.run_log_path(id))
                .unwrap_or_else(|e| panic!("{e}"))
                .contains("logged")
        );
        assert_eq!(
            application_test_git_head(worktree_path),
            application_test_git_head(&repo),
            "accepted no-PR reload must not commit"
        );
        let refs = std::process::Command::new("git")
            .args([
                "--git-dir",
                temp.path()
                    .join("origin.git")
                    .to_str()
                    .unwrap_or_else(|| panic!("path")),
                "show-ref",
            ])
            .output()
            .unwrap_or_else(|e| panic!("git show-ref failed to start: {e}"));
        assert!(
            refs.stdout.is_empty(),
            "accepted no-PR reload must not push"
        );
        assert!(!gh_log.exists(), "accepted no-PR reload must not invoke gh");
    }
    #[test]
    fn application_approve_no_pr_repo_persists_planned_phase_and_workspace() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _home = crate::test_support::set_fake_home(temp.path());
        let _sdk = crate::test_support::EnvGuard::remove("CRUISE_SDK");
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let id = "20261021000004";
        let clone_path = manager.clones_dir().join(id);
        std::fs::create_dir_all(clone_path.join(".git")).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(clone_path.join("clone-marker"), "retained")
            .unwrap_or_else(|e| panic!("{e}"));
        let worktree_path = manager.worktrees_dir().join(id);
        std::fs::create_dir_all(&worktree_path).unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(worktree_path.join("worktree-marker"), "retained")
            .unwrap_or_else(|e| panic!("{e}"));
        let workflow_path = temp.path().join("workflow.yaml");
        std::fs::write(
            &workflow_path,
            "command: [cat]\ncreate_pr: false\nsteps:\n  implement:\n    command: 'true'\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut session = SessionState::new(
            id.to_string(),
            clone_path.clone(),
            crate::session_config::SessionConfigRef::File {
                path: workflow_path,
            },
            "retain no-PR repository workspace".to_string(),
        );
        session.repo = Some("owner/repo".to_string());
        let worktree_branch = format!("cruise/{id}-task");
        session.worktree_path = Some(worktree_path.clone());
        session.worktree_branch = Some(worktree_branch.clone());
        manager.create(&session).unwrap_or_else(|e| panic!("{e}"));
        let plan_path = session.plan_path(&manager.sessions_dir());
        std::fs::write(&plan_path, "# Approved plan\n").unwrap_or_else(|e| panic!("{e}"));

        let approved = app.approve(id).unwrap_or_else(|e| panic!("{e}"));
        let saved = manager.load(id).unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(approved.phase, SessionPhase::Planned);
        assert_eq!(saved.phase, SessionPhase::Planned);
        for state in [&approved, &saved] {
            assert_eq!(state.base_dir, clone_path);
            assert_eq!(
                state.worktree_path.as_deref(),
                Some(worktree_path.as_path())
            );
            assert_eq!(
                state.worktree_branch.as_deref(),
                Some(worktree_branch.as_str())
            );
        }
        assert!(clone_path.join("clone-marker").is_file());
        assert!(worktree_path.join("worktree-marker").is_file());
        assert_eq!(
            std::fs::read_to_string(plan_path).unwrap_or_else(|e| panic!("{e}")),
            "# Approved plan\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replan_of_input_as_plan_session_uses_plan_md_as_input() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap_or_else(|e| panic!("{e}"));
        let _home = crate::test_support::set_fake_home(&home);
        let (app, session) = skip_planning_app(&temp, "zebra-unicorn distinctive task");
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|_event: ApplicationEvent| Ok(()));
        app.generate(
            &session.id,
            PlanRequest {
                skip_planning: true,
                ..PlanRequest::default()
            },
            Arc::clone(&sink),
        )
        .await
        .unwrap_or_else(|e| panic!("{e}"));

        app.replan(&session.id, PlanRequest::default(), sink)
            .await
            .unwrap_or_else(|e| panic!("{e}"));

        let plan = app
            .session_plan(&session.id)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(plan.contains("zebra-unicorn distinctive task"), "{plan}");
    }

    #[cfg(unix)]
    #[test]
    fn use_input_as_plan_persists_empty_input_for_webui_path() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap_or_else(|e| panic!("{e}"));
        let _home = crate::test_support::set_fake_home(&home);
        let (app, session) = skip_planning_app(&temp, "webui draft task");
        let manager = SessionManager::new(temp.path().join("sessions"));
        let mut draft = manager.load(&session.id).unwrap_or_else(|e| panic!("{e}"));
        draft.phase = SessionPhase::Draft;
        manager.save(&draft).unwrap_or_else(|e| panic!("{e}"));

        app.use_input_as_plan(&session.id, &|_event: ApplicationEvent| Ok(()))
            .unwrap_or_else(|e| panic!("{e}"));

        let loaded = manager.load(&session.id).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(loaded.input, "");
        assert!(loaded.input_as_plan);
        assert!(
            loaded
                .title
                .as_deref()
                .is_some_and(|t| !t.trim().is_empty())
        );
        assert_eq!(
            app.session_plan(&session.id)
                .unwrap_or_else(|e| panic!("{e}")),
            "webui draft task"
        );
    }

    #[cfg(unix)]
    #[test]
    fn use_input_as_plan_failure_keeps_original_input() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let home = temp.path().join("home");
        std::fs::create_dir_all(&home).unwrap_or_else(|e| panic!("{e}"));
        let _home = crate::test_support::set_fake_home(&home);
        let (app, session) = skip_planning_app(&temp, "keep me");
        let manager = SessionManager::new(temp.path().join("sessions"));
        let mut state = manager.load(&session.id).unwrap_or_else(|e| panic!("{e}"));
        state.phase = SessionPhase::Planned;
        manager.save(&state).unwrap_or_else(|e| panic!("{e}"));

        let result = app.use_input_as_plan(&session.id, &|_event: ApplicationEvent| Ok(()));

        assert!(result.is_err());
        let loaded = manager.load(&session.id).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(loaded.input, "keep me");
        assert!(!loaded.input_as_plan);
    }

    #[test]
    fn session_view_version_tracks_external_disk_changes() {
        let temp =
            tempfile::TempDir::new().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let data = temp.path().join("data");
        let manager = SessionManager::new(data.clone());
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "version".to_string(),
        );
        state.phase = SessionPhase::Planned;
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("create failed: {error}"));
        let app = CruiseApplication::new(manager.clone());
        let version = |app: &CruiseApplication| {
            app.session_view_version(&id)
                .unwrap_or_else(|error| panic!("version failed: {error}"))
        };

        let v0 = version(&app);
        assert_eq!(
            v0,
            version(&app),
            "token must be stable when nothing changed"
        );

        let other = SessionManager::new(data.clone());
        let mut external = other
            .load(&id)
            .unwrap_or_else(|error| panic!("load failed: {error}"));
        external.title = Some("changed by another process".to_string());
        other
            .save(&external)
            .unwrap_or_else(|error| panic!("save failed: {error}"));
        let v1 = version(&app);
        assert_ne!(v0, v1, "external state save must change the token");

        let plan_path = state.plan_path(&manager.sessions_dir());
        std::fs::write(&plan_path, "# plan\n")
            .unwrap_or_else(|error| panic!("write plan failed: {error}"));
        let v2 = version(&app);
        assert_ne!(v1, v2, "plan.md write must change the token");

        let dag_path = manager.dag_path(&id);
        std::fs::write(&dag_path, "{}").unwrap_or_else(|error| panic!("write dag failed: {error}"));
        let v3 = version(&app);
        assert_ne!(v2, v3, "graph file write must change the token");
    }

    #[test]
    fn session_view_version_errors_for_missing_session() {
        let temp =
            tempfile::TempDir::new().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let app = CruiseApplication::new(SessionManager::new(temp.path().join("data")));
        assert!(app.session_view_version("20260101000000").is_err());
    }

    #[test]
    fn session_plan_available_requires_nonempty_readable_markdown_and_ignores_plan_error() {
        let temp =
            tempfile::TempDir::new().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let manager = SessionManager::new(temp.path().join("data"));
        let id = SessionManager::new_session_id();
        let mut state = SessionState::new(
            id.clone(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "plan availability".to_string(),
        );
        state.phase = SessionPhase::AwaitingApproval;
        state.plan_error = Some("stale error is presentation metadata".to_string());
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("failed to create session: {error}"));
        let app = CruiseApplication::new(manager.clone());
        let plan_path = state.plan_path(&manager.sessions_dir());

        assert!(!app.session_plan_available(&state));

        std::fs::write(&plan_path, "")
            .unwrap_or_else(|error| panic!("failed to write empty plan: {error}"));
        assert!(!app.session_plan_available(&state));

        std::fs::write(&plan_path, " \n\t")
            .unwrap_or_else(|error| panic!("failed to write whitespace plan: {error}"));
        assert!(!app.session_plan_available(&state));

        std::fs::write(&plan_path, "# A usable plan\n")
            .unwrap_or_else(|error| panic!("failed to write usable plan: {error}"));
        assert!(app.session_plan_available(&state));

        std::fs::remove_file(&plan_path)
            .unwrap_or_else(|error| panic!("failed to remove plan: {error}"));
        std::fs::create_dir(&plan_path)
            .unwrap_or_else(|error| panic!("failed to replace plan with directory: {error}"));
        assert!(!app.session_plan_available(&state));
    }

    #[test]
    fn application_listing_hides_transient_exec_sessions() {
        let tmp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut ordinary = SessionState::new(
            "20260830000000".to_string(),
            tmp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "ordinary".to_string(),
        );
        ordinary.phase = SessionPhase::Planned;
        let mut exec = ordinary.clone();
        exec.id = "20260830000001".to_string();
        exec.exec = true;
        manager.create(&ordinary).unwrap_or_else(|e| panic!("{e}"));
        manager.create(&exec).unwrap_or_else(|e| panic!("{e}"));

        let app = CruiseApplication::new(manager);
        let sessions = app.list_sessions().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            vec!["20260830000000"]
        );
    }

    #[test]
    fn failed_and_suspended_sessions_allow_current_step_editing() {
        let tmp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let app = CruiseApplication::new(SessionManager::new(tmp.path().to_path_buf()));
        for phase in [
            SessionPhase::Failed("failed".to_string()),
            SessionPhase::Suspended,
        ] {
            let mut state = SessionState::new(
                "20260830000002".to_string(),
                PathBuf::from("/tmp"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            state.phase = phase;
            assert!(
                app.capabilities(&state)
                    .contains(&SessionAction::EditCurrentStep)
            );
        }
    }

    #[test]
    fn batch_reservations_use_parent_linked_tokens() {
        let manager = SessionManager::new(
            std::env::temp_dir().join(format!("cruise-{}", Uuid::new_v4().simple())),
        );
        let runtime = Arc::new(ApplicationRuntime::new(manager));
        let batch = runtime.try_begin_batch().unwrap_or_else(|e| panic!("{e}"));
        let state = SessionState::new_draft(
            "s".to_string(),
            PathBuf::from("/tmp"),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        let reservation = batch.reserve(&[state]);
        assert_eq!(reservation.reserved.len(), 1);
        batch.cancel();
        assert!(reservation.reserved[0].token().is_cancelled());
    }

    #[test]
    fn batch_parallelism_one_keeps_queued_sessions_at_their_persisted_phase() {
        let temp = tempfile::TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let manager = SessionManager::new(temp.path().to_path_buf());
        let mut planned = SessionState::new(
            "20260830000000".to_string(),
            temp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "planned batch session".to_string(),
        );
        planned.phase = SessionPhase::Planned;
        let mut suspended = planned.clone();
        suspended.id = "20260830000001".to_string();
        suspended.input = "suspended batch session".to_string();
        suspended.phase = SessionPhase::Suspended;
        manager
            .create(&planned)
            .unwrap_or_else(|error| panic!("failed to create planned session: {error}"));
        manager
            .create(&suspended)
            .unwrap_or_else(|error| panic!("failed to create suspended session: {error}"));

        let runtime = Arc::new(ApplicationRuntime::new(manager.clone()));
        let batch = runtime
            .try_begin_batch()
            .unwrap_or_else(|error| panic!("{error}"));
        let candidates = manager
            .run_all_candidates()
            .unwrap_or_else(|error| panic!("failed to list batch candidates: {error}"));
        assert_eq!(candidates.len(), 2);
        let reservation = batch.reserve(&candidates);
        let mut queued = reservation
            .reserved
            .into_iter()
            .zip(candidates)
            .collect::<std::collections::VecDeque<_>>();
        let parallelism = 1;
        assert!(queued.len() > parallelism);

        let (active_claim, active_state) = queued
            .pop_front()
            .unwrap_or_else(|| panic!("missing first queued session"));
        let (_, queued_state) = queued
            .front()
            .unwrap_or_else(|| panic!("missing second queued session"));
        assert_eq!(active_state.phase, SessionPhase::Planned);
        assert_eq!(queued_state.phase, SessionPhase::Suspended);
        assert_eq!(
            runtime.active_operation(active_claim.session_id()),
            Some(OperationKind::BatchQueued)
        );
        assert_eq!(
            runtime.active_operation(&queued_state.id),
            Some(OperationKind::BatchQueued)
        );

        let persisted_queued = manager
            .load(&queued_state.id)
            .unwrap_or_else(|error| panic!("failed to reload queued session: {error}"));
        assert_eq!(persisted_queued.phase, SessionPhase::Suspended);

        assert!(
            !runtime.promote_batch_claim(active_claim.session_id(), active_claim.identity() + 1)
        );
        assert_eq!(
            runtime.active_operation(active_claim.session_id()),
            Some(OperationKind::BatchQueued)
        );
        assert!(active_claim.promote_to_batch_run());
        assert_eq!(
            runtime.active_operation(active_claim.session_id()),
            Some(OperationKind::BatchRun)
        );
        assert_eq!(
            runtime.active_operation(&queued_state.id),
            Some(OperationKind::BatchQueued)
        );
        let persisted_queued = manager
            .load(&queued_state.id)
            .unwrap_or_else(|error| panic!("failed to reload queued session: {error}"));
        assert_eq!(persisted_queued.phase, SessionPhase::Suspended);
    }

    #[test]
    fn request_defaults_keep_rate_limit_retries() {
        assert_eq!(
            RunRequest::default().rate_limit_retries,
            DEFAULT_RATE_LIMIT_RETRIES
        );
        assert_eq!(
            PlanRequest::default().rate_limit_retries,
            DEFAULT_RATE_LIMIT_RETRIES
        );
        let run: RunRequest = serde_json::from_str("{}").unwrap_or_else(|e| panic!("{e}"));
        let plan: PlanRequest = serde_json::from_str("{}").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(run.rate_limit_retries, DEFAULT_RATE_LIMIT_RETRIES);
        assert_eq!(plan.rate_limit_retries, DEFAULT_RATE_LIMIT_RETRIES);
    }

    #[test]
    fn log_tail_reads_only_requested_lines() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let path = dir.path().join("run.log");
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            read_log_tail(&path, 2).unwrap_or_else(|e| panic!("{e}")),
            "three\nfour"
        );
        assert_eq!(
            read_log_tail(&path, 0).unwrap_or_else(|e| panic!("{e}")),
            ""
        );
    }

    #[cfg(unix)]
    fn create_model_logging_session(
        app: &CruiseApplication,
        base_dir: &std::path::Path,
        input: &str,
        model: &str,
    ) -> SessionState {
        app.create_session(NewSessionRequest {
            input: input.to_string(),
            base_dir: base_dir.to_path_buf(),
            config_path: None,
            config_yaml: Some(format!(
                "command: [sh, -c, 'cat']\nmodel: '{model}'\nsteps:\n  s1:\n    prompt: model logging\n"
            )),
            repo: None,
            pr_number: None,
            workspace_mode: WorkspaceMode::Worktree,
            allow_dirty_working_tree: false,
            attachments: vec![],
            skipped_steps: vec![],
            flags: BTreeMap::default(),
            context: None,
            ..NewSessionRequest::default()
        })
        .unwrap_or_else(|e| panic!("create model logging session: {e}"))
    }

    #[cfg(unix)]
    fn info_events(events: &[ApplicationEvent]) -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|event| match event {
                ApplicationEvent::LogChunk {
                    session_id: Some(session_id),
                    stream: EventStream::Info,
                    text,
                    batch: false,
                } => Some((session_id.clone(), text.clone())),
                _ => None,
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generate_delivers_model_notice_as_info_and_persists_the_same_text() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let session = create_model_logging_session(
            &app,
            temp.path(),
            "application model logging",
            "provider/application-model:free:xhigh",
        );
        let events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));
        let sink_events = Arc::clone(&events);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event: ApplicationEvent| {
            sink_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            Ok(())
        });

        app.generate(&session.id, PlanRequest::default(), sink)
            .await
            .unwrap_or_else(|e| panic!("generate should complete: {e}"));

        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            info_events(&events),
            vec![(
                session.id.clone(),
                "Model: provider/application-model:free:xhigh".to_string()
            )]
        );
        assert!(
            events.iter().all(|event| !matches!(
                event,
                ApplicationEvent::PlanChunk { text, .. } if text.contains("Model:")
            )),
            "model notices must not contaminate plan content events: {events:?}"
        );
        let log = std::fs::read_to_string(manager.run_log_path(&session.id))
            .unwrap_or_else(|e| panic!("read application run.log: {e}"));
        assert!(
            log.contains("[info] Model: provider/application-model:free:xhigh"),
            "saved log should contain the same info text: {log}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quiet_application_planning_still_persists_and_delivers_model_info() {
        let _lock = crate::test_support::lock_process();
        let _quiet = crate::console_mode::quiet_guard();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let session = create_model_logging_session(
            &app,
            temp.path(),
            "quiet application model logging",
            "provider/quiet-model",
        );
        let events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));
        let sink_events = Arc::clone(&events);
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event: ApplicationEvent| {
            sink_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            Ok(())
        });

        app.generate(&session.id, PlanRequest::default(), sink)
            .await
            .unwrap_or_else(|e| panic!("quiet generate should complete: {e}"));

        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(
            info_events(&events),
            vec![(
                session.id.clone(),
                "Model: provider/quiet-model".to_string()
            )]
        );
        let log = std::fs::read_to_string(manager.run_log_path(&session.id))
            .unwrap_or_else(|e| panic!("read quiet run.log: {e}"));
        assert!(log.contains("[info] Model: provider/quiet-model"), "{log}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn info_event_delivery_failure_is_reported_after_the_notice_is_saved() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let session = create_model_logging_session(
            &app,
            temp.path(),
            "failed info delivery",
            "provider/failing-sink-model",
        );
        let sink: Arc<dyn ApplicationEventSink> = Arc::new(|event: ApplicationEvent| {
            if matches!(
                event,
                ApplicationEvent::LogChunk {
                    stream: EventStream::Info,
                    ..
                }
            ) {
                Err(CruiseError::Other("info sink closed".to_string()))
            } else {
                Ok(())
            }
        });

        let error = app
            .generate(&session.id, PlanRequest::default(), sink)
            .await
            .err()
            .unwrap_or_else(|| panic!("failed Info delivery must fail the operation"));
        assert!(
            error.to_string().contains("planning event delivery failed"),
            "unexpected delivery error: {error}"
        );
        let log = std::fs::read_to_string(manager.run_log_path(&session.id))
            .unwrap_or_else(|e| panic!("read failed-delivery run.log: {e}"));
        assert!(
            log.contains("[info] Model: provider/failing-sink-model"),
            "the file write must happen before event delivery: {log}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_plan_sessions_keep_model_info_in_their_own_logs_and_events() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let first = create_model_logging_session(
            &app,
            temp.path(),
            "parallel first",
            "provider/parallel-first",
        );
        let second = create_model_logging_session(
            &app,
            temp.path(),
            "parallel second",
            "provider/parallel-second",
        );
        let first_events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));
        let second_events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));
        let first_sink_events = Arc::clone(&first_events);
        let second_sink_events = Arc::clone(&second_events);
        let first_sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
            first_sink_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            Ok(())
        });
        let second_sink: Arc<dyn ApplicationEventSink> = Arc::new(move |event| {
            second_sink_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(event);
            Ok(())
        });

        let (first_result, second_result) = tokio::join!(
            app.generate(&first.id, PlanRequest::default(), first_sink),
            app.generate(&second.id, PlanRequest::default(), second_sink),
        );
        first_result.unwrap_or_else(|e| panic!("first generate failed: {e}"));
        second_result.unwrap_or_else(|e| panic!("second generate failed: {e}"));

        let first_log = std::fs::read_to_string(manager.run_log_path(&first.id))
            .unwrap_or_else(|e| panic!("read first log: {e}"));
        let second_log = std::fs::read_to_string(manager.run_log_path(&second.id))
            .unwrap_or_else(|e| panic!("read second log: {e}"));
        assert!(first_log.contains("Model: provider/parallel-first"));
        assert!(
            !first_log.contains("parallel-second"),
            "first log: {first_log}"
        );
        assert!(second_log.contains("Model: provider/parallel-second"));
        assert!(
            !second_log.contains("parallel-first"),
            "second log: {second_log}"
        );
        assert_eq!(
            info_events(
                &first_events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            ),
            vec![(
                first.id.clone(),
                "Model: provider/parallel-first".to_string()
            )]
        );
        assert_eq!(
            info_events(
                &second_events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            ),
            vec![(
                second.id.clone(),
                "Model: provider/parallel-second".to_string()
            )]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generate_fix_ask_and_replan_each_append_their_model_notice() {
        let _lock = crate::test_support::lock_process();
        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e}"));
        let _app_config = isolate_application_config(temp.path());
        let manager = SessionManager::new(temp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        let session = create_model_logging_session(
            &app,
            temp.path(),
            "all planning operations",
            "provider/all-operations",
        );
        let events = Arc::new(Mutex::new(Vec::<ApplicationEvent>::new()));

        let run_operation = |events: &Arc<Mutex<Vec<ApplicationEvent>>>| {
            let sink_events = Arc::clone(events);
            Arc::new(move |event: ApplicationEvent| {
                sink_events
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(event);
                Ok(())
            }) as Arc<dyn ApplicationEventSink>
        };
        app.generate(&session.id, PlanRequest::default(), run_operation(&events))
            .await
            .unwrap_or_else(|e| panic!("generate failed: {e}"));
        app.fix(
            &session.id,
            "fix the generated plan".to_string(),
            None,
            run_operation(&events),
        )
        .await
        .unwrap_or_else(|e| panic!("fix failed: {e}"));
        app.ask(
            &session.id,
            "what did the plan change?".to_string(),
            None,
            run_operation(&events),
        )
        .await
        .unwrap_or_else(|e| panic!("ask failed: {e}"));
        app.replan(&session.id, PlanRequest::default(), run_operation(&events))
            .await
            .unwrap_or_else(|e| panic!("replan failed: {e}"));

        let events = events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let info = info_events(&events);
        assert_eq!(
            info.len(),
            4,
            "each plan operation should announce once: {info:?}"
        );
        assert!(
            info.iter().all(|(id, text)| {
                id == &session.id && text == "Model: provider/all-operations"
            })
        );
        let log = std::fs::read_to_string(manager.run_log_path(&session.id))
            .unwrap_or_else(|e| panic!("read all-operations log: {e}"));
        assert_eq!(
            log.matches("[info] Model: provider/all-operations").count(),
            4,
            "all plan operations should append instead of overwrite: {log}"
        );
    }
}

#[cfg(all(test, unix))]
mod merge_pr_tests {
    use super::*;
    use crate::pr_merge::fake_gh::{FakeGh, view_json};

    const URL: &str = "https://github.com/owner/repo/pull/9";
    const ID: &str = "20261009000000";

    struct Fixture {
        tmp: tempfile::TempDir,
        gh: FakeGh,
        app: CruiseApplication,
        manager: SessionManager,
        _path: crate::test_support::EnvGuard,
        _lock: crate::test_support::ProcessLock,
    }

    fn fixture() -> Fixture {
        let lock = crate::test_support::lock_process();
        let tmp = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let gh = FakeGh::install(tmp.path());
        let path = crate::test_support::prepend_to_path(&gh.bin());
        gh.set("view.out", &view_json("OPEN"));
        let manager = SessionManager::new(tmp.path().join("sessions"));
        let app = CruiseApplication::new(manager.clone());
        Fixture {
            tmp,
            gh,
            app,
            manager,
            _path: path,
            _lock: lock,
        }
    }

    /// Persist a Completed session that owns a real git worktree.
    fn completed_with_worktree(f: &Fixture, pr_url: Option<&str>) -> SessionState {
        let repo = f.tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        crate::test_support::init_git_repo(&repo);
        let (ctx, _) = crate::worktree::setup_session_worktree(
            &repo,
            ID,
            "task",
            &f.tmp.path().join("worktrees"),
            None,
            &crate::worktree::WorktreeBase::default(),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let mut state = SessionState::new(
            ID.to_string(),
            repo,
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        state.phase = SessionPhase::Completed;
        state.worktree_path = Some(ctx.path);
        state.worktree_branch = Some(ctx.branch);
        state.pr_url = pr_url.map(str::to_string);
        f.manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
        state
    }

    fn assert_kept(f: &Fixture, state: &SessionState) {
        assert!(f.manager.load(ID).is_ok(), "session record must remain");
        let path = state
            .worktree_path
            .as_ref()
            .unwrap_or_else(|| panic!("path"));
        assert!(path.is_dir(), "worktree must remain");
    }

    #[test]
    fn merge_pr_capability_requires_completed_with_pr_url() {
        let f = fixture();
        let mut state = completed_with_worktree(&f, Some(URL));
        assert!(f.app.capabilities(&state).contains(&SessionAction::MergePr));

        state.pr_url = None;
        assert!(!f.app.capabilities(&state).contains(&SessionAction::MergePr));

        state.pr_url = Some(URL.to_string());
        state.phase = SessionPhase::Planned;
        assert!(!f.app.capabilities(&state).contains(&SessionAction::MergePr));
    }

    #[test]
    fn inspect_pr_for_merge_returns_status_for_session_pr() {
        let f = fixture();
        completed_with_worktree(&f, Some(URL));

        let status = f
            .app
            .inspect_pr_for_merge(ID)
            .unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(status.state, "OPEN");
        assert!(f.gh.log().contains(URL), "{}", f.gh.log());
    }

    #[test]
    fn merge_pr_requires_completed_session_with_pr() {
        let f = fixture();
        // No PR URL.
        completed_with_worktree(&f, None);
        assert!(matches!(
            f.app.merge_pr(ID, PrMergeMethod::Squash),
            Err(CruiseError::Other(_))
        ));
        assert_eq!(f.gh.merge_calls(), Vec::<String>::new());

        // Not Completed.
        let mut state = f.manager.load(ID).unwrap_or_else(|e| panic!("{e}"));
        state.pr_url = Some(URL.to_string());
        state.phase = SessionPhase::Planned;
        f.manager.save(&state).unwrap_or_else(|e| panic!("{e}"));
        assert!(matches!(
            f.app.merge_pr(ID, PrMergeMethod::Squash),
            Err(CruiseError::Other(_))
        ));
        assert_eq!(f.gh.merge_calls(), Vec::<String>::new());
    }

    #[test]
    fn merge_pr_does_not_merge_when_pr_is_not_open() {
        let f = fixture();
        let state = completed_with_worktree(&f, Some(URL));
        f.gh.set("view.out", &view_json("CLOSED"));

        let result = f.app.merge_pr(ID, PrMergeMethod::Squash);

        assert!(matches!(result, Err(CruiseError::Other(_))), "{result:?}");
        assert_eq!(f.gh.merge_calls(), Vec::<String>::new());
        assert_kept(&f, &state);
    }

    #[test]
    fn merge_pr_is_busy_when_session_has_active_operation() {
        let f = fixture();
        completed_with_worktree(&f, Some(URL));
        let _claim = f
            .app
            .runtime
            .try_begin(ID, OperationKind::Mutate)
            .unwrap_or_else(|e| panic!("{e}"));

        let result = f.app.merge_pr(ID, PrMergeMethod::Squash);

        assert!(matches!(result, Err(CruiseError::Busy(_))), "{result:?}");
        assert_eq!(f.gh.merge_calls(), Vec::<String>::new());
    }

    #[test]
    fn merge_pr_cleans_workspace_only_after_closed_or_merged() {
        for after in ["MERGED", "CLOSED"] {
            let f = fixture();
            let state = completed_with_worktree(&f, Some(URL));
            f.gh.set("view_after.out", &view_json(after));

            let outcome = f
                .app
                .merge_pr(ID, PrMergeMethod::Rebase)
                .unwrap_or_else(|e| panic!("{e}"));

            assert_eq!(outcome, MergePrOutcome::Cleaned, "{after}");
            assert_eq!(f.gh.merge_calls(), vec![format!("pr merge {URL} --rebase")]);
            assert!(f.manager.load(ID).is_err(), "session must be deleted");
            let path = state.worktree_path.unwrap_or_else(|| panic!("path"));
            assert!(!path.exists(), "worktree must be removed");
        }
    }

    #[test]
    fn merge_pr_keeps_session_when_pr_stays_open() {
        let f = fixture();
        let state = completed_with_worktree(&f, Some(URL));

        let outcome = f
            .app
            .merge_pr(ID, PrMergeMethod::Merge)
            .unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(outcome, MergePrOutcome::Pending);
        assert_eq!(f.gh.merge_calls(), vec![format!("pr merge {URL} --merge")]);
        assert_kept(&f, &state);
    }

    #[test]
    fn merge_pr_keeps_session_when_recheck_fails() {
        let f = fixture();
        let state = completed_with_worktree(&f, Some(URL));
        // Merge succeeds, then `gh pr view` starts failing.
        f.gh.set("view_after.out", "not json");

        let outcome = f.app.merge_pr(ID, PrMergeMethod::Squash);

        assert!(
            !matches!(outcome, Ok(MergePrOutcome::Cleaned)),
            "{outcome:?}"
        );
        assert_kept(&f, &state);
    }

    #[test]
    fn merge_pr_keeps_session_when_workspace_cleanup_fails() {
        let f = fixture();
        let mut state = completed_with_worktree(&f, Some(URL));
        // Point cleanup at a non-git directory so `git worktree remove` fails.
        let not_git = f.tmp.path().join("not-git");
        std::fs::create_dir_all(&not_git).unwrap_or_else(|e| panic!("{e}"));
        state.base_dir = not_git;
        f.manager.save(&state).unwrap_or_else(|e| panic!("{e}"));
        f.gh.set("view_after.out", &view_json("MERGED"));

        let result = f.app.merge_pr(ID, PrMergeMethod::Squash);

        assert!(result.is_err(), "{result:?}");
        assert!(f.manager.load(ID).is_ok(), "session record must remain");
    }

    #[test]
    fn merge_pr_failure_keeps_session_and_workspace() {
        let f = fixture();
        let state = completed_with_worktree(&f, Some(URL));
        f.gh.set("merge.exit", "1");
        f.gh.set("view_after.out", &view_json("MERGED"));

        let result = f.app.merge_pr(ID, PrMergeMethod::Squash);

        assert!(matches!(result, Err(CruiseError::Other(_))), "{result:?}");
        assert_kept(&f, &state);
    }

    #[test]
    fn merge_pr_only_touches_target_session() {
        let f = fixture();
        completed_with_worktree(&f, Some(URL));
        let mut other = SessionState::new(
            "20261009000001".to_string(),
            f.tmp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            "other".to_string(),
        );
        other.phase = SessionPhase::Completed;
        other.pr_url = Some("https://github.com/owner/repo/pull/10".to_string());
        f.manager.create(&other).unwrap_or_else(|e| panic!("{e}"));
        f.gh.set("view_after.out", &view_json("MERGED"));

        f.app
            .merge_pr(ID, PrMergeMethod::Squash)
            .unwrap_or_else(|e| panic!("{e}"));

        assert!(f.manager.load(&other.id).is_ok(), "other session untouched");
        assert!(!f.gh.log().contains("pull/10"), "{}", f.gh.log());
    }
}
