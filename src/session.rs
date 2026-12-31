use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{CruiseError, Result};
use crate::session_config::{
    SessionConfigRef, serialize_resolved_config, snapshot_path, write_snapshot_atomically,
};

/// Name of the variable that holds the plan file path in the variable store.
pub const PLAN_VAR: &str = "plan";

/// Phase of a session's lifecycle.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub enum SessionPhase {
    /// User saved the prompt as a draft; planning has not yet been started.
    Draft,
    /// Plan generation is blocked waiting for an SDK `ask_user` answer.
    AwaitingInput,
    /// Plan has been generated but not yet approved by the user.
    AwaitingApproval,
    Planned,
    Running,
    Completed,
    Failed(String),
    /// Workflow succeeded, but publishing the pull request failed.
    PrFailed(String),
    /// Process was interrupted (Ctrl+C or panic) mid-execution; can be resumed.
    Suspended,
}

impl SessionPhase {
    #[must_use]
    pub fn label(&self) -> &str {
        match self {
            Self::Draft => "Draft",
            Self::AwaitingInput => "Awaiting Input",
            Self::AwaitingApproval => "Awaiting Approval",
            Self::Planned => "Planned",
            Self::Running => "Running",
            Self::Completed => "Completed",
            Self::Failed(_) => "Failed",
            Self::PrFailed(_) => "PR Failed",
            Self::Suspended => "Suspended",
        }
    }

    /// Whether this phase allows (re-)execution.
    #[must_use]
    pub fn is_runnable(&self) -> bool {
        matches!(
            self,
            Self::Planned | Self::Running | Self::Failed(_) | Self::Suspended
        )
    }
}

pub(crate) fn phase_for_run_error(error: &CruiseError) -> SessionPhase {
    match error {
        CruiseError::PrPublicationFailed(message) => SessionPhase::PrFailed(message.clone()),
        _ => SessionPhase::Failed(error.to_string()),
    }
}

/// Why a completed worktree session intentionally has no pull request.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PrSkippedReason {
    Disabled,
    NoCommits,
}

/// Where a session should execute its workflow.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
pub enum WorkspaceMode {
    #[default]
    Worktree,
    CurrentBranch,
}

/// The workflow whose checkpoint and current step are active.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
pub enum SessionExecutionStage {
    #[default]
    Main,
    AfterPr,
}

/// Commit identity recorded before invoking Git's squash commit.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct LocalMergeIntent {
    pub base_parent: String,
    pub source_commit: String,
    pub squash_tree: String,
    #[serde(default)]
    pub token: String,
}

/// Identity of a manager-owned task attempt. All fields participate in ownership checks.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct ManagedChildOwner {
    pub goal_id: String,
    pub task_id: String,
    pub attempt: u32,
    pub revision: u64,
    pub base_sha: String,
}

/// Persisted state for a single session.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "session state mirrors persisted workflow flags"
)]
pub struct SessionState {
    /// Session ID (format: `YYYYMMDDHHmmssNNN`, NNN = milliseconds).
    pub id: String,
    /// Present only for children controlled by an approved Manager goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_child: Option<ManagedChildOwner>,
    /// Path to the original repository (base directory).
    pub base_dir: PathBuf,
    /// Current phase of the session.
    pub phase: SessionPhase,
    /// The single durable reference used to load this session's workflow.
    pub config: SessionConfigRef,
    /// User input that initiated the session.
    pub input: String,
    /// Generated session title shown in session lists when available.
    #[serde(default)]
    pub title: Option<String>,
    /// The step currently executing (set during run phase).
    pub current_step: Option<String>,
    /// ISO 8601 creation time.
    pub created_at: String,
    /// ISO 8601 completion time (set when Completed or Failed).
    pub completed_at: Option<String>,
    /// Path to the git worktree (set during run phase).
    pub worktree_path: Option<PathBuf>,
    /// Worktree branch name (set during run phase).
    pub worktree_branch: Option<String>,
    /// Attached base branch when the session worktree was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_branch: Option<String>,
    /// Durable description of the squash commit expected before cleanup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_merge_intent: Option<LocalMergeIntent>,
    /// Persisted squash commit, allowing cleanup to be retried safely.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_merge_commit: Option<String>,
    /// Source commit included in the local squash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_merge_source_commit: Option<String>,
    /// Base branch used when the worktree was created.
    #[serde(default)]
    pub worktree_base_branch: Option<String>,
    /// Exact ref selected as the worktree creation start point, when configured.
    #[serde(default)]
    pub worktree_base_ref: Option<String>,
    /// Where this session should run.
    #[serde(default)]
    pub workspace_mode: WorkspaceMode,
    /// Branch captured for current-branch mode.
    #[serde(default)]
    pub target_branch: Option<String>,
    /// Whether a fresh current-branch run may start from a dirty working tree.
    #[serde(default)]
    pub allow_dirty_working_tree: bool,
    /// PR URL created after workflow completion.
    #[serde(default)]
    pub pr_url: Option<String>,
    /// The reference a `MicroVM` run's results were imported as, for example
    /// `refs/microvm/<session>/<launch>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvm_imported_ref: Option<String>,
    /// The last run's steps worked in a microVM. Its checkpoint describes that
    /// VM, so no later run may continue from it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub microvm_run: bool,
    /// Manifest of workspace evidence copied into the session record on completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_manifest: Option<PathBuf>,
    /// Deliberate reason a completed worktree session has no PR.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_skipped_reason: Option<PrSkippedReason>,
    /// Workflow variables captured before pull-request publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_workflow_vars: Option<crate::variable::VariableStore>,
    /// Forge (GitHub/GitLab) resolved when the session was created.
    #[serde(default)]
    pub forge: Option<crate::forge::ForgeKind>,
    /// ISO 8601 last-updated time (auto-set on every save).
    #[serde(default)]
    pub updated_at: Option<String>,
    /// True when the session is waiting for user input (option step).
    #[serde(default)]
    pub awaiting_input: bool,
    /// Persisted planning `ask_user` question while waiting for an answer.
    #[serde(default)]
    pub pending_ask_question: Option<String>,
    /// Backend conversation identifier used to resume plan/fix/ask turns.
    #[serde(default)]
    pub plan_conversation_id: Option<String>,
    /// Configuration/backend identity that produced `plan_conversation_id`.
    #[serde(default)]
    pub plan_conversation_key: Option<String>,
    /// Backend that owns the retained conversation. Missing requires safe legacy inference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_conversation_backend: Option<String>,
    /// Absolute jcode source-home path for cleaning the saved conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_conversation_home: Option<PathBuf>,
    /// Durable background-planning failure detail, if plan generation failed before approval.
    #[serde(default)]
    pub plan_error: Option<String>,
    /// Steps selected by the user to be skipped before execution.
    #[serde(default)]
    pub skipped_steps: Vec<String>,
    /// Explicit workflow flag values chosen by the user.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub flags: std::collections::BTreeMap<String, bool>,
    /// PID of the process that is (or was) executing this session's workflow.
    #[serde(default)]
    pub runner_pid: Option<u32>,
    /// Unix epoch seconds of when the runner process started (PID reuse guard).
    #[serde(default)]
    pub runner_started_at: Option<u64>,
    /// GitHub repository (`owner/repo`) backing this session. When set, the
    /// session has no permanent local checkout: `base_dir` points at a
    /// temporary clone under `<data_dir>/clones/{id}/` that is re-created for
    /// execution and removed after the PR is created.
    #[serde(default)]
    pub repo: Option<String>,
    /// `WebUI` or CLI override for `cleanup_after_pr`. When `Some`, takes
    /// precedence over the workflow config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_after_pr_override: Option<bool>,
    /// Absolute paths of image files attached to the planning input. Kept
    /// separate from `input` so PR titles, branch names, and history records
    /// stay clean; the augmented prompt is rebuilt on demand for the LLM.
    #[serde(default)]
    pub attachments: Vec<PathBuf>,
    /// Display copy indicating a persisted execution graph. A matching checkpoint
    /// remains authoritative even if saving this flag was interrupted.
    #[serde(default)]
    pub has_dag: bool,
    /// Distinguishes the main workflow from the post-PR workflow on resume.
    #[serde(default)]
    pub execution_stage: SessionExecutionStage,
    /// Identifies an explicitly requested execution, independently of display state.
    #[serde(default)]
    pub execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) quint_run: Option<crate::quint_workflow::Run>,
    /// True when `current_step` should be resolved as a graph node id rather
    /// than a legacy step name. New fixed-topology checkpoints use the
    /// compiled step name as the stable node id; older expanded graphs may use
    /// generated ids such as `"n0007"`. Always `false` for sessions created
    /// before graph support was added.
    #[serde(default)]
    pub current_step_is_node_id: bool,
    /// URL of the GitHub issue created by a "Publish as Issue" attempt that
    /// failed after the issue was created (e.g. the follow-up `@cruise run`
    /// comment failed). Set so a retry reuses the existing issue instead of
    /// creating a duplicate.
    #[serde(default)]
    pub published_issue_url: Option<String>,
    /// Whether this session was created by `cruise exec`.
    #[serde(default)]
    pub exec: bool,
    /// Created or run with `--trust-workspace`: the directory trust gate does
    /// not apply to this session, including when it is resumed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub trust_workspace: bool,
    /// Explicit graph retry budget supplied when starting an exec session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_max_retries: Option<usize>,
    /// True when the session's input was written verbatim to plan.md
    /// (`--skip-planning` / input-as-plan). `input` is then stored empty.
    #[serde(default)]
    pub input_as_plan: bool,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub auto_requeue_count: u32,
    /// Existing GitHub pull request targeted by this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_target: Option<crate::pr_review_fix::PrTarget>,
    /// GitHub issue from which this session was created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue_number: Option<u64>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if callbacks receive a field reference"
)]
fn is_zero(value: &u32) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionStateFingerprint([u8; 32]);

impl SessionStateFingerprint {
    pub(crate) fn from_bytes(bytes: &[u8]) -> Self {
        Self(crate::file_tracker::sha256_digest(bytes))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionFileContents {
    Missing,
    Parsed {
        state: Box<SessionState>,
        fingerprint: SessionStateFingerprint,
    },
    Invalid {
        fingerprint: SessionStateFingerprint,
        error: String,
    },
}

impl SessionFileContents {
    #[must_use]
    pub fn fingerprint(&self) -> Option<SessionStateFingerprint> {
        match self {
            Self::Missing => None,
            Self::Parsed { fingerprint, .. } | Self::Invalid { fingerprint, .. } => {
                Some(*fingerprint)
            }
        }
    }
}

impl SessionState {
    pub(crate) fn run_variables(
        &self,
        sessions_dir: &std::path::Path,
    ) -> crate::error::Result<crate::variable::VariableStore> {
        let after_pr = self.execution_stage == SessionExecutionStage::AfterPr;
        let mut vars = if after_pr {
            self.pr_workflow_vars.clone().unwrap_or_else(|| {
                crate::variable::VariableStore::new(self.template_input(sessions_dir))
            })
        } else {
            crate::variable::VariableStore::new(self.template_input(sessions_dir))
        };
        if after_pr {
            let url = self.pr_url.as_ref().ok_or_else(|| {
                crate::error::CruiseError::Other(
                    "Cannot resume after-PR steps without a PR URL".into(),
                )
            })?;
            vars.set_named_value("pr.url", url.clone());
            if let Some(number) = url
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
            {
                vars.set_named_value("pr.number", number.to_string());
            }
        }
        Ok(vars)
    }
    #[must_use]
    pub fn new(id: String, base_dir: PathBuf, config: SessionConfigRef, input: String) -> Self {
        Self {
            id,
            managed_child: None,
            microvm_imported_ref: None,
            microvm_run: false,
            base_dir,
            phase: SessionPhase::AwaitingApproval,
            config,
            input,
            title: None,
            current_step: None,
            created_at: current_iso8601(),
            completed_at: None,
            worktree_path: None,
            worktree_branch: None,
            forked_from_branch: None,
            local_merge_intent: None,
            local_merge_commit: None,
            local_merge_source_commit: None,
            worktree_base_branch: None,
            worktree_base_ref: None,
            workspace_mode: WorkspaceMode::Worktree,
            target_branch: None,
            allow_dirty_working_tree: false,
            pr_url: None,
            evidence_manifest: None,
            pr_skipped_reason: None,
            pr_workflow_vars: None,
            forge: None,
            updated_at: None,
            awaiting_input: false,
            pending_ask_question: None,
            plan_conversation_id: None,
            plan_conversation_key: None,
            plan_conversation_backend: None,
            plan_conversation_home: None,
            plan_error: None,
            skipped_steps: vec![],
            flags: std::collections::BTreeMap::new(),
            runner_pid: None,
            runner_started_at: None,
            repo: None,
            cleanup_after_pr_override: None,
            attachments: vec![],
            has_dag: false,
            execution_stage: SessionExecutionStage::Main,
            execution_id: Some(uuid::Uuid::new_v4().to_string()),
            quint_run: None,
            current_step_is_node_id: false,
            published_issue_url: None,
            exec: false,
            trust_workspace: false,
            exec_max_retries: None,
            input_as_plan: false,
            auto_requeue_count: 0,
            pr_target: None,
            issue_number: None,
        }
    }

    pub(crate) fn exec_retry_budget(&self, resume_override: Option<usize>) -> Option<usize> {
        resume_override.or(if self.exec {
            self.exec_max_retries
        } else {
            None
        })
    }

    /// Clear `input` and set `input_as_plan`.
    pub fn mark_input_as_plan(&mut self) {
        self.input.clear();
        self.input_as_plan = true;
    }

    /// Value bound to `{input}`.
    #[must_use]
    pub fn template_input(&self, sessions_dir: &Path) -> String {
        if self.input_as_plan
            && let Ok(plan) = std::fs::read_to_string(self.plan_path(sessions_dir))
            && !plan.trim().is_empty()
        {
            return plan;
        }
        self.input_with_attachments()
    }

    /// Directory whose `.cruise/default.yaml` applies to this session, if any.
    ///
    /// Repository sessions have no project layer: their clone is recreated at
    /// run time, so a project file could differ between plan and run.
    #[must_use]
    pub fn workflow_defaults_dir(&self) -> Option<&Path> {
        self.repo.is_none().then_some(self.base_dir.as_path())
    }

    /// Input, else title, for labels and fallbacks.
    #[must_use]
    pub fn input_or_title(&self) -> &str {
        if !self.input.trim().is_empty() {
            return &self.input;
        }
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.input)
    }

    #[must_use]
    pub fn worktree_branch_source(&self) -> String {
        self.issue_number.map_or_else(
            || self.input_or_title().to_string(),
            |n| format!("issue-{n}"),
        )
    }

    /// Return the planning input with attached image paths appended (or the
    /// raw input unchanged when no attachments are set). This is what the
    /// LLM sees as `{input}` — `self.input` stays the unaugmented user text.
    #[must_use]
    pub fn input_with_attachments(&self) -> String {
        crate::attachments::format_input_with_attachments(&self.input, &self.attachments)
    }

    /// Absolute path to the plan file for this session.
    #[must_use]
    pub fn plan_path(&self, sessions_dir: &Path) -> PathBuf {
        sessions_dir.join(&self.id).join("plan.md")
    }

    /// Absolute path to this session's prompt artifact directory.
    #[must_use]
    pub fn artifacts_path(&self, sessions_dir: &Path) -> PathBuf {
        sessions_dir
            .join(&self.id)
            .join(crate::artifacts::ARTIFACTS_DIR)
    }

    #[must_use]
    pub fn title_or_input(&self) -> &str {
        self.title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .unwrap_or(&self.input)
    }

    /// Approve the session, transitioning from `AwaitingApproval` to Planned.
    ///
    /// # Panics
    ///
    /// Panics if the session is not in `AwaitingApproval` phase.
    pub fn approve(&mut self) {
        assert!(
            matches!(self.phase, SessionPhase::AwaitingApproval),
            "approve() called on session in '{}' phase",
            self.phase.label()
        );
        self.plan_error = None;
        self.awaiting_input = false;
        self.pending_ask_question = None;
        self.phase = SessionPhase::Planned;
    }

    /// Construct a new session that is still being edited by the user.
    #[must_use]
    pub fn new_draft(
        id: String,
        base_dir: PathBuf,
        config: SessionConfigRef,
        input: String,
    ) -> Self {
        let mut state = Self::new(id, base_dir, config, input);
        state.phase = SessionPhase::Draft;
        state
    }

    /// Guarded transition for using current input (or image attachments) as a
    /// plan. This deliberately does not call `approve`, which is only valid
    /// for an existing plan.
    ///
    /// # Errors
    ///
    /// Returns an error if the session is not in an editable phase, or if it
    /// has neither non-empty input nor image attachments.
    pub fn use_input_as_plan(&mut self) -> Result<()> {
        if !matches!(
            self.phase,
            SessionPhase::Draft | SessionPhase::AwaitingInput
        ) {
            return Err(CruiseError::Other(format!(
                "input-as-plan is unavailable in '{}' phase",
                self.phase.label()
            )));
        }
        if self.input.trim().is_empty() && self.attachments.is_empty() {
            return Err(CruiseError::Other(
                "input-as-plan requires non-empty input or an image attachment".to_string(),
            ));
        }
        self.phase = SessionPhase::Planned;
        self.awaiting_input = false;
        self.pending_ask_question = None;
        if let Some(session_id) = self.plan_conversation_id.as_deref() {
            crate::backend::conversation::cleanup(
                self.plan_conversation_backend.as_deref(),
                session_id,
                self.plan_conversation_home.as_deref(),
                self.worktree_path.as_deref().or(Some(&self.base_dir)),
            )?;
        }
        self.plan_conversation_id = None;
        self.plan_conversation_key = None;
        self.plan_conversation_backend = None;
        self.plan_conversation_home = None;
        self.plan_error = None;
        self.mark_input_as_plan();
        Ok(())
    }

    /// Clear persisted prompt state after a valid response or reset.
    pub fn clear_pending_input(&mut self) {
        self.awaiting_input = false;
        self.pending_ask_question = None;
    }

    #[must_use]
    pub fn has_usable_plan(&self, sessions_dir: &Path) -> bool {
        crate::metadata::plan_markdown_available(&self.plan_path(sessions_dir))
    }

    /// Resets this session back to `Planned` state so it can be re-executed.
    pub fn reset_to_planned(&mut self) {
        self.auto_requeue_count = 0;
        self.phase = SessionPhase::Planned;
        self.current_step = None;
        self.completed_at = None;
        self.pr_url = None;
        self.plan_error = None;
        self.awaiting_input = false;
        self.pending_ask_question = None;
        self.runner_pid = None;
        self.runner_started_at = None;
        self.has_dag = false;
        self.execution_stage = SessionExecutionStage::Main;
        self.execution_id = Some(uuid::Uuid::new_v4().to_string());
        self.quint_run = None;
        self.current_step_is_node_id = false;
    }

    /// Returns a `WorktreeContext` if the session has a valid, existing worktree.
    #[must_use]
    pub fn worktree_context(&self) -> Option<crate::worktree::WorktreeContext> {
        let path = self.worktree_path.as_ref()?;
        let branch = self.worktree_branch.as_ref()?;
        if !path.exists() {
            return None;
        }
        Some(crate::worktree::WorktreeContext {
            path: path.clone(),
            branch: branch.clone(),
            original_dir: self.base_dir.clone(),
            owns_branch: self.pr_target.is_none(),
        })
    }

    /// Record the current process as the runner for this session.
    ///
    /// Sets `runner_pid` from `std::process::id()` and `runner_started_at`
    /// from `sysinfo`.
    pub fn set_runner_to_current_process(&mut self) {
        self.set_runner_to_process(std::process::id());
    }

    /// Record the process with `pid` as the runner for this session.
    ///
    /// Captures its start time when available to protect against PID reuse.
    pub fn set_runner_to_process(&mut self, pid: u32) {
        self.runner_pid = Some(pid);
        let sys_pid = sysinfo::Pid::from_u32(pid);
        self.runner_started_at = sysinfo::System::new().ok().and_then(|mut system| {
            system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[sys_pid]), true);
            system.process(sys_pid).map(sysinfo::Process::start_time)
        });
    }

    /// Clear runner tracking fields (called when the session transitions away from Running).
    pub fn clear_runner(&mut self) {
        self.runner_pid = None;
        self.runner_started_at = None;
    }

    /// Returns `true` if the recorded runner process is still alive with the
    /// same start time (PID reuse guard).
    #[must_use]
    pub fn is_runner_alive(&self) -> bool {
        let (Some(pid), Some(ts)) = (self.runner_pid, self.runner_started_at) else {
            return false;
        };
        crate::daemon::instance::process_start_time(pid) == Some(ts)
    }
    /// Returns the PID of a live runner owned by another process.
    #[must_use]
    pub fn live_foreign_runner_pid(&self) -> Option<u32> {
        let pid = self.runner_pid?;
        (pid != std::process::id() && self.is_runner_alive()).then_some(pid)
    }
}

/// Why a state file could not be loaded, with the underlying error.
pub(crate) enum StateReadError {
    InvalidId(CruiseError),
    Io(std::io::Error),
    Parse(serde_json::Error),
}

impl StateReadError {
    pub(crate) fn into_error(self, id: &str) -> CruiseError {
        match self {
            Self::InvalidId(error) => error,
            Self::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                CruiseError::SessionNotFound(id.to_owned())
            }
            Self::Io(error) => {
                CruiseError::SessionError(format!("failed to load session {id}: {error}"))
            }
            Self::Parse(error) => {
                CruiseError::SessionError(format!("failed to parse session {id}: {error}"))
            }
        }
    }
}

/// Manages sessions stored under `<base>/sessions/`.
#[derive(Clone)]
pub struct SessionManager {
    base: PathBuf,
}

// Build the proof outside the visible session namespace. A crash at any point
// before publication leaves no ambiguous markerless session directory.
fn publish_managed_reservation(
    sessions: &std::path::Path,
    destination: &std::path::Path,
    owner: &ManagedChildOwner,
) -> std::io::Result<()> {
    use std::io::Write;
    let staging_root = sessions
        .parent()
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing sessions parent")
        })?
        .join("manager-reservation-staging");
    std::fs::create_dir_all(&staging_root)?;
    let staging = staging_root.join(uuid::Uuid::new_v4().to_string());
    std::fs::create_dir(&staging)?;
    let result = (|| {
        let bytes = serde_json::to_vec(owner).map_err(std::io::Error::other)?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staging.join("manager-owner.json"))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Windows may reject moving a directory while a file inside it is open.
        drop(file);
        sync_reservation_directory(&staging)?;
        rename_reservation_noreplace(&staging, destination)?;
        sync_reservation_directory(sessions)?;
        Ok(())
    })();
    // Only our randomly named staging directory is removed, never destination.
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result
}

#[cfg(unix)]
fn sync_reservation_directory(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

// As with update transactions, Windows has no portable directory fsync.
// The marker itself is flushed and publication requests write-through below.
#[cfg(not(unix))]
fn sync_reservation_directory(_path: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_reservation_noreplace(
    from: &std::path::Path,
    to: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid staging path")
    })?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid session path")
    })?;
    // Both calls guarantee that an existing destination, including an empty
    // foreign directory, is never replaced.
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if result == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_reservation_noreplace(
    from: &std::path::Path,
    to: &std::path::Path,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

    let wide_path = |path: &std::path::Path| -> std::io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid reservation path",
            ));
        }
        wide.push(0);
        Ok(wide)
    };
    let from = wide_path(from)?;
    let to = wide_path(to)?;
    // Without MOVEFILE_REPLACE_EXISTING the destination must not exist.
    let result = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn rename_reservation_noreplace(
    _from: &std::path::Path,
    _to: &std::path::Path,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "exclusive Manager reservation publication is unsupported on this platform",
    ))
}

impl SessionManager {
    #[must_use]
    pub fn new(base: PathBuf) -> Self {
        Self { base }
    }

    /// Get the sessions directory.
    #[must_use]
    pub fn sessions_dir(&self) -> PathBuf {
        self.base.join("sessions")
    }

    /// Get the worktrees directory.
    #[must_use]
    pub fn worktrees_dir(&self) -> PathBuf {
        self.base.join("worktrees")
    }

    /// Get the directory holding temporary clones for repo-backed sessions.
    #[must_use]
    pub fn clones_dir(&self) -> PathBuf {
        self.base.join("clones")
    }

    /// Get the run log path for a session.
    #[must_use]
    pub fn run_log_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir().join(session_id).join("run.log")
    }

    /// Path to the authoritative graph checkpoint, retaining the legacy filename.
    ///
    /// See [`crate::graph::persistence::save_graph`] and
    /// [`crate::graph::persistence::load_graph`]. Saved before the first step.
    /// Missing or invalid checkpoints must not silently reset resume counters.
    #[must_use]
    pub fn dag_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir()
            .join(session_id)
            .join(crate::dag::DAG_FILE_NAME)
    }

    /// Path to the independent after-PR graph checkpoint.
    #[must_use]
    pub fn after_pr_dag_path(&self, session_id: &str) -> PathBuf {
        self.sessions_dir()
            .join(session_id)
            .join("after-pr-dag.json")
    }

    /// Generate a new unique session ID from current UTC time.
    #[must_use]
    pub fn new_session_id() -> String {
        current_timestamp_id()
    }

    /// Create a new session directory and persist the state.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be created or the state cannot be written.
    pub fn create(&self, state: &SessionState) -> Result<()> {
        validate_session_id(&state.id)?;
        let session_dir = self.sessions_dir().join(&state.id);
        if session_dir.join("manager-owner.json").exists() {
            return Err(CruiseError::Other(format!(
                "session {} is reserved by a Manager goal",
                state.id
            )));
        }
        std::fs::create_dir_all(&session_dir)?;
        self.save(state)?;
        Ok(())
    }

    /// Create a session and, when required, persist its resolved config before
    /// publishing the state file.
    ///
    /// # Errors
    ///
    /// Returns an error without leaving a newly created session directory when
    /// snapshot serialization or either write fails.
    pub fn create_with_config(
        &self,
        state: &SessionState,
        config: &crate::config::WorkflowConfig,
    ) -> Result<()> {
        validate_session_id(&state.id)?;
        let session_dir = self.sessions_dir().join(&state.id);
        if session_dir.join("manager-owner.json").exists() {
            return Err(CruiseError::Other(format!(
                "session {} is reserved by a Manager goal",
                state.id
            )));
        }
        std::fs::create_dir_all(&session_dir)?;
        let result = (|| {
            if state.config.is_snapshot() {
                let yaml = serialize_resolved_config(config)?;
                write_snapshot_atomically(
                    &snapshot_path(&self.sessions_dir(), &state.id),
                    yaml.as_bytes(),
                )
                .map_err(|error| {
                    CruiseError::Other(format!("failed to save session config snapshot: {error}"))
                })?;
            }
            self.save(state)
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&session_dir);
        }
        result
    }

    /// Publish a reserved Manager attempt only after its plan and snapshot exist.
    /// An existing directory is recoverable only with the exact same owner marker.
    pub(crate) fn create_managed_child(
        &self,
        state: &SessionState,
        config: &crate::config::WorkflowConfig,
        plan: &str,
        prepare_inputs: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<SessionState> {
        validate_session_id(&state.id)?;
        let owner = state
            .managed_child
            .as_ref()
            .ok_or_else(|| CruiseError::Other("managed child requires an owner".into()))?;
        if !state.config.is_snapshot() || plan.trim().is_empty() {
            return Err(CruiseError::Other(
                "managed child requires a workflow snapshot and plan".into(),
            ));
        }
        if config.create_pr
            || config.cleanup_after_pr
            || config.force_exec
            || !config.after_pr.is_empty()
            || state.workspace_mode != WorkspaceMode::Worktree
            || state.repo.is_some()
            || state.pr_target.is_some()
            || state.exec
            || !state.flags.is_empty()
            || !state.skipped_steps.is_empty()
        {
            return Err(CruiseError::Other(
                "unsafe managed child execution settings".into(),
            ));
        }
        let sessions = self.sessions_dir();
        std::fs::create_dir_all(&sessions)?;
        let dir = sessions.join(&state.id);
        let marker = dir.join("manager-owner.json");
        match publish_managed_reservation(&sessions, &dir, owner) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let saved: ManagedChildOwner =
                    serde_json::from_slice(&std::fs::read(&marker).map_err(|_| {
                        CruiseError::Other(format!(
                            "session {} reservation has no valid owner marker",
                            state.id
                        ))
                    })?)?;
                if saved != *owner {
                    return Err(CruiseError::Other(format!(
                        "session {} belongs to another owner",
                        state.id
                    )));
                }
                if dir.join("state.json").exists() {
                    let existing = self.load_saved(&state.id, "publishing a Manager child")?;
                    if existing.managed_child.as_ref() != Some(owner) {
                        return Err(CruiseError::Other(format!(
                            "session {} owner mismatch",
                            state.id
                        )));
                    }
                    return Ok(existing);
                }
            }
            Err(error) => return Err(error.into()),
        }
        let yaml = serialize_resolved_config(config)?;
        write_snapshot_atomically(&snapshot_path(&sessions, &state.id), yaml.as_bytes())?;
        write_snapshot_atomically(&state.plan_path(&sessions), plan.as_bytes())?;
        prepare_inputs(&dir)?;
        self.save(state)?;
        Ok(state.clone())
    }

    /// Load a session by ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the session file does not exist or cannot be parsed.
    pub fn load(&self, id: &str) -> Result<SessionState> {
        let (state, _) = self.load_with_fingerprint(id)?;
        Ok(state)
    }

    /// Persist a session state to disk.
    ///
    /// Automatically sets `updated_at` to the current UTC time before writing.
    ///
    /// # Errors
    ///
    /// Returns an error if the state cannot be serialized or written to disk.
    pub fn save(&self, state: &SessionState) -> Result<()> {
        let mut state = state.clone();
        state.updated_at = Some(current_iso8601());
        self.save_with_fingerprint(&state)?;
        Ok(())
    }

    /// Persist a config change and its state as one ordered update.
    ///
    /// The previous snapshot is restored when state persistence fails. Normal
    /// progress saves must continue to use [`Self::save`] and therefore do not
    /// rewrite snapshots.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot or state cannot be serialized, written,
    /// or atomically replaced.
    pub fn save_config(
        &self,
        state: &SessionState,
        config: &crate::config::WorkflowConfig,
    ) -> Result<()> {
        let path = snapshot_path(&self.sessions_dir(), &state.id);
        let previous = std::fs::read(&path).ok();
        let result = if state.config.is_snapshot() {
            let yaml = serialize_resolved_config(config)?;
            write_snapshot_atomically(&path, yaml.as_bytes()).map_err(|error| {
                CruiseError::Other(format!("failed to save session config snapshot: {error}"))
            })?;
            self.save(state)
        } else {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(CruiseError::Other(format!(
                        "failed to remove obsolete session config snapshot {}: {error}",
                        path.display()
                    )));
                }
            }
            self.save(state)
        };
        if let Err(error) = result {
            match previous {
                Some(bytes) => {
                    let _ = write_snapshot_atomically(&path, &bytes);
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                }
            }
            return Err(error);
        }
        Ok(())
    }

    /// Return the path to a session's persisted state file.
    #[must_use]
    pub fn state_path(&self, id: &str) -> PathBuf {
        self.sessions_dir().join(id).join("state.json")
    }

    /// Load a session and return the fingerprint of its state file.
    ///
    /// # Errors
    ///
    /// Returns an error if the session ID is invalid, the state file cannot be read,
    /// or the state file cannot be parsed.
    pub fn load_with_fingerprint(
        &self,
        id: &str,
    ) -> Result<(SessionState, SessionStateFingerprint)> {
        self.read_state(id).map_err(|error| error.into_error(id))
    }

    pub(crate) fn read_state(
        &self,
        id: &str,
    ) -> std::result::Result<(SessionState, SessionStateFingerprint), StateReadError> {
        validate_session_id(id).map_err(StateReadError::InvalidId)?;
        let bytes = std::fs::read(self.state_path(id)).map_err(StateReadError::Io)?;
        let fingerprint = SessionStateFingerprint::from_bytes(&bytes);
        let state = serde_json::from_slice(&bytes).map_err(StateReadError::Parse)?;
        Ok((state, fingerprint))
    }

    /// Inspect the raw state file for a session without deserializing it fully.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but cannot be read.
    pub fn inspect_state_file(&self, id: &str) -> Result<SessionFileContents> {
        let path = self.state_path(id);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(SessionFileContents::Missing);
            }
            Err(e) => {
                return Err(CruiseError::SessionError(format!(
                    "failed to inspect session {id}: {e}"
                )));
            }
        };
        let fingerprint = SessionStateFingerprint::from_bytes(&bytes);
        match serde_json::from_slice(&bytes) {
            Ok(state) => Ok(SessionFileContents::Parsed {
                state: Box::new(state),
                fingerprint,
            }),
            Err(e) => Ok(SessionFileContents::Invalid {
                fingerprint,
                error: e.to_string(),
            }),
        }
    }

    pub(crate) fn save_with_fingerprint(
        &self,
        state: &SessionState,
    ) -> Result<SessionStateFingerprint> {
        let path = self.state_path(&state.id);
        if !state.has_dag
            && state.execution_id.is_some()
            && path.is_file()
            && self.load(&state.id)?.execution_id != state.execution_id
        {
            for (checkpoint, prefix) in [
                (self.dag_path(&state.id), "dag"),
                (self.after_pr_dag_path(&state.id), "after-pr-dag"),
            ] {
                if checkpoint.exists() {
                    let archive = checkpoint.with_file_name(format!(
                        "{prefix}.previous.{}.json",
                        Uuid::new_v4().simple()
                    ));
                    std::fs::rename(&checkpoint, archive)?;
                }
            }
        }
        let json = serde_json::to_vec_pretty(state)
            .map_err(|e| CruiseError::SessionError(format!("serialize error: {e}")))?;
        let fingerprint = SessionStateFingerprint::from_bytes(&json);
        let parent = path.parent().ok_or_else(|| {
            CruiseError::SessionError(format!("state path has no parent: {}", path.display()))
        })?;
        std::fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".state.{}.tmp", Uuid::new_v4().simple()));
        let write_result = std::fs::write(&tmp, json).and_then(|()| std::fs::rename(&tmp, &path));
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(CruiseError::SessionError(format!(
                "failed to atomically save {}: {error}",
                path.display()
            )));
        }
        Ok(fingerprint)
    }

    /// List all sessions sorted by ID ascending (oldest first).
    ///
    /// # Errors
    ///
    /// Returns an error if the sessions directory cannot be read.
    pub fn list(&self) -> Result<Vec<SessionState>> {
        let sessions_dir = self.sessions_dir();
        if !sessions_dir.exists() {
            return Ok(vec![]);
        }
        let mut sessions = Vec::new();
        for entry in std::fs::read_dir(&sessions_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            match self.load(&id) {
                Ok(state) => sessions.push(state),
                Err(e) => crate::status_eprintln!("warning: {e}"),
            }
        }
        sessions.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(sessions)
    }

    /// Return sessions in a runnable phase (pending execution), excluding exec
    /// sessions. Exec sessions can only be resumed by explicitly specifying ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the sessions directory cannot be read.
    pub fn pending(&self) -> Result<Vec<SessionState>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|s| s.phase.is_runnable() && !s.exec)
            .collect())
    }

    /// Return sessions in the Planned phase only.
    ///
    /// # Errors
    ///
    /// Returns an error if the sessions directory cannot be read.
    #[cfg(test)]
    pub fn planned(&self) -> Result<Vec<SessionState>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|s| s.phase == SessionPhase::Planned)
            .collect())
    }

    /// Return sessions eligible for `run --all`: Planned or Suspended,
    /// excluding exec sessions.
    ///
    /// # Errors
    ///
    /// Returns an error if the sessions directory cannot be read.
    pub fn run_all_candidates(&self) -> Result<Vec<SessionState>> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|s| {
                matches!(s.phase, SessionPhase::Planned | SessionPhase::Suspended)
                    && !s.exec
                    && s.managed_child.is_none()
            })
            .collect())
    }

    /// Return `run --all` candidates not already in `seen`.
    ///
    /// Filters [`run_all_candidates`] to exclude IDs already processed in the
    /// current batch, preserving the ID-ascending order from [`Self::list`].
    ///
    /// # Errors
    ///
    /// Returns an error if the sessions directory cannot be read.
    pub fn run_all_remaining(
        &self,
        seen: &std::collections::HashSet<String>,
    ) -> Result<Vec<SessionState>> {
        Ok(self
            .run_all_candidates()?
            .into_iter()
            .filter(|s| !seen.contains(&s.id))
            .collect())
    }

    /// Load the workflow config for a session.
    ///
    /// # Errors
    ///
    /// Returns an error if the config file cannot be read or parsed.
    pub fn load_config(&self, state: &SessionState) -> Result<crate::config::WorkflowConfig> {
        self.load_config_with_env(state, crate::config::ConfigEnv::Process)
    }

    /// Load a session workflow using the supplied override source.
    ///
    /// # Errors
    ///
    /// Returns an error if the config file cannot be read, parsed, or resolved.
    pub fn load_config_with_env(
        &self,
        state: &SessionState,
        env: crate::config::ConfigEnv<'_>,
    ) -> Result<crate::config::WorkflowConfig> {
        match &state.config {
            crate::session_config::SessionConfigRef::File { path } => {
                let defaults = crate::workflow_defaults::WorkflowDefaults::load(
                    state.workflow_defaults_dir(),
                )?;
                crate::workflow_call::resolve_path_with_env(path.clone(), &defaults, env).map_err(
                    |error| match error {
                        CruiseError::ConfigParseError(message) => CruiseError::ConfigParseError(
                            format!("failed to parse file config {}: {message}", path.display()),
                        ),
                        error => CruiseError::Other(format!(
                            "failed to load file config {}: {error}",
                            path.display()
                        )),
                    },
                )
            }
            reference => {
                let path = snapshot_path(&self.sessions_dir(), &state.id);
                let yaml = std::fs::read_to_string(&path).map_err(|error| {
                    CruiseError::Other(format!(
                        "failed to load {} at {}: {error}",
                        reference.kind_label(),
                        path.display()
                    ))
                })?;
                let mut config =
                    crate::config::WorkflowConfig::from_yaml(&yaml).map_err(|error| {
                        CruiseError::ConfigParseError(format!(
                            "failed to parse {} at {}: {error}",
                            reference.kind_label(),
                            path.display()
                        ))
                    })?;
                if matches!(
                    reference,
                    crate::session_config::SessionConfigRef::BuiltinSnapshot { .. }
                ) {
                    crate::session_config::bind_builtin_internal_commands(&mut config);
                }
                if matches!(env, crate::config::ConfigEnv::Snapshot(_)) {
                    config.apply_env_overrides_with(env)?;
                }
                Ok(config)
            }
        }
    }

    /// If `state` is in `Running` phase but the runner process is no longer
    /// alive, transition it to `Suspended` and persist the change.
    ///
    /// `in_memory_active` should be `true` when the current `WebUI` process
    /// itself is executing this session (via `AppState::is_session_active`).
    /// In that case the session is considered alive regardless of PID checks.
    ///
    /// Returns `true` if the phase was changed (stale detection → Suspended).
    pub fn reconcile_running_phase(
        &self,
        state: &mut SessionState,
        in_memory_active: bool,
    ) -> bool {
        if !matches!(state.phase, SessionPhase::Running) {
            return false;
        }
        // First layer: in-memory active takes priority over PID check.
        if in_memory_active {
            return false;
        }
        // Second layer: PID + start_time check via sysinfo.
        if state.is_runner_alive() {
            return false;
        }
        // Stale: transition to Suspended and persist.
        state.phase = SessionPhase::Suspended;
        // Manager reads a dead runner on its suspended child as an interruption.
        if state.managed_child.is_none() {
            state.clear_runner();
        }
        // Save automatically sets updated_at.
        let _ = self.save(state);
        true
    }

    /// Delete a session directory.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be removed.
    pub fn delete(&self, id: &str) -> Result<()> {
        validate_session_id(id)?;
        let session_dir = self.sessions_dir().join(id);
        if session_dir.exists() {
            if session_dir.join("manager-owner.json").exists()
                || self
                    .load(id)
                    .is_ok_and(|state| state.managed_child.is_some())
            {
                return Err(crate::error::CruiseError::Other(format!(
                    "session {id} is owned by a Manager goal"
                )));
            }
            if let Ok(state) = self.load(id)
                && let Some(conversation_id) = state.plan_conversation_id.as_deref()
            {
                crate::backend::conversation::cleanup(
                    state.plan_conversation_backend.as_deref(),
                    conversation_id,
                    state.plan_conversation_home.as_deref(),
                    state.worktree_path.as_deref().or(Some(&state.base_dir)),
                )?;
            }
            crate::backend::jcode::step_conversation::clear_session(&session_dir);
            std::fs::remove_dir_all(&session_dir)?;
        }
        Ok(())
    }

    /// Dispose of a durably completed exec while the caller owns its Run claim.
    pub(crate) fn dispose_completed_exec(&self, id: &str) {
        if self
            .load(id)
            .is_ok_and(|state| state.exec && state.phase == SessionPhase::Completed)
            && let Err(error) = self.delete(id)
        {
            eprintln!("warning: failed to remove exec session {id}: {error}");
        }
    }

    /// Remove sessions whose PR is closed or merged (checked via `gh`), along
    /// with terminal sessions that cannot have a PR.
    ///
    /// # Errors
    ///
    /// Returns an error if the session list cannot be read or a session cannot be deleted.
    pub fn cleanup_by_pr_status(&self) -> Result<CleanupReport> {
        self.cleanup_by_pr_status_skipping(&std::collections::HashSet::new())
    }

    /// Remove reclaimable sessions while preserving IDs owned by an active
    /// application operation. The skip set is evaluated in the same scan as
    /// deletion, so callers can hold matching runtime claims throughout.
    ///
    /// # Errors
    ///
    /// Returns an error if the session list cannot be read or a session cannot
    /// be deleted.
    pub fn cleanup_by_pr_status_skipping(
        &self,
        skipped: &std::collections::HashSet<String>,
    ) -> Result<CleanupReport> {
        let sessions = self.list()?;
        let mut report = CleanupReport::default();

        for session in sessions {
            if skipped.contains(&session.id) || session.managed_child.is_some() {
                report.skipped += 1;
                continue;
            }
            let plan_available = session.workspace_mode == WorkspaceMode::CurrentBranch
                && session.phase == SessionPhase::Planned
                && crate::metadata::plan_markdown_available(
                    &session.plan_path(&self.sessions_dir()),
                );
            if is_unreclaimable_no_pr_session(&session, plan_available) {
                if let Err(e) = self.cleanup_session_workspace(&session) {
                    crate::status_eprintln!(
                        "warning: failed to clean up session {}: {}",
                        session.id,
                        e
                    );
                    continue;
                }
                if let Err(e) = self.delete(&session.id) {
                    crate::status_eprintln!(
                        "warning: failed to remove session {}: {}",
                        session.id,
                        e
                    );
                    continue;
                }
                crate::status_eprintln!("Removed no-PR session {}.", session.id);
                report.deleted += 1;
                report.no_pr_deleted += 1;
                continue;
            }
            if !matches!(session.phase, SessionPhase::Completed) {
                continue;
            }
            let Some(ref pr_url) = session.pr_url else {
                continue;
            };
            let state = match fetch_pr_state(&session, pr_url) {
                Ok(state) => state,
                Err(message) => {
                    crate::status_eprintln!("warning: {message}");
                    report.skipped += 1;
                    continue;
                }
            };
            if state != "CLOSED" && state != "MERGED" {
                report.skipped += 1;
                continue;
            }
            if let Err(e) = self.cleanup_session_workspace(&session) {
                crate::status_eprintln!(
                    "warning: failed to clean up session {}: {}",
                    session.id,
                    e
                );
                report.skipped += 1;
                continue;
            }
            self.delete(&session.id)?;
            report.deleted += 1;
        }
        Ok(report)
    }

    fn cleanup_session_workspace(&self, session: &SessionState) -> Result<()> {
        if session.repo.is_some() {
            crate::repo_clone::cleanup_session_workspace(self, session)
        } else if let (Some(path), Some(branch)) =
            (&session.worktree_path, &session.worktree_branch)
        {
            // Do not require the worktree directory to exist here: a stale
            // session can still own a branch that needs to be removed.
            let ctx = crate::worktree::WorktreeContext {
                path: path.clone(),
                branch: branch.clone(),
                original_dir: session.base_dir.clone(),
                owns_branch: session.pr_target.is_none(),
            };
            crate::worktree::cleanup_worktree(&ctx)
        } else {
            Ok(())
        }
    }
}

pub(crate) fn validate_session_id(id: &str) -> Result<()> {
    let mut components = Path::new(id).components();
    if id.is_empty()
        || !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(CruiseError::SessionError(format!(
            "invalid session ID: {id:?}"
        )));
    }
    Ok(())
}

/// Returns whether a session has no PR path and can therefore be reclaimed
/// without consulting GitHub.
fn is_unreclaimable_no_pr_session(session: &SessionState, plan_available: bool) -> bool {
    if session.exec {
        return matches!(
            session.phase,
            SessionPhase::Completed | SessionPhase::PrFailed(_)
        );
    }
    let terminal = matches!(
        session.phase,
        SessionPhase::Completed | SessionPhase::Failed(_) | SessionPhase::PrFailed(_)
    );

    let legacy_current_branch =
        session.workspace_mode == WorkspaceMode::CurrentBranch && session.pr_url.is_none();
    if legacy_current_branch && terminal {
        return true;
    }

    legacy_current_branch
        && session.phase == SessionPhase::Planned
        && session.current_step.is_none()
        && !plan_available
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CleanupReport {
    pub deleted: usize,
    pub skipped: usize,
    pub no_pr_deleted: usize,
}
/// Generate a unique session ID from current UTC time plus a UUID suffix.
///
/// Format: `YYYYMMDDHHmmssNNN_<uuid>` where `YYYYMMDDHHmmssNNN` is the current
/// UTC timestamp with millisecond precision and `<uuid>` is a UUID v4 rendered
/// as 32 hexadecimal characters. The timestamp keeps IDs sortable; the UUID
/// eliminates the small collision risk from rapid creation or clock changes.
#[must_use]
pub fn current_timestamp_id() -> String {
    let dur = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let millis = dur.subsec_millis();
    let (year, month, day, h, m, s) = seconds_to_datetime(secs);
    let timestamp = format!("{year:04}{month:02}{day:02}{h:02}{m:02}{s:02}{millis:03}");
    format!("{timestamp}_{}", Uuid::new_v4().simple())
}

/// Format current UTC time as ISO 8601 (`YYYY-MM-DDTHH:MM:SSZ`).
#[must_use]
pub fn current_iso8601() -> String {
    iso8601_from_unix(
        SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
}

pub(crate) fn iso8601_from_unix(secs: u64) -> String {
    let (year, month, day, h, m, s) = seconds_to_datetime(secs);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

/// Appends timestamped log lines to `<sessions_dir>/<session_id>/run.log`.
#[derive(Clone)]
pub struct SessionLogger {
    path: std::path::PathBuf,
}
impl SessionLogger {
    #[must_use]
    pub fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    pub fn write(&self, line: &str) {
        use std::io::Write as _;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let ts = current_iso8601();
            let _ = writeln!(file, "[{ts}] {line}");
        }
    }
}

/// Parse an ISO 8601 string (`YYYY-MM-DDTHH:MM:SSZ`) to Unix seconds.
#[cfg(test)]
fn parse_iso8601_secs(s: &str) -> Option<u64> {
    let s = s.trim_end_matches('Z');
    let (date_str, time_str) = s.split_once('T')?;
    let mut dp = date_str.split('-');
    let year: u16 = dp.next()?.parse().ok()?;
    let month: u8 = dp.next()?.parse().ok()?;
    let day: u8 = dp.next()?.parse().ok()?;
    let mut tp = time_str.split(':');
    let h: u64 = tp.next()?.parse().ok()?;
    let m: u64 = tp.next()?.parse().ok()?;
    let s_val: u64 = tp.next()?.parse().ok()?;
    let days = u64::from(date_to_days(year, month, day));
    Some(days * 86400 + h * 3600 + m * 60 + s_val)
}

#[cfg(test)]
fn date_to_days(year: u16, month: u8, day: u8) -> u32 {
    let mut days = 0u32;
    for y in 1970..year {
        days += if is_leap_year(y) { 366 } else { 365 };
    }
    let months = months_in_year(year);
    for month_days in months.iter().take(month as usize - 1) {
        days += u32::from(*month_days);
    }
    days + u32::from(day) - 1
}

fn seconds_to_datetime(secs: u64) -> (u16, u8, u8, u8, u8, u8) {
    let sec = (secs % 60) as u8;
    let min = ((secs / 60) % 60) as u8;
    let hour = ((secs / 3600) % 24) as u8;
    let mut days = secs / 86400;
    let mut year = 1970u16;
    loop {
        let days_in_year = if is_leap_year(year) { 366u64 } else { 365u64 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }
    let months = months_in_year(year);
    let mut month = 1u8;
    for &dim in &months {
        if days < u64::from(dim) {
            break;
        }
        days -= u64::from(dim);
        month += 1;
    }
    let day = u8::try_from(days + 1).unwrap_or(31);
    (year, month, day, hour, min, sec)
}

fn is_leap_year(year: u16) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}

fn months_in_year(year: u16) -> [u8; 12] {
    [
        31,
        if is_leap_year(year) { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ]
}

/// Query the upper-cased PR/MR state of a session via `gh` or `glab`.
fn fetch_pr_state(session: &SessionState, pr_url: &str) -> std::result::Result<String, String> {
    let gitlab = crate::forge::session_forge(session) == crate::forge::ForgeKind::GitLab
        || pr_url.contains("/-/merge_requests/");
    let (program, output) = if gitlab {
        (
            "glab",
            std::process::Command::new("glab")
                .args(["mr", "view", pr_url, "--output", "json"])
                .stdin(std::process::Stdio::null())
                .output(),
        )
    } else {
        (
            "gh",
            std::process::Command::new("gh")
                .args(["pr", "view", pr_url, "--json", "state", "--jq", ".state"])
                .stdin(std::process::Stdio::null())
                .output(),
        )
    };
    match output {
        Ok(out) if out.status.success() => {
            let text = String::from_utf8_lossy(&out.stdout);
            if gitlab {
                Ok(serde_json::from_str::<serde_json::Value>(text.trim())
                    .ok()
                    .and_then(|v| {
                        v.get("state")
                            .and_then(|s| s.as_str())
                            .map(str::to_uppercase)
                    })
                    .unwrap_or_default())
            } else {
                Ok(text.trim().to_uppercase())
            }
        }
        Ok(out) => Err(format!(
            "{program} view failed for {}: {}",
            session.id,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("failed to run {program} for {}: {e}", session.id)),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn pr_failed_roundtrips_and_is_not_runnable() {
        let json = serde_json::json!({"PrFailed": "push failed"});
        let phase: super::SessionPhase = serde_json::from_value(json.clone())
            .unwrap_or_else(|e| panic!("persisted PR failure must deserialize: {e}"));
        assert_eq!(phase.label(), "PR Failed");
        assert!(!phase.is_runnable());
        assert_eq!(
            serde_json::to_value(phase).unwrap_or_else(|e| panic!("serialize PR failure: {e}")),
            json
        );
    }
    use super::*;
    use tempfile::TempDir;

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn managed_reservation_publication_never_replaces_existing_directory() {
        let temp = TempDir::new().unwrap_or_else(|e| panic!("create temporary directory: {e}"));
        let sessions = temp.path().join("sessions");
        std::fs::create_dir(&sessions).unwrap_or_else(|e| panic!("create sessions directory: {e}"));
        let destination = sessions.join("child");
        let owner = ManagedChildOwner {
            goal_id: "goal".into(),
            task_id: "task".into(),
            attempt: 1,
            revision: 1,
            base_sha: "base".into(),
        };
        publish_managed_reservation(&sessions, &destination, &owner)
            .unwrap_or_else(|e| panic!("publish reservation: {e}"));
        let original = std::fs::read(destination.join("manager-owner.json"))
            .unwrap_or_else(|e| panic!("read owner: {e}"));
        let error = publish_managed_reservation(&sessions, &destination, &owner)
            .err()
            .unwrap_or_else(|| panic!("duplicate reservation must fail"));
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(destination.join("manager-owner.json"))
                .unwrap_or_else(|e| panic!("read original owner: {e}")),
            original
        );

        let foreign = sessions.join("foreign");
        std::fs::create_dir(&foreign).unwrap_or_else(|e| panic!("create foreign directory: {e}"));
        let error = publish_managed_reservation(&sessions, &foreign, &owner)
            .err()
            .unwrap_or_else(|| panic!("foreign reservation must fail"));
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert!(!foreign.join("manager-owner.json").exists());
    }

    #[test]
    fn planned_issue_number_legacy_state_is_omitted_when_absent() {
        let session = crate::test_support::make_session("legacy-issue", Path::new("/tmp"));
        let mut json = serde_json::to_value(&session)
            .unwrap_or_else(|error| panic!("serialize session: {error}"));
        json.as_object_mut()
            .unwrap_or_else(|| panic!("session must serialize as an object"))
            .remove("issue_number");
        let restored: SessionState = serde_json::from_value(json)
            .unwrap_or_else(|error| panic!("deserialize session: {error}"));
        assert!(
            serde_json::to_value(restored)
                .unwrap_or_else(|error| panic!("serialize restored session: {error}"))
                .get("issue_number")
                .is_none()
        );
    }

    #[test]
    fn planned_issue_number_survives_save_and_load() {
        let tmp =
            TempDir::new().unwrap_or_else(|error| panic!("create temporary directory: {error}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let session = crate::test_support::make_session("issue-persistence", tmp.path());
        let mut json = serde_json::to_value(session)
            .unwrap_or_else(|error| panic!("serialize session: {error}"));
        json["issue_number"] = serde_json::json!(12);
        let session: SessionState = serde_json::from_value(json)
            .unwrap_or_else(|error| panic!("deserialize session: {error}"));
        manager
            .save(&session)
            .unwrap_or_else(|error| panic!("save session: {error}"));
        let restored = manager
            .load(&session.id)
            .unwrap_or_else(|error| panic!("load session: {error}"));
        assert_eq!(
            serde_json::to_value(restored)
                .unwrap_or_else(|error| panic!("serialize session: {error}"))["issue_number"],
            12
        );
    }

    /// Guard that saves an environment variable's current value, removes it for
    /// the duration of the test, and restores it on drop.
    struct EnvVarGuard {
        name: &'static str,
        previous: Option<String>,
    }

    impl EnvVarGuard {
        fn new(name: &'static str) -> Self {
            let previous = std::env::var(name).ok();
            if previous.is_some() {
                // SAFETY: modifying environment variables is inherently unsafe in a
                // multi-process context, but tests run in a single process and this
                // guard is only used to isolate unit tests from the outer env.
                unsafe { std::env::remove_var(name) };
            }
            Self { name, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(value) => unsafe { std::env::set_var(self.name, value) },
                None => unsafe { std::env::remove_var(self.name) },
            }
        }
    }

    #[test]
    fn test_timestamp_id_format() {
        let id = current_timestamp_id();
        // Format: YYYYMMDDHHmmssNNN_<32-hex-uuid>
        let (timestamp, suffix) = id
            .split_once('_')
            .unwrap_or_else(|| panic!("session ID should contain an underscore: {id}"));
        assert_eq!(timestamp.len(), 17);
        assert!(timestamp.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(suffix.len(), 32);
        assert!(suffix.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_iso8601_format() {
        let ts = current_iso8601();
        assert!(ts.ends_with('Z'));
        assert!(ts.contains('T'));
        assert_eq!(ts.len(), 20);
    }

    #[test]
    fn test_parse_iso8601_roundtrip() {
        // 2026-03-06T14:30:00Z
        let secs = 1_741_270_200_u64;
        let (year, month, day, h, m, s) = seconds_to_datetime(secs);
        let iso = format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z");
        let parsed = parse_iso8601_secs(&iso).unwrap_or_else(|| panic!("unexpected None"));
        assert_eq!(parsed, secs);
    }

    #[test]
    fn seconds_to_datetime_is_the_calendar_until_2100() {
        // Every day in order, compared with counting days, months and years up by hand.
        let (mut year, mut month, mut day) = (1970u16, 1u8, 1u8);
        for days in 0..u64::from(date_to_days(2100, 1, 1)) {
            let secs = days * 86400;
            assert_eq!(seconds_to_datetime(secs), (year, month, day, 0, 0, 0));
            assert_eq!(
                seconds_to_datetime(secs + 86399),
                (year, month, day, 23, 59, 59)
            );
            day += 1;
            if day > months_in_year(year)[usize::from(month) - 1] {
                (month, day) = (month + 1, 1);
            }
            if month > 12 {
                (year, month) = (year + 1, 1);
            }
        }
        assert_eq!((year, month, day), (2100, 1, 1));
    }

    #[test]
    fn test_parse_iso8601_known_date() {
        // 2026-03-06T00:00:00Z = days from 1970-01-01 * 86400
        let secs =
            parse_iso8601_secs("2026-03-06T00:00:00Z").unwrap_or_else(|| panic!("unexpected None"));
        let (year, month, day, h, m, s) = seconds_to_datetime(secs);
        assert_eq!(year, 2026);
        assert_eq!(month, 3);
        assert_eq!(day, 6);
        assert_eq!(h, 0);
        assert_eq!(m, 0);
        assert_eq!(s, 0);
    }

    #[test]
    fn test_session_create_and_load() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306143000".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "add hello world".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.input, "add hello world");
        assert!(matches!(loaded.phase, SessionPhase::AwaitingApproval));
        assert!(loaded.current_step.is_none());
        assert_eq!(loaded.title, None);
        assert_eq!(loaded.workspace_mode, WorkspaceMode::Worktree);
        assert_eq!(loaded.target_branch, None);
        assert!(!loaded.allow_dirty_working_tree);
        assert!(loaded.pr_url.is_none());
    }

    #[test]
    fn test_session_save_updates_state() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306150000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        state.phase = SessionPhase::Running;
        state.current_step = Some("implement".to_string());
        manager.save(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(matches!(loaded.phase, SessionPhase::Running));
        assert_eq!(loaded.current_step, Some("implement".to_string()));
    }

    #[test]
    fn test_worktree_base_branch_persists_and_legacy_session_loads() {
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let state = SessionState::new(
            "20260306150001".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        let mut json = serde_json::to_value(&state)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        json.as_object_mut()
            .unwrap_or_else(|| panic!("serialized session must be an object"))
            .remove("worktree_base_branch");
        json.as_object_mut()
            .unwrap_or_else(|| panic!("serialized session must be an object"))
            .remove("worktree_base_ref");
        let legacy: SessionState = serde_json::from_value(json.clone())
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        assert_eq!(legacy.worktree_base_ref, None);
        assert_eq!(
            serde_json::to_value(&legacy)
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}"))
                .get("worktree_base_branch"),
            Some(&serde_json::Value::Null)
        );

        json["worktree_base_branch"] = serde_json::json!("develop");
        json["worktree_base_ref"] = serde_json::json!("refs/heads/develop");
        let configured: SessionState = serde_json::from_value(json)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        manager
            .create(&configured)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let loaded = manager
            .load(&configured.id)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        assert_eq!(
            serde_json::to_value(&loaded)
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}"))["worktree_base_branch"],
            "develop"
        );
        manager
            .save(&loaded)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        let reloaded = manager
            .load(&configured.id)
            .unwrap_or_else(|error| panic!("test operation failed: {error:?}"));
        assert_eq!(
            reloaded.worktree_base_ref.as_deref(),
            Some("refs/heads/develop")
        );
        assert_eq!(
            serde_json::to_value(&reloaded)
                .unwrap_or_else(|error| panic!("test operation failed: {error:?}"))["worktree_base_branch"],
            "develop"
        );
    }

    #[test]
    fn test_new_session_defaults_plan_error_to_none() {
        // Given: a newly created session state
        let state = SessionState::new(
            "20260310130002".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );

        // Then: no durable planning error is recorded yet
        assert_eq!(state.plan_error, None);
    }

    #[test]
    fn test_session_save_and_load_preserves_plan_error() {
        // Given: a session whose background planning failed before approval
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260310130003".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.plan_error = Some("planner exited 1".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: the session is reloaded from disk
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the durable planning error is still present
        assert_eq!(loaded.plan_error.as_deref(), Some("planner exited 1"));
    }

    #[test]
    fn test_load_with_fingerprint_matches_inspected_file() {
        // Given: a persisted session state file
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260310130000".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: loading with fingerprint and inspecting the same file
        let (loaded, load_fingerprint) = manager
            .load_with_fingerprint(&id)
            .unwrap_or_else(|e| panic!("{e:?}"));
        let inspected = manager
            .inspect_state_file(&id)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: both APIs observe the same parsed state and fingerprint.
        // Note: save() auto-sets updated_at, so loaded.updated_at is Some(...).
        assert_eq!(loaded.id, state.id);
        assert_eq!(loaded.phase, state.phase);
        assert!(loaded.updated_at.is_some());
        match inspected {
            SessionFileContents::Parsed {
                state: inspected_state,
                fingerprint,
            } => {
                assert_eq!(*inspected_state, loaded);
                assert_eq!(fingerprint, load_fingerprint);
            }
            other => panic!("expected parsed contents, got {other:?}"),
        }
    }

    #[test]
    fn test_save_with_fingerprint_round_trips_through_load_with_fingerprint() {
        // Given: a session state to persist via the fingerprint-aware API
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260310130001".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Running;
        state.current_step = Some("write-test-first".to_string());

        // When: saving and then loading with fingerprints
        std::fs::create_dir_all(manager.sessions_dir().join(&state.id))
            .unwrap_or_else(|e| panic!("{e:?}"));
        let saved_fingerprint = manager
            .save_with_fingerprint(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));
        let (loaded, loaded_fingerprint) = manager
            .load_with_fingerprint(&state.id)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the state and fingerprint round-trip exactly
        assert_eq!(loaded, state);
        assert_eq!(loaded_fingerprint, saved_fingerprint);
    }

    #[test]
    fn test_inspect_state_file_returns_invalid_for_malformed_json() {
        // Given: a malformed state.json on disk
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260310130002";
        let session_dir = manager.sessions_dir().join(id);
        std::fs::create_dir_all(&session_dir).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(session_dir.join("state.json"), "{not valid json")
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: inspecting the state file
        let inspected = manager
            .inspect_state_file(id)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: invalid contents are returned with an error and a consistent fingerprint
        match inspected {
            SessionFileContents::Invalid { fingerprint, error } => {
                assert_ne!(
                    error, "",
                    "invalid JSON inspection should include a parse error"
                );
                assert_eq!(
                    Some(fingerprint),
                    manager
                        .inspect_state_file(id)
                        .unwrap_or_else(|e| panic!("{e:?}"))
                        .fingerprint()
                );
            }
            other => panic!("expected invalid contents, got {other:?}"),
        }
    }

    #[test]
    fn test_inspect_state_file_returns_missing_for_absent_file() {
        // Given: a session directory without a state.json
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        // When: inspecting a missing state file
        let inspected = manager
            .inspect_state_file("20260310130003")
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the file is reported as missing without error
        assert_eq!(inspected, SessionFileContents::Missing);
        assert_eq!(inspected.fingerprint(), None);
    }

    #[test]
    fn test_session_list_sorted() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        for id in ["20260306100000", "20260306120000", "20260306090000"] {
            let state = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
        }
        let sessions = manager.list().unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(sessions.len(), 3);
        assert_eq!(sessions[0].id, "20260306090000");
        assert_eq!(sessions[1].id, "20260306100000");
        assert_eq!(sessions[2].id, "20260306120000");
    }

    #[test]
    fn test_session_list_empty() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let sessions = manager.list().unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(sessions, [] as [SessionState; 0]);
    }

    #[test]
    fn test_session_pending_filters() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut planned = SessionState::new(
            "20260306100000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task1".to_string(),
        );
        planned.phase = SessionPhase::Planned;
        manager.create(&planned).unwrap_or_else(|e| panic!("{e:?}"));

        let mut completed = SessionState::new(
            "20260306110000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task2".to_string(),
        );
        completed.phase = SessionPhase::Completed;
        manager
            .create(&completed)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let mut failed = SessionState::new(
            "20260306120000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task3".to_string(),
        );
        failed.phase = SessionPhase::Failed("some error".to_string());
        manager.create(&failed).unwrap_or_else(|e| panic!("{e:?}"));

        let mut running = SessionState::new(
            "20260306130000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task4".to_string(),
        );
        running.phase = SessionPhase::Running;
        manager.create(&running).unwrap_or_else(|e| panic!("{e:?}"));

        let pending = manager.pending().unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(pending.len(), 3);
        let ids: Vec<&str> = pending.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"20260306100000"), "Planned should be pending");
        assert!(ids.contains(&"20260306120000"), "Failed should be pending");
        assert!(ids.contains(&"20260306130000"), "Running should be pending");
        assert!(
            !ids.contains(&"20260306110000"),
            "Completed should not be pending"
        );
    }

    #[test]
    fn test_session_delete() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306100000".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(manager.sessions_dir().join(&id).exists());

        manager.delete(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!manager.sessions_dir().join(&id).exists());

        let sessions = manager.list().unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(sessions, [] as [SessionState; 0]);
    }

    #[test]
    fn legacy_plan_checkpoint_roundtrip_does_not_invent_backend_owner() {
        let tmp = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let manager = SessionManager::new(tmp.path().join("data"));
        for home in [None, Some(tmp.path().join("legacy-jcode"))] {
            let state = SessionState::new(
                "20261023000004".to_string(),
                tmp.path().to_path_buf(),
                crate::session_config::SessionConfigRef::inline_snapshot(),
                "task".to_string(),
            );
            let mut value = serde_json::to_value(state).unwrap_or_else(|error| panic!("{error}"));
            value
                .as_object_mut()
                .unwrap_or_else(|| panic!("state object"))
                .remove("plan_conversation_backend");
            value["plan_conversation_id"] = serde_json::json!("legacy-conversation");
            value["plan_conversation_key"] = serde_json::json!("legacy-key");
            value["plan_conversation_home"] = serde_json::json!(home);
            let decoded: SessionState =
                serde_json::from_value(value).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(decoded.plan_conversation_backend, None);
            manager
                .create(&decoded)
                .unwrap_or_else(|error| panic!("{error}"));
            let saved = manager
                .load(&decoded.id)
                .unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(
                saved.plan_conversation_id.as_deref(),
                Some("legacy-conversation")
            );
            assert_eq!(saved.plan_conversation_key.as_deref(), Some("legacy-key"));
            assert_eq!(saved.plan_conversation_home, home);
            let encoded = serde_json::to_value(saved).unwrap_or_else(|error| panic!("{error}"));
            assert!(encoded.get("plan_conversation_backend").is_none());
        }
    }

    #[test]
    fn deleting_plan_session_uses_its_persisted_jcode_home_path() {
        let _process_lock = crate::test_support::lock_process();
        let temp = TempDir::new().unwrap_or_else(|error| panic!("{error:?}"));
        let _jcode_home = crate::test_support::EnvGuard::set("JCODE_HOME", "relative-jcode-home");
        let manager = SessionManager::new(temp.path().join("data"));
        let id = "20260306100001".to_string();
        let base_dir = temp.path().join("repo");
        std::fs::create_dir_all(&base_dir).unwrap_or_else(|error| panic!("{error:?}"));
        let source_home = crate::backend::jcode::resolve_source_home(Some(&base_dir));
        let mut state = SessionState::new(
            id.clone(),
            base_dir,
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.plan_conversation_id = Some("saved-plan-session".to_string());
        state.plan_conversation_home = Some(source_home.clone());
        manager
            .create(&state)
            .unwrap_or_else(|error| panic!("{error:?}"));
        let private_home = source_home.join(".cruise-sdk-sessions").join("owned");
        std::fs::create_dir_all(&private_home).unwrap_or_else(|error| panic!("{error:?}"));
        std::fs::write(
            private_home.join(".cruise-session-id"),
            "saved-plan-session",
        )
        .unwrap_or_else(|error| panic!("{error:?}"));

        manager
            .delete(&id)
            .unwrap_or_else(|error| panic!("{error:?}"));

        assert!(!private_home.exists());
    }
    #[test]
    fn test_session_state_pr_url_roundtrip() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306160000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Completed;
        state.pr_url = Some("https://github.com/owner/repo/pull/42".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            loaded.pr_url,
            Some("https://github.com/owner/repo/pull/42".to_string())
        );
    }

    #[test]
    fn test_session_state_title_roundtrip() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306165000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.title = Some("Readable generated title".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(loaded.title.as_deref(), Some("Readable generated title"));
    }

    #[test]
    fn test_session_state_repo_roundtrip() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260607120000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/clones/20260607120000"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.repo = Some("owner/repo".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(loaded.repo.as_deref(), Some("owner/repo"));
    }
    #[test]
    fn test_session_state_cleanup_after_pr_override_roundtrip() {
        // Given: a WebUI/CLI cleanup override set
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260622000000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.cleanup_after_pr_override = Some(true);
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: reloaded from disk
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the override is preserved
        assert_eq!(loaded.cleanup_after_pr_override, Some(true));
    }

    #[test]
    fn test_session_state_cleanup_after_pr_override_defaults_to_none() {
        // Given: a newly created session state
        let state = SessionState::new(
            "20260622000001".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );

        // Then: no cleanup override is set by default
        assert_eq!(state.cleanup_after_pr_override, None);
    }

    #[test]
    fn session_state_local_merge_fields_legacy_defaults_are_omitted() -> serde_json::Result<()> {
        let legacy = serde_json::json!({
            "id": "20260622000000001",
            "base_dir": "/repo",
            "phase": "Completed",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "old task",
            "current_step": null,
            "created_at": "2026-06-22T00:00:00Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        });
        let state: SessionState = serde_json::from_value(legacy)?;
        let saved = serde_json::to_value(&state)?;
        assert!(saved.get("forked_from_branch").is_none());
        assert!(saved.get("local_merge_commit").is_none());
        assert!(saved.get("local_merge_intent").is_none());

        // Explicit nulls must also deserialize as None and be omitted on save.
        let mut with_nulls = saved;
        with_nulls["forked_from_branch"] = serde_json::Value::Null;
        with_nulls["local_merge_commit"] = serde_json::Value::Null;
        let state: SessionState = serde_json::from_value(with_nulls)?;
        let saved = serde_json::to_value(state)?;
        assert!(saved.get("forked_from_branch").is_none());
        assert!(saved.get("local_merge_commit").is_none());
        Ok(())
    }

    #[test]
    fn session_state_local_merge_fields_roundtrip() -> serde_json::Result<()> {
        let state = SessionState::new(
            "20260622000000002".to_string(),
            PathBuf::from("/repo"),
            SessionConfigRef::File {
                path: PathBuf::from("/repo/cruise.yaml"),
            },
            "task".to_string(),
        );
        let mut json = serde_json::to_value(state)?;
        json["forked_from_branch"] = serde_json::json!("feature/base");
        json["local_merge_commit"] = serde_json::json!("0123456789abcdef0123456789abcdef01234567");
        json["local_merge_intent"] = serde_json::json!({"base_parent": "parent", "source_commit": "source", "squash_tree": "tree"});
        let state: SessionState = serde_json::from_value(json)?;
        let saved = serde_json::to_value(state)?;
        assert_eq!(saved["forked_from_branch"], "feature/base");
        assert_eq!(saved["local_merge_intent"]["squash_tree"], "tree");
        assert_eq!(
            saved["local_merge_commit"],
            "0123456789abcdef0123456789abcdef01234567"
        );
        Ok(())
    }

    #[test]
    fn test_session_state_backward_compat_missing_optional_fields() {
        // Given: an old-format state.json without the optional PR fields
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306170001".to_string();
        let session_dir = manager.sessions_dir().join(&id);
        std::fs::create_dir_all(&session_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let json = serde_json::json!({
            "id": id,
            "base_dir": "/repo",
            "phase": "Planned",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "old task",
            "current_step": null,
            "created_at": "2026-03-06T17:00:00Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        });
        std::fs::write(session_dir.join("state.json"), json.to_string())
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: loaded
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: both optional fields default to None for old session files
        assert_eq!(loaded.cleanup_after_pr_override, None);
        assert_eq!(loaded.pr_skipped_reason, None);
    }

    #[test]
    fn test_clones_dir_is_under_base() {
        let manager = SessionManager::new(PathBuf::from("/data"));
        assert_eq!(manager.clones_dir(), PathBuf::from("/data/clones"));
    }

    #[test]
    fn test_session_state_backward_compat() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306170000".to_string();

        // Write a state.json without the pr_url field (simulating old format).
        let session_dir = manager.sessions_dir().join(&id);
        std::fs::create_dir_all(&session_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let json = serde_json::json!({
            "id": id,
            "base_dir": "/repo",
            "phase": "Planned",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "old task",
            "current_step": null,
            "created_at": "2026-03-06T17:00:00Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        });
        std::fs::write(session_dir.join("state.json"), json.to_string())
            .unwrap_or_else(|e| panic!("{e:?}"));

        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(loaded.workspace_mode, WorkspaceMode::Worktree);
        assert_eq!(loaded.target_branch, None);
        assert_eq!(loaded.pr_url, None);
        assert_eq!(loaded.forge, None);
        assert_eq!(loaded.title, None);
        assert_eq!(loaded.repo, None);
        assert_eq!(loaded.input, "old task");
    }

    #[test]
    fn test_session_forge_roundtrips_and_keeps_pr_url() {
        // Given: a session with a GitLab forge and MR URL
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260306170001".to_string(),
            PathBuf::from("/repo"),
            SessionConfigRef::File {
                path: PathBuf::from("/repo/cruise.yaml"),
            },
            "task".to_string(),
        );
        state.forge = Some(crate::forge::ForgeKind::GitLab);
        state.pr_url = Some("https://gitlab.example.com/g/s/p/-/merge_requests/7".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: loaded back
        let loaded = manager.load(&state.id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: forge and URL are preserved
        assert_eq!(loaded.forge, Some(crate::forge::ForgeKind::GitLab));
        assert_eq!(loaded.pr_url, state.pr_url);
    }

    // -- DAG fields (has_dag / current_step_is_node_id) -----------------------

    #[test]
    fn test_session_state_dag_fields_default_to_false() {
        // Given: a freshly created session
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let state = SessionState::new(
            "20260622000000000".to_string(),
            tmp.path().to_path_buf(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "test task".to_string(),
        );

        // Then: both DAG fields are false (DAG not yet built)
        assert!(!state.has_dag, "has_dag should default to false");
        assert!(
            !state.current_step_is_node_id,
            "current_step_is_node_id should default to false"
        );
    }

    #[test]
    fn test_session_state_backward_compat_dag_fields_absent_in_old_json() {
        // Given: a state.json written without has_dag / current_step_is_node_id
        // (simulates a session created before DAG support was added)
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260622000000001".to_string();
        let session_dir = manager.sessions_dir().join(&id);
        std::fs::create_dir_all(&session_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let json = serde_json::json!({
            "id": id,
            "base_dir": "/repo",
            "phase": "Suspended",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "old task",
            "current_step": "implement",
            "created_at": "2026-06-22T00:00:00Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        });
        std::fs::write(session_dir.join("state.json"), json.to_string())
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: the session is loaded
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: both DAG fields default to false and current_step stays a step name
        assert!(
            !loaded.has_dag,
            "old session without has_dag field should read as false"
        );
        assert!(
            !loaded.current_step_is_node_id,
            "old session without current_step_is_node_id field should read as false"
        );
        assert_eq!(
            loaded.current_step,
            Some("implement".to_string()),
            "step name must be preserved as-is"
        );
    }

    #[test]
    fn test_session_state_dag_node_id_round_trips() {
        // Given: a session where the DAG has been built and current_step is a node id
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260622000000002".to_string();
        let session_dir = manager.sessions_dir().join(&id);
        std::fs::create_dir_all(&session_dir).unwrap_or_else(|e| panic!("{e:?}"));

        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "dag task".to_string(),
        );
        state.has_dag = true;
        state.current_step_is_node_id = true;
        state.current_step = Some("n0007".to_string());

        // When: the session is saved and reloaded
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: both DAG fields and the node id are preserved exactly
        assert!(loaded.has_dag, "has_dag should round-trip as true");
        assert!(
            loaded.current_step_is_node_id,
            "current_step_is_node_id should round-trip as true"
        );
        assert_eq!(
            loaded.current_step,
            Some("n0007".to_string()),
            "node id in current_step must be preserved"
        );
    }

    #[test]
    fn test_session_state_target_branch_roundtrip() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260306180000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.workspace_mode = WorkspaceMode::CurrentBranch;
        state.target_branch = Some("feature/direct-mode".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(loaded.workspace_mode, WorkspaceMode::CurrentBranch);
        assert_eq!(loaded.target_branch.as_deref(), Some("feature/direct-mode"));
    }

    #[test]
    fn test_session_planned_returns_only_planned() {
        // Given: sessions exist in each phase: Planned / Completed / Failed / Running
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut planned = SessionState::new(
            "20260308100000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "planned-task".to_string(),
        );
        planned.phase = SessionPhase::Planned;
        manager.create(&planned).unwrap_or_else(|e| panic!("{e:?}"));

        let mut completed = SessionState::new(
            "20260308110000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "completed-task".to_string(),
        );
        completed.phase = SessionPhase::Completed;
        manager
            .create(&completed)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let mut failed = SessionState::new(
            "20260308120000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "failed-task".to_string(),
        );
        failed.phase = SessionPhase::Failed("error".to_string());
        manager.create(&failed).unwrap_or_else(|e| panic!("{e:?}"));

        let mut running = SessionState::new(
            "20260308130000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "running-task".to_string(),
        );
        running.phase = SessionPhase::Running;
        manager.create(&running).unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling planned()
        let result = manager.planned().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only sessions in the Planned phase are returned
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "20260308100000");
        assert!(matches!(result[0].phase, SessionPhase::Planned));
    }

    #[test]
    fn test_session_planned_empty_when_none_planned() {
        // Given: no Planned sessions exist (only Completed)
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut completed = SessionState::new(
            "20260308200000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "done".to_string(),
        );
        completed.phase = SessionPhase::Completed;
        manager
            .create(&completed)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling planned()
        let result = manager.planned().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: an empty list is returned
        assert_eq!(result, [] as [SessionState; 0]);
    }

    #[test]
    fn test_session_planned_multiple_planned() {
        // Given: multiple Planned sessions exist
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for (id, input) in [
            ("20260308300000", "task-a"),
            ("20260308310000", "task-b"),
            ("20260308320000", "task-c"),
        ] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                input.to_string(),
            );
            s.phase = SessionPhase::Planned;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // When: calling planned()
        let result = manager.planned().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: all Planned sessions are returned
        assert_eq!(result.len(), 3);
        let ids: Vec<&str> = result.iter().map(|s| s.id.as_str()).collect();
        assert!(ids.contains(&"20260308300000"));
        assert!(ids.contains(&"20260308310000"));
        assert!(ids.contains(&"20260308320000"));
    }

    #[test]
    fn test_session_load_config_reads_valid_yaml() {
        let _sdk_guard = EnvVarGuard::new("CRUISE_SDK");

        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260309120000".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let yaml = "command:\n  - echo\nsteps:\n  test:\n    command: \"true\"\n";
        std::fs::write(manager.sessions_dir().join(&id).join("config.yaml"), yaml)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let config = manager
            .load_config(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(config.command, vec!["echo".to_string()]);
        assert!(config.steps.contains_key("test"));
    }

    #[test]
    fn test_session_load_config_invalid_yaml_returns_parse_error() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260309120001".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        std::fs::write(
            manager.sessions_dir().join(&id).join("config.yaml"),
            "command:\n  - echo\nsteps: [",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        let err = manager
            .load_config(&state)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));

        assert!(err.to_string().contains("config.yaml"));
    }

    // -----------------------------------------------------------------------
    // SessionState::reset_to_planned
    // -----------------------------------------------------------------------

    fn make_completed_session() -> SessionState {
        let mut s = SessionState::new(
            "20260309100000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "some task".to_string(),
        );
        s.phase = SessionPhase::Completed;
        s.current_step = Some("final-step".to_string());
        s.completed_at = Some("2026-03-09T10:00:00Z".to_string());
        s.pr_url = Some("https://github.com/owner/repo/pull/42".to_string());
        s.worktree_path = Some(PathBuf::from("/tmp/worktree"));
        s.worktree_branch = Some("cruise/20260309100000-some-task".to_string());
        s
    }

    #[test]
    fn test_reset_to_planned_from_completed() {
        // Given: a fully populated Completed session
        let mut s = make_completed_session();
        let orig_id = s.id.clone();
        let orig_input = s.input.clone();
        let orig_created_at = s.created_at.clone();
        let orig_base_dir = s.base_dir.clone();
        let orig_config = s.config.clone();

        // When
        s.reset_to_planned();

        // Then: execution state fields are cleared, identity/worktree are preserved
        assert!(matches!(s.phase, SessionPhase::Planned));
        assert!(s.current_step.is_none());
        assert!(s.completed_at.is_none());
        assert!(s.pr_url.is_none());
        assert_eq!(s.worktree_path, Some(PathBuf::from("/tmp/worktree")));
        assert_eq!(
            s.worktree_branch,
            Some("cruise/20260309100000-some-task".to_string())
        );
        assert_eq!(s.id, orig_id);
        assert_eq!(s.input, orig_input);
        assert_eq!(s.created_at, orig_created_at);
        assert_eq!(s.base_dir, orig_base_dir);
        assert_eq!(s.config, orig_config);
    }

    #[test]
    fn test_reset_to_planned_from_running() {
        // Given: a session in the Running phase
        let mut s = SessionState::new(
            "20260309110000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "running task".to_string(),
        );
        s.phase = SessionPhase::Running;
        s.current_step = Some("implement".to_string());
        s.worktree_path = Some(PathBuf::from("/tmp/wt2"));
        s.worktree_branch = Some("cruise/20260309110000-running-task".to_string());

        // When
        s.reset_to_planned();

        // Then: reverts to Planned, execution state is cleared, worktree is preserved
        assert!(matches!(s.phase, SessionPhase::Planned));
        assert!(s.current_step.is_none());
        assert!(s.completed_at.is_none());
        assert_eq!(s.worktree_path, Some(PathBuf::from("/tmp/wt2")));
        assert_eq!(
            s.worktree_branch,
            Some("cruise/20260309110000-running-task".to_string())
        );
    }

    // -----------------------------------------------------------------------
    // SessionPhase::Suspended -- basic properties
    // -----------------------------------------------------------------------

    #[test]
    fn test_suspended_phase_label() {
        // Given: Suspended phase
        let phase = SessionPhase::Suspended;

        // When
        let label = phase.label();

        // Then: returns "Suspended"
        assert_eq!(label, "Suspended");
    }

    #[test]
    fn test_suspended_is_runnable() {
        // Given: Suspended phase
        let phase = SessionPhase::Suspended;

        // When / Then: is_runnable() = true because it can be resumed
        assert!(
            phase.is_runnable(),
            "Suspended should be runnable (resumable)"
        );
    }

    #[test]
    fn test_suspended_serialize_deserialize_roundtrip() {
        // Given: save a session with Suspended phase and a current_step
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260310100000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Suspended;
        state.current_step = Some("implement".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: reloading from disk
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the phase and current_step are correctly restored
        assert!(
            matches!(loaded.phase, SessionPhase::Suspended),
            "phase should be Suspended after roundtrip"
        );
        assert_eq!(loaded.current_step, Some("implement".to_string()));
    }

    #[test]
    fn test_pending_includes_suspended() {
        // Given: sessions exist in each phase: Suspended / Completed
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut suspended = SessionState::new(
            "20260310110000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "suspended-task".to_string(),
        );
        suspended.phase = SessionPhase::Suspended;
        manager
            .create(&suspended)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let mut completed = SessionState::new(
            "20260310120000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "completed-task".to_string(),
        );
        completed.phase = SessionPhase::Completed;
        manager
            .create(&completed)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling pending()
        let pending = manager.pending().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: Suspended is included in pending, Completed is not
        let ids: Vec<&str> = pending.iter().map(|s| s.id.as_str()).collect();
        assert!(
            ids.contains(&"20260310110000"),
            "Suspended should be in pending"
        );
        assert!(
            !ids.contains(&"20260310120000"),
            "Completed should not be in pending"
        );
    }

    // -----------------------------------------------------------------------
    // SessionManager::run_all_candidates
    // -----------------------------------------------------------------------

    #[test]
    fn test_run_all_candidates_returns_planned_and_suspended_only() {
        // Given: sessions exist in all phases
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for (id, phase) in [
            ("20260310200000", SessionPhase::Planned),
            ("20260310200001", SessionPhase::Suspended),
            ("20260310200002", SessionPhase::Running),
            ("20260310200003", SessionPhase::Completed),
            ("20260310200004", SessionPhase::Failed("err".to_string())),
        ] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            s.phase = phase;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // When: calling run_all_candidates()
        let candidates = manager
            .run_all_candidates()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only Planned and Suspended are returned
        assert_eq!(
            candidates.len(),
            2,
            "only Planned and Suspended should be candidates"
        );
        let ids: Vec<&str> = candidates.iter().map(|s| s.id.as_str()).collect();
        assert!(
            ids.contains(&"20260310200000"),
            "Planned should be included"
        );
        assert!(
            ids.contains(&"20260310200001"),
            "Suspended should be included"
        );
        assert!(
            !ids.contains(&"20260310200002"),
            "Running should NOT be included"
        );
        assert!(
            !ids.contains(&"20260310200003"),
            "Completed should NOT be included"
        );
        assert!(
            !ids.contains(&"20260310200004"),
            "Failed should NOT be included"
        );
    }

    #[test]
    fn test_run_all_candidates_empty_when_none_qualify() {
        // Given: only Completed sessions exist
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut s = SessionState::new(
            "20260310210000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "done".to_string(),
        );
        s.phase = SessionPhase::Completed;
        manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling run_all_candidates()
        let candidates = manager
            .run_all_candidates()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: an empty list is returned
        assert_eq!(
            candidates,
            [] as [SessionState; 0],
            "no candidates when only Completed exists"
        );
    }

    // -----------------------------------------------------------------------
    // SessionManager::run_all_remaining
    // -----------------------------------------------------------------------

    #[test]
    fn test_run_all_remaining_returns_all_when_seen_is_empty() {
        // Given: two Planned sessions and an empty seen set
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for id in ["20260403300000", "20260403300001"] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            s.phase = SessionPhase::Planned;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        let seen = std::collections::HashSet::new();

        // When: calling run_all_remaining() with empty seen
        let remaining = manager
            .run_all_remaining(&seen)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: all candidates are returned
        assert_eq!(
            remaining.len(),
            2,
            "empty seen should return all candidates"
        );
    }

    #[test]
    fn test_run_all_remaining_excludes_seen_ids() {
        // Given: three candidates (Planned/Suspended), one ID already in seen
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for (id, phase) in [
            ("20260403310000", SessionPhase::Planned),
            ("20260403310001", SessionPhase::Planned),
            ("20260403310002", SessionPhase::Suspended),
        ] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            s.phase = phase;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        let seen: std::collections::HashSet<String> = ["20260403310000".to_string()].into();

        // When: calling run_all_remaining() with one ID in seen
        let remaining = manager
            .run_all_remaining(&seen)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only the two unseen candidates are returned
        assert_eq!(remaining.len(), 2, "seen ID should be excluded");
        let ids: Vec<&str> = remaining.iter().map(|s| s.id.as_str()).collect();
        assert!(!ids.contains(&"20260403310000"), "seen ID must not appear");
        assert!(
            ids.contains(&"20260403310001"),
            "unseen Planned must be included"
        );
        assert!(
            ids.contains(&"20260403310002"),
            "unseen Suspended must be included"
        );
    }

    #[test]
    fn test_run_all_remaining_returns_empty_when_all_seen() {
        // Given: one Planned session that is already in seen
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut s = SessionState::new(
            "20260403320000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        s.phase = SessionPhase::Planned;
        manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));

        let seen: std::collections::HashSet<String> = ["20260403320000".to_string()].into();

        // When
        let remaining = manager
            .run_all_remaining(&seen)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: empty
        assert_eq!(
            remaining,
            [],
            "all candidates are seen, result should be empty"
        );
    }

    #[test]
    fn test_run_all_remaining_preserves_id_ascending_order() {
        // Given: sessions inserted in reverse order
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for id in ["20260403330002", "20260403330000", "20260403330001"] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            s.phase = SessionPhase::Planned;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        let seen = std::collections::HashSet::new();

        // When
        let remaining = manager
            .run_all_remaining(&seen)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: results are in ascending ID order
        let ids: Vec<&str> = remaining.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["20260403330000", "20260403330001", "20260403330002"],
            "run_all_remaining must preserve ascending ID order"
        );
    }

    #[test]
    fn test_run_all_remaining_ignores_non_candidate_phases() {
        // Given: Running/Completed/Failed sessions plus one Planned not in seen
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for (id, phase) in [
            ("20260403340000", SessionPhase::Running),
            ("20260403340001", SessionPhase::Completed),
            ("20260403340002", SessionPhase::Failed("err".to_string())),
            ("20260403340003", SessionPhase::Planned),
        ] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            s.phase = phase;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        let seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        // When
        let remaining = manager
            .run_all_remaining(&seen)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only the Planned session is returned
        assert_eq!(remaining.len(), 1, "only Planned/Suspended qualify");
        assert_eq!(remaining[0].id, "20260403340003");
    }

    #[test]
    fn test_reset_to_planned_preserves_workspace_mode_and_target_branch() {
        // Given: a Running session in CurrentBranch mode with target_branch set
        let mut s = SessionState::new(
            "20260310120000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "direct mode task".to_string(),
        );
        s.phase = SessionPhase::Running;
        s.current_step = Some("implement".to_string());
        s.workspace_mode = WorkspaceMode::CurrentBranch;
        s.target_branch = Some("feature/my-branch".to_string());

        // When
        s.reset_to_planned();

        // Then: execution state is cleared but workspace_mode / target_branch are preserved
        assert!(matches!(s.phase, SessionPhase::Planned));
        assert!(s.current_step.is_none());
        assert_eq!(s.workspace_mode, WorkspaceMode::CurrentBranch);
        assert_eq!(s.target_branch.as_deref(), Some("feature/my-branch"));
    }

    // -----------------------------------------------------------------------
    // SessionPhase::AwaitingApproval
    // -----------------------------------------------------------------------

    #[test]
    fn test_session_new_starts_in_awaiting_approval() {
        // Given / When: creating a new session
        let s = SessionState::new(
            "20260311100000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "some task".to_string(),
        );

        // Then: starts in the AwaitingApproval phase (not Planned)
        assert!(
            matches!(s.phase, SessionPhase::AwaitingApproval),
            "new session should start in AwaitingApproval, got {:?}",
            s.phase
        );
    }

    #[test]
    fn test_awaiting_approval_is_not_runnable() {
        // Given: AwaitingApproval phase
        let phase = SessionPhase::AwaitingApproval;

        // When / Then: is_runnable() returns false
        assert!(
            !phase.is_runnable(),
            "AwaitingApproval should not be runnable"
        );
    }

    #[test]
    fn test_awaiting_approval_label_is_distinct() {
        // Given: AwaitingApproval phase
        let phase = SessionPhase::AwaitingApproval;

        // When / Then: returns a clear label that does not overlap with other phases
        let label = phase.label();
        assert_eq!(label, "Awaiting Approval");
        assert_ne!(label, SessionPhase::Planned.label());
        assert_ne!(label, SessionPhase::Running.label());
        assert_ne!(label, SessionPhase::Completed.label());
        assert_ne!(label, SessionPhase::Failed("x".to_string()).label());
    }

    #[test]
    fn test_pending_excludes_awaiting_approval() {
        // Given: sessions exist in each phase: AwaitingApproval / Planned / Running / Failed / Completed
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let awaiting = SessionState::new(
            "20260311200000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "unapproved".to_string(),
        );
        // SessionState::new creates in AwaitingApproval phase
        manager
            .create(&awaiting)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let mut planned = SessionState::new(
            "20260311200001".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "approved".to_string(),
        );
        planned.phase = SessionPhase::Planned;
        manager.create(&planned).unwrap_or_else(|e| panic!("{e:?}"));

        let mut running = SessionState::new(
            "20260311200002".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "running".to_string(),
        );
        running.phase = SessionPhase::Running;
        manager.create(&running).unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling pending()
        let pending = manager.pending().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: AwaitingApproval is not included; Planned and Running are included
        let ids: Vec<&str> = pending.iter().map(|s| s.id.as_str()).collect();
        assert!(
            !ids.contains(&"20260311200000"),
            "AwaitingApproval should NOT be in pending: {ids:?}"
        );
        assert!(
            ids.contains(&"20260311200001"),
            "Planned should be in pending: {ids:?}"
        );
        assert!(
            ids.contains(&"20260311200002"),
            "Running should be in pending: {ids:?}"
        );
    }

    #[test]
    fn test_planned_excludes_awaiting_approval() {
        // Given: both AwaitingApproval and Planned sessions exist
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        // AwaitingApproval session (default of SessionState::new)
        let awaiting = SessionState::new(
            "20260311300000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "not yet approved".to_string(),
        );
        manager
            .create(&awaiting)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let mut approved = SessionState::new(
            "20260311300001".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "approved task".to_string(),
        );
        approved.phase = SessionPhase::Planned;
        manager
            .create(&approved)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling planned()
        let result = manager.planned().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only Planned is returned, AwaitingApproval is not included
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].id, "20260311300001");
        assert!(
            !result.iter().any(|s| s.id == "20260311300000"),
            "AwaitingApproval should NOT appear in planned()"
        );
    }

    #[test]
    fn test_awaiting_approval_session_roundtrip() {
        // Given: persisting a session in the AwaitingApproval phase
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260311400000".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "pending approval".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: loading
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the AwaitingApproval phase is correctly deserialized
        assert!(
            matches!(loaded.phase, SessionPhase::AwaitingApproval),
            "loaded phase should be AwaitingApproval, got {:?}",
            loaded.phase
        );
    }

    #[test]
    fn test_approve_from_awaiting_approval() {
        // Given: a session in the AwaitingApproval phase
        let mut s = SessionState::new(
            "20260311500000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        assert!(matches!(s.phase, SessionPhase::AwaitingApproval));

        // When: calling approve()
        s.approve();

        // Then: the phase becomes Planned
        assert!(
            matches!(s.phase, SessionPhase::Planned),
            "approve should set phase to Planned, got {:?}",
            s.phase
        );
    }

    // --- tests for explicit config references and load_config ---

    #[test]
    fn test_session_state_stores_the_explicit_config_reference() {
        let path = PathBuf::from("/repo/cruise.yaml");
        let state = SessionState::new(
            "20260314120000".to_string(),
            PathBuf::from("/repo"),
            SessionConfigRef::File { path: path.clone() },
            "task".to_string(),
        );
        assert_eq!(state.config, SessionConfigRef::File { path });
    }

    #[test]
    fn test_session_load_config_reads_from_file_reference() {
        let _sdk_guard = EnvVarGuard::new("CRUISE_SDK");

        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260314120003".to_string();

        let config_file = tmp.path().join("external_cruise.yaml");
        let yaml = "command:\n  - cat\nsteps:\n  check:\n    command: \"true\"\n";
        std::fs::write(&config_file, yaml).unwrap_or_else(|e| panic!("{e:?}"));

        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            SessionConfigRef::File {
                path: config_file.clone(),
            },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let config = manager
            .load_config(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(config.command, vec!["cat".to_string()]);
        assert!(config.steps.contains_key("check"));
    }

    #[test]
    fn test_session_load_config_reads_session_snapshot_without_fallback() {
        let _sdk_guard = EnvVarGuard::new("CRUISE_SDK");

        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260314120004".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        let config = crate::config::WorkflowConfig::from_yaml(
            "command:\n  - bash\nsteps:\n  snapshot_step:\n    command: \"true\"\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        manager
            .create_with_config(&state, &config)
            .unwrap_or_else(|e| panic!("{e:?}"));
        let config = manager
            .load_config(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(config.command, vec!["bash".to_string()]);
        assert!(config.steps.contains_key("snapshot_step"));
    }

    #[test]
    fn test_session_load_config_missing_file_reference_returns_error() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260314120005".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            SessionConfigRef::File {
                path: PathBuf::from("/nonexistent/cruise.yaml"),
            },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let result = manager.load_config(&state);
        assert!(result.is_err());
    }

    #[test]
    fn test_session_logger_creates_file_and_writes_line() {
        // Given: a temp directory and a log path
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let log_path = tmp.path().join("run.log");
        let logger = SessionLogger::new(log_path.clone());

        // When: writing a log line
        logger.write("test message");

        // Then: the file exists and contains the message
        let content = std::fs::read_to_string(&log_path).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            content.contains("test message"),
            "log should contain 'test message'"
        );
    }

    #[test]
    fn test_session_logger_line_format_has_timestamp_prefix() {
        // Given: a log file path
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let log_path = tmp.path().join("run.log");
        let logger = SessionLogger::new(log_path.clone());

        // When: writing a log line
        logger.write("hello");

        // Then: the line is formatted as "[YYYY-MM-DDTHH:MM:SSZ] hello"
        let content = std::fs::read_to_string(&log_path).unwrap_or_else(|e| panic!("{e:?}"));
        let line = content
            .lines()
            .next()
            .unwrap_or_else(|| panic!("should have at least one line"));
        assert!(line.starts_with('['), "line should start with '['");
        assert!(line.contains("] hello"), "line should contain '] hello'");
    }

    #[test]
    fn test_session_logger_appends_multiple_writes() {
        // Given: a log file path
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let log_path = tmp.path().join("run.log");
        let logger = SessionLogger::new(log_path.clone());

        // When: writing three log lines
        logger.write("line one");
        logger.write("line two");
        logger.write("line three");

        // Then: the file contains all 3 lines in order
        let content = std::fs::read_to_string(&log_path).unwrap_or_else(|e| panic!("{e:?}"));
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 3, "should have 3 lines");
        assert!(
            lines[0].contains("line one"),
            "first line should contain 'line one'"
        );
        assert!(
            lines[1].contains("line two"),
            "second line should contain 'line two'"
        );
        assert!(
            lines[2].contains("line three"),
            "third line should contain 'line three'"
        );
    }

    #[test]
    fn test_state_json_round_trip_preserves_control_characters_in_input() {
        let cases = &[
            "first line\nsecond line\nthird line",
            "line one\r\nline two\rline three",
            "col1\tcol2\tcol3",
            "line1\nline2\tindented\r\nwin-line",
        ];
        for &input in cases {
            let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
            let manager = SessionManager::new(tmp.path().to_path_buf());
            let id = "20260401120000".to_string();
            let state = SessionState::new(
                id.clone(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                input.to_string(),
            );
            manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
            let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));
            assert_eq!(loaded.input, input, "input should round-trip: {input:?}");
        }
    }

    #[test]
    fn test_session_logger_write_silently_ignores_nonexistent_directory() {
        // Given: a path inside a non-existent directory
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let log_path = tmp.path().join("nonexistent_dir").join("run.log");
        let logger = SessionLogger::new(log_path);

        // When/Then: writing does not panic even if the parent directory doesn't exist
        logger.write("this should not panic");
    }

    // --- skipped_steps tests ---

    #[test]
    fn test_skipped_steps_defaults_to_empty_on_new() {
        // Given: a newly created SessionState
        let state = SessionState::new(
            "20260407000000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "add feature".to_string(),
        );
        // When: checking skipped_steps
        // Then: it is empty by default
        assert_eq!(
            state.skipped_steps,
            [] as [String; 0],
            "skipped_steps should be empty for a new session"
        );
    }

    #[test]
    fn test_skipped_steps_deserializes_from_existing_json_without_field() {
        // Given: a state.json that does NOT contain skipped_steps (legacy format)
        let json = r#"{
            "id": "20260407000001",
            "base_dir": "/repo",
            "phase": "AwaitingApproval",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "add feature",
            "current_step": null,
            "created_at": "2026-04-07T03:02:37Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        }"#;
        // When: deserializing the JSON
        let state: SessionState = serde_json::from_str(json)
            .unwrap_or_else(|e| panic!("failed to deserialize legacy JSON: {e:?}"));
        // Then: skipped_steps defaults to empty vec via #[serde(default)]
        assert_eq!(
            state.skipped_steps,
            [] as [String; 0],
            "skipped_steps should default to empty when absent from JSON"
        );
    }

    #[test]
    fn test_skipped_steps_round_trips_through_save_and_load() {
        // Given: a session with user-selected skipped steps
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260407000002".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "add feature".to_string(),
        );
        state.skipped_steps = vec!["plan".to_string(), "write-test".to_string()];
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
        manager.save(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: loading the session back
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: skipped_steps are preserved exactly
        assert_eq!(
            loaded.skipped_steps,
            vec!["plan", "write-test"],
            "skipped_steps should round-trip through save and load"
        );
    }

    #[test]
    fn test_skipped_steps_empty_list_round_trips() {
        // Given: a session with no skipped steps
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260407000003".to_string();
        let state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: loading the session
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: skipped_steps is empty
        assert_eq!(
            loaded.skipped_steps,
            [] as [String; 0],
            "empty skipped_steps should round-trip as empty"
        );
    }

    // -----------------------------------------------------------------------
    // runner_pid / runner_started_at -- field defaults
    // -----------------------------------------------------------------------

    #[test]
    fn test_runner_pid_defaults_to_none_on_new() {
        // Given: a newly created session
        let state = SessionState::new(
            "20260511000000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        // Then: runner_pid is None
        assert!(state.runner_pid.is_none());
        assert!(state.runner_started_at.is_none());
    }

    #[test]
    fn test_runner_fields_backward_compat_json() {
        // Given: JSON without runner_pid or runner_started_at (old format)
        let json = r#"{
            "id": "20260511000001",
            "base_dir": "/repo",
            "phase": "Running",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "old task",
            "current_step": null,
            "created_at": "2026-05-11T00:00:00Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        }"#;
        // When: deserializing
        let state: SessionState =
            serde_json::from_str(json).unwrap_or_else(|e| panic!("failed to parse: {e:?}"));
        // Then: runner_pid and runner_started_at default to None via #[serde(default)]
        assert!(state.runner_pid.is_none());
        assert!(state.runner_started_at.is_none());
    }

    #[test]
    fn test_runner_fields_roundtrip() {
        // Given: a session with runner_pid and runner_started_at set
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260511000002".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.runner_pid = Some(12345);
        state.runner_started_at = Some(1_700_000_000);
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: loading the session back
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: runner fields are preserved
        assert_eq!(loaded.runner_pid, Some(12345));
        assert_eq!(loaded.runner_started_at, Some(1_700_000_000));
    }

    // -----------------------------------------------------------------------
    // SessionState::clear_runner
    // -----------------------------------------------------------------------

    #[test]
    fn test_clear_runner_clears_both_fields() {
        // Given: a session with runner fields set
        let mut state = SessionState::new(
            "20260511000003".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.runner_pid = Some(42);
        state.runner_started_at = Some(1_700_000_001);

        // When
        state.clear_runner();

        // Then: both fields are cleared
        assert!(state.runner_pid.is_none());
        assert!(state.runner_started_at.is_none());
    }

    #[test]
    fn test_clear_runner_is_idempotent() {
        // Given: a session with no runner fields set
        let mut state = SessionState::new(
            "20260511000004".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        assert!(state.runner_pid.is_none());

        // When: calling clear_runner on a session with no runner info
        state.clear_runner();

        // Then: no panic, fields stay None
        assert!(state.runner_pid.is_none());
        assert!(state.runner_started_at.is_none());
    }

    // -----------------------------------------------------------------------
    // SessionState::set_runner_to_current_process
    // -----------------------------------------------------------------------

    #[test]
    fn test_set_runner_to_current_process_sets_pid() {
        // Given: a session with no runner info
        let mut state = SessionState::new(
            "20260511000005".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );

        // When: recording the current process as runner
        state.set_runner_to_current_process();

        // Then: runner_pid matches std::process::id()
        assert_eq!(state.runner_pid, Some(std::process::id()));
        assert!(state.runner_started_at.is_some());
    }

    #[test]
    fn test_set_runner_is_runner_alive_roundtrip() {
        // Given: a session that has recorded the current process
        let mut state = SessionState::new(
            "20260511000006".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.set_runner_to_current_process();

        // When/Then: the runner is alive (current process is still running)
        assert!(state.is_runner_alive());
    }

    // -----------------------------------------------------------------------
    // SessionState::is_runner_alive
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_runner_alive_false_when_no_runner_info() {
        // Given: a session with no runner_pid or runner_started_at
        let state = SessionState::new(
            "20260511000007".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );

        // When/Then: is_runner_alive returns false (no runner info to check)
        assert!(!state.is_runner_alive());
    }

    #[test]
    fn test_is_runner_alive_false_when_only_pid_set() {
        // Given: a session with runner_pid but no runner_started_at
        let mut state = SessionState::new(
            "20260511000008".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.runner_pid = Some(std::process::id());

        // When/Then: is_runner_alive returns false (missing start_time for PID reuse guard)
        assert!(!state.is_runner_alive());
    }

    #[test]
    fn test_is_runner_alive_false_when_only_started_at_set() {
        // Given: a session with runner_started_at but no runner_pid
        let mut state = SessionState::new(
            "20260511000009".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.runner_started_at = Some(1_700_000_000);

        // When/Then: is_runner_alive returns false (missing PID)
        assert!(!state.is_runner_alive());
    }

    #[cfg(windows)]
    fn windows_runner_state(id: &str) -> SessionState {
        SessionState::new(
            id.to_string(),
            PathBuf::from("C:/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        )
    }

    #[cfg(windows)]
    #[test]
    fn windows_runner_alive_requires_matching_pid_and_start_time() {
        let mut state = windows_runner_state("20260511000020");
        state.set_runner_to_current_process();
        assert!(state.is_runner_alive());
    }

    #[cfg(windows)]
    #[test]
    fn windows_runner_pid_reuse_is_stale() {
        let mut state = windows_runner_state("20260511000021");
        state.set_runner_to_current_process();
        state.runner_started_at = state.runner_started_at.map(|ts| ts + 1);
        assert!(!state.is_runner_alive());
    }

    #[cfg(windows)]
    #[test]
    fn windows_missing_runner_start_time_is_stale() {
        let mut state = windows_runner_state("20260511000022");
        state.runner_pid = Some(std::process::id());
        state.runner_started_at = None;
        assert!(!state.is_runner_alive());
    }

    #[test]
    fn test_is_runner_alive_false_for_nonexistent_pid() {
        // Given: a session claiming a nonexistent PID
        let mut state = SessionState::new(
            "20260511000010".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        // Use a very large PID that won't exist on any reasonable system
        state.runner_pid = Some(999_999_999);
        state.runner_started_at = Some(1);

        // When/Then: is_runner_alive returns false (process doesn't exist)
        assert!(!state.is_runner_alive());
    }

    // -----------------------------------------------------------------------
    // SessionManager::reconcile_running_phase
    // -----------------------------------------------------------------------

    #[test]
    fn test_reconcile_running_phase_ignores_non_running() {
        // Given: a session in Completed phase
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260511000011".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Completed;
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When
        let changed = manager.reconcile_running_phase(&mut state, false);

        // Then: no change (session is not Running)
        assert!(!changed);
        assert!(matches!(state.phase, SessionPhase::Completed));
    }

    #[test]
    fn test_reconcile_running_phase_in_memory_active_skips_check() {
        // Given: a Running session that will be considered alive by in_memory_active
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260511000012".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Running;
        state.runner_pid = Some(999_999_999); // dead PID
        state.runner_started_at = Some(1);
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: in_memory_active = true (AppState says it's running here)
        let changed = manager.reconcile_running_phase(&mut state, true);

        // Then: no change — in-memory active takes priority over stale PID
        assert!(!changed);
        assert!(matches!(state.phase, SessionPhase::Running));
    }

    #[test]
    fn test_reconcile_running_phase_transitions_stale_to_suspended() {
        // Given: a Running session with stale runner info (dead PID)
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260511000013".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Running;
        state.runner_pid = Some(999_999_999);
        state.runner_started_at = Some(1);
        state.current_step = Some("implement".to_string());
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: reconcile detects stale runner with in_memory_active = false
        let changed = manager.reconcile_running_phase(&mut state, false);

        // Then: phase is changed to Suspended, runner fields are cleared
        assert!(changed);
        assert!(
            matches!(state.phase, SessionPhase::Suspended),
            "expected Suspended, got {:?}",
            state.phase
        );
        assert!(state.runner_pid.is_none());
        assert!(state.runner_started_at.is_none());
        // current_step is preserved (allowing resume from same step)
        assert_eq!(state.current_step, Some("implement".to_string()));

        // And: change is persisted to disk
        let loaded = manager
            .load("20260511000013")
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(matches!(loaded.phase, SessionPhase::Suspended));
    }

    #[test]
    fn test_reconcile_running_phase_idempotent_after_transition() {
        // Given: a session already transitioned to Suspended via reconcile
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260511000014".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Running;
        state.runner_pid = Some(999_999_999);
        state.runner_started_at = Some(1);
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // First reconcile: stale → Suspended
        let changed = manager.reconcile_running_phase(&mut state, false);
        assert!(changed);

        // When: calling reconcile again on the already-Suspended session
        let changed_again = manager.reconcile_running_phase(&mut state, false);

        // Then: no change (already Suspended, not Running)
        assert!(!changed_again);
        assert!(matches!(state.phase, SessionPhase::Suspended));
    }

    #[test]
    fn test_reconcile_running_phase_no_runner_info_considered_stale() {
        // Given: a Running session with no runner info (old format)
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let mut state = SessionState::new(
            "20260511000015".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        state.phase = SessionPhase::Running;
        // runner_pid and runner_started_at are None (old format)
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When
        let changed = manager.reconcile_running_phase(&mut state, false);

        // Then: stale → Suspended (old sessions without PID info are conservatively stale)
        assert!(changed);
        assert!(matches!(state.phase, SessionPhase::Suspended));
    }

    // -----------------------------------------------------------------------
    // reset_to_planned clears runner fields
    // -----------------------------------------------------------------------

    #[test]
    fn test_reset_to_planned_clears_runner_fields() {
        // Given: a Running session with runner info set
        let mut s = SessionState::new(
            "20260511000016".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        s.phase = SessionPhase::Running;
        s.runner_pid = Some(12345);
        s.runner_started_at = Some(1_700_000_000);

        // When
        s.reset_to_planned();

        // Then: runner fields are cleared, preventing stale PID carry-over on re-run
        assert!(matches!(s.phase, SessionPhase::Planned));
        assert!(s.runner_pid.is_none());
        assert!(s.runner_started_at.is_none());
    }

    // -----------------------------------------------------------------------
    // SessionPhase::Draft -- basic properties
    // -----------------------------------------------------------------------

    #[test]
    fn test_draft_phase_label() {
        // Given: Draft phase
        let phase = SessionPhase::Draft;

        // When
        let label = phase.label();

        // Then: returns "Draft"
        assert_eq!(label, "Draft");
    }

    #[test]
    fn test_draft_is_not_runnable() {
        // Given: Draft phase
        let phase = SessionPhase::Draft;

        // When / Then: Draft is not runnable — planning has not been started
        assert!(
            !phase.is_runnable(),
            "Draft should NOT be runnable (no plan exists yet)"
        );
    }

    #[test]
    fn test_draft_serialize_deserialize_roundtrip() {
        // Given: save a session with Draft phase
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260523100000".to_string();
        let mut state = SessionState::new(
            id.clone(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "my draft task".to_string(),
        );
        state.phase = SessionPhase::Draft;
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        // When: reloading from disk
        let loaded = manager.load(&id).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the phase is correctly restored as Draft
        assert!(
            matches!(loaded.phase, SessionPhase::Draft),
            "loaded phase should be Draft after roundtrip, got {:?}",
            loaded.phase
        );
        assert_eq!(loaded.input, "my draft task");
    }

    #[test]
    fn test_pending_excludes_draft() {
        // Given: sessions in Draft, Planned, and Completed phases
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        let mut draft = SessionState::new(
            "20260523110000".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "draft-task".to_string(),
        );
        draft.phase = SessionPhase::Draft;
        manager.create(&draft).unwrap_or_else(|e| panic!("{e:?}"));

        let mut planned = SessionState::new(
            "20260523110001".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "planned-task".to_string(),
        );
        planned.phase = SessionPhase::Planned;
        manager.create(&planned).unwrap_or_else(|e| panic!("{e:?}"));

        let mut completed = SessionState::new(
            "20260523110002".to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "completed-task".to_string(),
        );
        completed.phase = SessionPhase::Completed;
        manager
            .create(&completed)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: calling pending()
        let pending = manager.pending().unwrap_or_else(|e| panic!("{e:?}"));

        // Then: Draft is not in pending; Planned is
        let ids: Vec<&str> = pending.iter().map(|s| s.id.as_str()).collect();
        assert!(
            !ids.contains(&"20260523110000"),
            "Draft should NOT be in pending: {ids:?}"
        );
        assert!(
            ids.contains(&"20260523110001"),
            "Planned should be in pending: {ids:?}"
        );
        assert!(
            !ids.contains(&"20260523110002"),
            "Completed should NOT be in pending: {ids:?}"
        );
    }

    #[test]
    fn test_pending_excludes_exec_sessions_but_keeps_explicitly_runnable_sessions() {
        // Given: runnable sessions, one of which was created by exec
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        for (id, phase, exec) in [
            ("20260523115000", SessionPhase::Planned, true),
            ("20260523115001", SessionPhase::Planned, false),
            ("20260523115002", SessionPhase::Suspended, true),
            (
                "20260523115003",
                SessionPhase::Failed("err".to_string()),
                false,
            ),
        ] {
            let mut session = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            session.phase = phase;
            session.exec = exec;
            manager.create(&session).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // When: asking for automatically pending sessions
        let pending = manager.pending().unwrap_or_else(|e| panic!("{e:?}"));
        let ids: Vec<&str> = pending.iter().map(|s| s.id.as_str()).collect();

        // Then: exec sessions are excluded while ordinary runnable sessions remain
        assert!(!ids.contains(&"20260523115000"));
        assert!(!ids.contains(&"20260523115002"));
        assert!(ids.contains(&"20260523115001"));
        assert!(ids.contains(&"20260523115003"));
    }

    #[test]
    fn test_run_all_candidates_excludes_exec_sessions() {
        // Given: Planned and Suspended sessions, including exec sessions
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        for (id, phase, exec) in [
            ("20260523116000", SessionPhase::Planned, true),
            ("20260523116001", SessionPhase::Suspended, true),
            ("20260523116002", SessionPhase::Planned, false),
            ("20260523116003", SessionPhase::Suspended, false),
        ] {
            let mut session = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            session.phase = phase;
            session.exec = exec;
            manager.create(&session).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // When: asking for sessions selected by run --all
        let candidates = manager
            .run_all_candidates()
            .unwrap_or_else(|e| panic!("{e:?}"));
        let ids: Vec<&str> = candidates.iter().map(|s| s.id.as_str()).collect();

        // Then: only non-exec Planned/Suspended sessions are returned
        assert_eq!(ids, vec!["20260523116002", "20260523116003"]);
    }

    #[test]
    fn test_exec_flag_defaults_false_and_roundtrips_true() {
        // Given: a newly created ordinary session
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let id = "20260523117000";
        let session = SessionState::new(
            id.to_string(),
            PathBuf::from("/repo"),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        manager.create(&session).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: ordinary sessions are not exec sessions
        assert!(!manager.load(id).unwrap_or_else(|e| panic!("{e:?}")).exec);

        // When: an exec session is marked
        let mut exec = manager.load(id).unwrap_or_else(|e| panic!("{e:?}"));
        exec.exec = true;
        manager.save(&exec).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the flag remains true after loading and saving
        assert!(manager.load(id).unwrap_or_else(|e| panic!("{e:?}")).exec);
    }

    #[test]
    fn test_session_state_remains_compatible_with_legacy_json() {
        // Given: a legacy state JSON without newer optional fields
        let json = r#"{
            "id": "20260523117001",
            "base_dir": "/repo",
            "phase": "Planned",
            "config": {"kind": "file", "path": "/repo/cruise.yaml"},
            "input": "old task",
            "current_step": null,
            "created_at": "2026-05-23T00:00:00Z",
            "completed_at": null,
            "worktree_path": null,
            "worktree_branch": null
        }"#;

        // When: deserializing the old state and serializing it with the new schema
        let session: SessionState = serde_json::from_str(json).unwrap_or_else(|e| panic!("{e:?}"));
        let serialized = serde_json::to_value(session).unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the legacy state still round-trips successfully
        assert_eq!(serialized["id"], "20260523117001");
    }

    #[test]
    fn test_run_all_candidates_excludes_draft() {
        // Given: sessions in Draft, Planned, and Suspended phases
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());

        for (id, phase) in [
            ("20260523120000", SessionPhase::Draft),
            ("20260523120001", SessionPhase::Planned),
            ("20260523120002", SessionPhase::Suspended),
        ] {
            let mut s = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            s.phase = phase;
            manager.create(&s).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // When: calling run_all_candidates()
        let candidates = manager
            .run_all_candidates()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: Draft is excluded; Planned and Suspended are included
        let ids: Vec<&str> = candidates.iter().map(|s| s.id.as_str()).collect();
        assert!(
            !ids.contains(&"20260523120000"),
            "Draft should NOT be a run_all candidate: {ids:?}"
        );
        assert!(
            ids.contains(&"20260523120001"),
            "Planned should be a run_all candidate: {ids:?}"
        );
        assert!(
            ids.contains(&"20260523120002"),
            "Suspended should be a run_all candidate: {ids:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "the cleanup matrix covers all retention categories"
    )]
    fn test_cleanup_by_pr_status_removes_no_pr_terminal_sessions_without_gh() {
        // Given: disposable no-PR sessions and resumable or plan-backed sessions
        use std::os::unix::fs::PermissionsExt;

        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let gh_log = tmp.path().join("gh.log");
        let gh = bin_dir.join("gh");
        std::fs::write(
            &gh,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf 'OPEN\\n'\n",
                gh_log.display()
            ),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let mut permissions = std::fs::metadata(&gh)
            .unwrap_or_else(|e| panic!("{e:?}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&gh, permissions).unwrap_or_else(|e| panic!("{e:?}"));
        let mut paths = vec![bin_dir.clone()];
        if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path));
        }
        let _path_guard = crate::test_support::EnvGuard::set(
            "PATH",
            std::env::join_paths(paths).unwrap_or_else(|e| panic!("{e:?}")),
        );

        let create = |id: &str, phase: SessionPhase, exec: bool, mode: WorkspaceMode| {
            let mut session = SessionState::new(
                id.to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            session.phase = phase;
            session.workspace_mode = mode;
            session.exec = exec;
            manager.create(&session).unwrap_or_else(|e| panic!("{e:?}"));
        };
        create(
            "cleanup-exec-completed",
            SessionPhase::Completed,
            true,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-exec-failed",
            SessionPhase::Failed("err".to_string()),
            true,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-exec-suspended",
            SessionPhase::Suspended,
            true,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-exec-running",
            SessionPhase::Running,
            true,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-legacy-completed",
            SessionPhase::Completed,
            false,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-legacy-failed",
            SessionPhase::Failed("err".to_string()),
            false,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-planned-empty",
            SessionPhase::Planned,
            false,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-planned-nonempty",
            SessionPhase::Planned,
            false,
            WorkspaceMode::CurrentBranch,
        );
        create(
            "cleanup-planned-worktree",
            SessionPhase::Planned,
            false,
            WorkspaceMode::Worktree,
        );
        create(
            "cleanup-open-pr",
            SessionPhase::Completed,
            false,
            WorkspaceMode::Worktree,
        );
        let mut open_pr = manager
            .load("cleanup-open-pr")
            .unwrap_or_else(|e| panic!("{e:?}"));
        open_pr.pr_url = Some("https://github.com/o/r/pull/1".to_string());
        manager.save(&open_pr).unwrap_or_else(|e| panic!("{e:?}"));
        let mut planned_in_progress = manager
            .load("cleanup-planned-nonempty")
            .unwrap_or_else(|e| panic!("{e:?}"));
        planned_in_progress.current_step = Some("step".to_string());
        manager
            .save(&planned_in_progress)
            .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(
            manager
                .sessions_dir()
                .join("cleanup-planned-empty")
                .join("plan.md"),
            "",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(
            manager
                .sessions_dir()
                .join("cleanup-planned-nonempty")
                .join("plan.md"),
            "# plan",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(
            manager
                .sessions_dir()
                .join("cleanup-planned-worktree")
                .join("plan.md"),
            "",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        // When: clean evaluates sessions
        let report = manager
            .cleanup_by_pr_status()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: disposable no-PR sessions are removed, without a gh call for them
        assert_eq!(report.deleted, 4);
        assert_eq!(report.no_pr_deleted, 4);
        for id in [
            "cleanup-exec-completed",
            "cleanup-legacy-completed",
            "cleanup-legacy-failed",
            "cleanup-planned-empty",
        ] {
            assert!(
                !manager.sessions_dir().join(id).exists(),
                "{id} should be deleted"
            );
        }
        for id in [
            "cleanup-exec-failed",
            "cleanup-exec-suspended",
            "cleanup-exec-running",
            "cleanup-planned-nonempty",
            "cleanup-planned-worktree",
            "cleanup-open-pr",
        ] {
            assert!(
                manager.sessions_dir().join(id).exists(),
                "{id} should be retained"
            );
        }
        let gh_calls = std::fs::read_to_string(&gh_log).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            gh_calls.lines().count(),
            1,
            "only the PR-backed session needs gh"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_cleanup_by_pr_status_uses_forge_cli_output() {
        // Given: fake gh/glab binaries returning canned states per URL
        use std::os::unix::fs::PermissionsExt;

        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(tmp.path().to_path_buf());
        let bin_dir = tmp.path().join("bin");
        std::fs::create_dir_all(&bin_dir).unwrap_or_else(|e| panic!("{e:?}"));
        let write_bin = |name: &str, script: &str| {
            let path = bin_dir.join(name);
            std::fs::write(&path, script).unwrap_or_else(|e| panic!("{e:?}"));
            let mut permissions = std::fs::metadata(&path)
                .unwrap_or_else(|e| panic!("{e:?}"))
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).unwrap_or_else(|e| panic!("{e:?}"));
        };
        write_bin(
            "glab",
            "#!/bin/sh\ncase \"$*\" in\n*/mr/opened*) echo '{\"state\":\"opened\"}';;\n*/mr/closed*) echo '{\"state\":\"closed\"}';;\n*/mr/merged*) echo '{\"state\":\"merged\"}';;\n*/mr/badjson*) echo 'not json';;\n*) exit 1;;\nesac\n",
        );
        write_bin(
            "gh",
            "#!/bin/sh\ncase \"$*\" in\n*/pull/1*) echo MERGED;;\n*) echo OPEN;;\nesac\n",
        );
        let mut paths = vec![bin_dir.clone()];
        if let Some(path) = std::env::var_os("PATH") {
            paths.extend(std::env::split_paths(&path));
        }
        let _path_guard = crate::test_support::EnvGuard::set(
            "PATH",
            std::env::join_paths(paths).unwrap_or_else(|e| panic!("{e:?}")),
        );
        let cases = [
            (
                "fc-opened",
                "https://gitlab.com/g/p/-/merge_requests/1?/mr/opened",
                false,
            ),
            (
                "fc-closed",
                "https://gitlab.com/g/p/-/merge_requests/2?/mr/closed",
                true,
            ),
            (
                "fc-merged",
                "https://gitlab.com/g/p/-/merge_requests/3?/mr/merged",
                true,
            ),
            (
                "fc-badjson",
                "https://gitlab.com/g/p/-/merge_requests/4?/mr/badjson",
                false,
            ),
            (
                "fc-fail",
                "https://gitlab.com/g/p/-/merge_requests/5?/mr/fail",
                false,
            ),
            ("fc-gh-merged", "https://github.com/o/r/pull/1", true),
            ("fc-gh-open", "https://github.com/o/r/pull/2", false),
        ];
        for (id, url, _) in &cases {
            let mut session = SessionState::new(
                (*id).to_string(),
                PathBuf::from("/repo"),
                crate::session_config::SessionConfigRef::File {
                    path: std::path::PathBuf::from("cruise.yaml"),
                },
                "task".to_string(),
            );
            session.phase = SessionPhase::Completed;
            session.workspace_mode = WorkspaceMode::Worktree;
            session.pr_url = Some((*url).to_string());
            manager.create(&session).unwrap_or_else(|e| panic!("{e:?}"));
        }

        // When: clean evaluates sessions
        let report = manager
            .cleanup_by_pr_status()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only closed/merged sessions are deleted
        for (id, _, deleted) in &cases {
            assert_eq!(
                !manager.sessions_dir().join(id).exists(),
                *deleted,
                "{id} deletion mismatch"
            );
        }
        assert_eq!(report.deleted, 3);
        assert_eq!(report.skipped, 4);
    }

    #[test]
    fn test_cleanup_no_pr_removes_worktree_and_keeps_reset_exec_session() {
        // Given: a terminal current-branch session with a real worktree, plus
        // an exec session reset to its resumable Planned state.
        let _lock = crate::test_support::lock_process();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap_or_else(|e| panic!("{e:?}"));
        crate::test_support::init_git_repo(&repo);
        let manager = SessionManager::new(tmp.path().join("data"));
        let (worktree, _) = crate::worktree::setup_session_worktree(
            &repo,
            "cleanup-worktree",
            "task",
            &tmp.path().join("worktrees"),
            None,
            &crate::worktree::WorktreeBase::default(),
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let mut terminal = SessionState::new(
            "cleanup-worktree".to_string(),
            repo.clone(),
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        terminal.phase = SessionPhase::Completed;
        terminal.workspace_mode = WorkspaceMode::CurrentBranch;
        terminal.worktree_path = Some(worktree.path.clone());
        terminal.worktree_branch = Some(worktree.branch.clone());
        manager
            .create(&terminal)
            .unwrap_or_else(|e| panic!("{e:?}"));

        let mut reset_exec = SessionState::new(
            "cleanup-reset-exec".to_string(),
            repo,
            crate::session_config::SessionConfigRef::File {
                path: std::path::PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        reset_exec.phase = SessionPhase::Planned;
        reset_exec.workspace_mode = WorkspaceMode::CurrentBranch;
        reset_exec.exec = true;
        manager
            .create(&reset_exec)
            .unwrap_or_else(|e| panic!("{e:?}"));

        // When: clean evaluates no-PR sessions.
        let report = manager
            .cleanup_by_pr_status()
            .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the terminal session and its branch/worktree are removed, but
        // the explicitly resumable exec session remains.
        assert_eq!(report.deleted, 1);
        assert!(!worktree.path.exists());
        assert!(!manager.sessions_dir().join("cleanup-worktree").exists());
        assert!(manager.sessions_dir().join("cleanup-reset-exec").exists());
        let branches = std::process::Command::new("git")
            .args(["branch", "--list", &worktree.branch])
            .current_dir(worktree.original_dir)
            .output()
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(String::from_utf8_lossy(&branches.stdout).trim(), "");
    }

    #[test]
    fn cleanup_session_worktree_uses_repository_when_base_worktree_is_removed() {
        let _lock = crate::test_support::lock_process();
        let temp = TempDir::new().unwrap_or_else(|error| panic!("{error:?}"));
        let repo = temp.path().join("repo");
        std::fs::create_dir(&repo).unwrap_or_else(|error| panic!("{error:?}"));
        crate::test_support::init_git_repo(&repo);

        let base_dir = temp.path().join("base-worktree");
        let base_dir_arg = base_dir
            .to_str()
            .unwrap_or_else(|| panic!("base worktree path must be UTF-8"));
        crate::test_support::run_git_ok(&repo, &["worktree", "add", "--detach", base_dir_arg]);

        let (worktree, _) = crate::worktree::setup_session_worktree(
            &base_dir,
            "cleanup-missing-base",
            "task",
            &temp.path().join("worktrees"),
            None,
            &crate::worktree::WorktreeBase::default(),
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        let manager = SessionManager::new(temp.path().join("data"));
        let mut session = SessionState::new(
            "cleanup-missing-base".to_string(),
            base_dir.clone(),
            SessionConfigRef::File {
                path: PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        session.workspace_mode = WorkspaceMode::Worktree;
        session.worktree_path = Some(worktree.path.clone());
        session.worktree_branch = Some(worktree.branch.clone());
        manager
            .create(&session)
            .unwrap_or_else(|error| panic!("{error:?}"));

        crate::test_support::run_git_ok(&repo, &["worktree", "remove", "--force", base_dir_arg]);
        assert!(!base_dir.exists());

        manager
            .cleanup_session_workspace(&session)
            .unwrap_or_else(|error| panic!("{error:?}"));
        manager
            .delete(&session.id)
            .unwrap_or_else(|error| panic!("{error:?}"));

        assert!(!worktree.path.exists());
        let branches = std::process::Command::new("git")
            .args(["branch", "--list", worktree.branch.as_str()])
            .current_dir(&repo)
            .output()
            .unwrap_or_else(|error| panic!("{error:?}"));
        assert!(branches.status.success());
        assert_eq!(String::from_utf8_lossy(&branches.stdout).trim(), "");
        assert!(!manager.sessions_dir().join(&session.id).exists());
    }

    #[test]
    fn cleanup_session_workspace_skips_when_base_and_worktree_are_missing() {
        let temp = TempDir::new().unwrap_or_else(|error| panic!("{error:?}"));
        let manager = SessionManager::new(temp.path().join("data"));
        let id = "cleanup-no-workspace";
        let mut session = SessionState::new(
            id.to_string(),
            temp.path().join("missing-base"),
            SessionConfigRef::File {
                path: PathBuf::from("cruise.yaml"),
            },
            "task".to_string(),
        );
        session.workspace_mode = WorkspaceMode::Worktree;
        session.worktree_path = Some(temp.path().join("missing-worktree"));
        session.worktree_branch = Some("cruise/cleanup-no-workspace".to_string());
        manager
            .create(&session)
            .unwrap_or_else(|error| panic!("{error:?}"));

        manager
            .cleanup_session_workspace(&session)
            .unwrap_or_else(|error| panic!("{error:?}"));
        manager
            .delete(id)
            .unwrap_or_else(|error| panic!("{error:?}"));

        assert!(!manager.sessions_dir().join(id).exists());
    }
    #[test]
    fn test_input_as_plan_accepts_image_only_session() {
        let mut state = SessionState::new_draft(
            "20260830000001".to_string(),
            PathBuf::from("/tmp/repo"),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            String::new(),
        );
        state.attachments.push(PathBuf::from("image.png"));

        state.use_input_as_plan().unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(state.phase, SessionPhase::Planned);
        assert!(!state.awaiting_input);
    }

    fn input_as_plan_state(input: &str) -> SessionState {
        SessionState::new_draft(
            "20260830000002".to_string(),
            PathBuf::from("/tmp/repo"),
            crate::session_config::SessionConfigRef::BuiltinSnapshot { name: None },
            input.to_string(),
        )
    }

    fn write_plan(state: &SessionState, dir: &Path, content: &str) {
        let path = state.plan_path(dir);
        std::fs::create_dir_all(path.parent().unwrap_or_else(|| panic!("no parent")))
            .unwrap_or_else(|e| panic!("{e}"));
        std::fs::write(path, content).unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn test_use_input_as_plan_clears_input_and_sets_flag() {
        let mut state = input_as_plan_state("a very long task");

        state.use_input_as_plan().unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(state.input, "");
        assert!(state.input_as_plan);
    }

    #[test]
    fn test_use_input_as_plan_rejected_phase_keeps_input() {
        let mut state = input_as_plan_state("task");
        state.phase = SessionPhase::Planned;

        assert!(state.use_input_as_plan().is_err());

        assert_eq!(state.input, "task");
        assert!(!state.input_as_plan);
    }

    #[test]
    fn test_input_as_plan_state_json_keeps_empty_input_key() {
        let mut state = input_as_plan_state("task");
        state.use_input_as_plan().unwrap_or_else(|e| panic!("{e}"));

        let json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&state).unwrap_or_else(|e| panic!("{e}")))
                .unwrap_or_else(|e| panic!("{e}"));

        assert_eq!(json["input"], serde_json::json!(""));
        assert_eq!(json["input_as_plan"], serde_json::json!(true));
    }

    #[test]
    fn test_state_json_without_input_as_plan_loads_as_false() {
        let state = input_as_plan_state("task");
        let mut json: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&state).unwrap_or_else(|e| panic!("{e}")))
                .unwrap_or_else(|e| panic!("{e}"));
        json.as_object_mut()
            .unwrap_or_else(|| panic!("object"))
            .remove("input_as_plan");

        let loaded: SessionState = serde_json::from_value(json).unwrap_or_else(|e| panic!("{e}"));

        assert!(!loaded.input_as_plan);
        assert_eq!(loaded.input, "task");
    }

    #[test]
    fn test_template_input_returns_plan_md_when_flag_set() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut state = input_as_plan_state("");
        state.input_as_plan = true;
        write_plan(&state, tmp.path(), "the task text from plan");

        assert_eq!(state.template_input(tmp.path()), "the task text from plan");
    }

    #[test]
    fn test_template_input_ignores_plan_md_when_flag_unset() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut state = input_as_plan_state("");
        state.attachments.push(PathBuf::from("image.png"));
        write_plan(&state, tmp.path(), "# generated plan");

        let value = state.template_input(tmp.path());

        assert_eq!(value, state.input_with_attachments());
        assert!(!value.contains("generated plan"));
    }

    #[test]
    fn test_template_input_falls_back_when_plan_md_missing() {
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut state = input_as_plan_state("original");
        state.input_as_plan = true;

        assert_eq!(
            state.template_input(tmp.path()),
            state.input_with_attachments()
        );
    }

    #[test]
    fn test_input_or_title_prefers_non_blank_input() {
        let mut state = input_as_plan_state("the input");
        state.title = Some("the title".to_string());

        assert_eq!(state.input_or_title(), "the input");
    }

    #[test]
    fn test_input_or_title_uses_trimmed_title_when_input_blank() {
        let mut state = input_as_plan_state("   ");
        state.title = Some("  the title  ".to_string());

        assert_eq!(state.input_or_title(), "the title");
    }

    #[test]
    fn test_input_or_title_returns_input_when_no_title() {
        let mut state = input_as_plan_state("");
        state.title = Some("  ".to_string());

        assert_eq!(state.input_or_title(), "");
    }

    #[test]
    fn test_file_session_load_config_applies_live_project_defaults() {
        let _lock = crate::test_support::lock_process();
        let home = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let _env = crate::test_support::set_fake_home(home.path());
        let project = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let workflow = project.path().join("flow.yaml");
        std::fs::write(
            &workflow,
            "command: [echo]\nsteps:\n  main:\n    command: echo\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(home.path().join("cruise-data"));
        let state = SessionState::new(
            "20261019000001".to_string(),
            project.path().to_path_buf(),
            SessionConfigRef::File { path: workflow },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));

        let before = manager
            .load_config(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!before.steps.contains_key("pre/setup"));

        std::fs::create_dir_all(project.path().join(".cruise")).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(
            project.path().join(".cruise/default.yaml"),
            "pre_steps:\n  setup:\n    command: echo setup\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        let after = manager
            .load_config(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            after.steps.keys().next().map(String::as_str),
            Some("pre/setup")
        );
    }

    #[test]
    fn test_snapshot_session_load_config_ignores_later_defaults_changes() {
        let _lock = crate::test_support::lock_process();
        let home = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let _env = crate::test_support::set_fake_home(home.path());
        let project = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let manager = SessionManager::new(home.path().join("cruise-data"));
        let state = SessionState::new(
            "20261019000002".to_string(),
            project.path().to_path_buf(),
            SessionConfigRef::BuiltinSnapshot { name: None },
            "task".to_string(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(
            manager.sessions_dir().join(&state.id).join("config.yaml"),
            "command: [echo]\nsteps:\n  main:\n    command: echo\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::create_dir_all(project.path().join(".cruise")).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(
            project.path().join(".cruise/default.yaml"),
            "pre_steps:\n  setup:\n    command: echo setup\n",
        )
        .unwrap_or_else(|e| panic!("{e:?}"));

        let config = manager
            .load_config(&state)
            .unwrap_or_else(|e| panic!("{e:?}"));
        let keys: Vec<&str> = config.steps.keys().map(String::as_str).collect();
        assert_eq!(keys, ["main"]);
    }
}
