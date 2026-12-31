use clap::{Parser, Subcommand, ValueEnum};

pub(crate) const DEFAULT_RATE_LIMIT_RETRIES: usize = 5;
pub(crate) const PLAN_STDIN_SENTINEL: &str = "stdin";

#[derive(Parser, Debug)]
#[command(
    name = "cruise",
    bin_name = "cruise",
    version,
    about = "YAML-driven coding agent workflow orchestrator",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Create a plan in the background and return immediately.
    ///
    /// Pass `stdin` to read the task description from piped stdin explicitly.
    #[arg(long, value_name = "INPUT", conflicts_with = "input")]
    pub plan: Option<String>,
    /// Use the input directly as the plan, skipping LLM-based plan generation.
    #[arg(long)]
    pub skip_planning: bool,

    /// Ignore `force_exec: true` in the workflow config and plan as usual.
    #[arg(long)]
    pub no_force_exec: bool,

    /// Repository (owner/repository, group/sub/project, or full URL; GitHub or GitLab) to clone into a temporary
    /// directory for planning and execution. The clone is removed after
    /// the plan is approved and again after the PR has been created.
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: Option<String>,

    /// Attach an image file (png/jpg/jpeg/webp/gif) to the planning input.
    /// Forwarded to the `plan` subcommand. Can be repeated.
    #[arg(long = "image", value_name = "PATH")]
    pub images: Vec<String>,

    /// Set workflow flags. Bare names enable; NAME=off disables. Can be repeated.
    #[arg(long = "flag", short = 'f', value_name = "NAME[=on|off]", value_delimiter = ',', value_parser = crate::flags::parse_assignment)]
    pub flags: Vec<(String, bool)>,

    /// Trust this session's working directory without recording it (for CI and
    /// throwaway checkouts). Kept with the session, so resuming it still applies.
    #[arg(long)]
    pub trust_workspace: bool,

    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Initial input (legacy: positional input without a subcommand uses `plan`).
    #[arg(conflicts_with = "plan")]
    pub input: Option<String>,
}

#[cfg(test)]
mod issue_entrypoint_tests {
    use super::{Cli, Commands};
    use clap::Parser;

    #[test]
    fn plan_issue_accepts_optional_additional_instructions() {
        for input in [None, Some("focus on tests")] {
            let mut args = vec!["cruise", "plan", "--issue", "12"];
            if let Some(input) = input {
                args.push(input);
            }
            let cli =
                Cli::try_parse_from(args).unwrap_or_else(|error| panic!("plan --issue: {error}"));
            let Some(Commands::Plan(plan)) = cli.command else {
                panic!("expected plan command");
            };
            assert_eq!(plan.input.as_deref(), input);
        }
    }

    #[test]
    fn draft_issue_accepts_optional_additional_instructions() {
        for input in [None, Some("focus on tests")] {
            let mut args = vec!["cruise", "draft", "--issue", "12"];
            if let Some(input) = input {
                args.push(input);
            }
            let cli =
                Cli::try_parse_from(args).unwrap_or_else(|error| panic!("draft --issue: {error}"));
            let Some(Commands::Draft(draft)) = cli.command else {
                panic!("expected draft command");
            };
            assert_eq!(draft.input.as_deref(), input);
        }
    }

    #[test]
    fn issue_flag_rejects_zero_and_non_numbers() {
        for command in ["plan", "draft"] {
            for number in ["0", "-1", "abc", "18446744073709551616"] {
                assert!(
                    Cli::try_parse_from(["cruise", command, "--issue", number]).is_err(),
                    "{command} accepted invalid issue number {number}"
                );
            }
        }
    }

    #[test]
    fn root_issue_inputs_are_forwarded_verbatim_and_exec_does_not_accept_issue_flag() {
        let positional = Cli::try_parse_from(["cruise", "#12\nextra"])
            .unwrap_or_else(|error| panic!("parse root issue input: {error}"));
        assert_eq!(positional.input.as_deref(), Some("#12\nextra"));
        let background = Cli::try_parse_from(["cruise", "--plan", "#12\nextra"])
            .unwrap_or_else(|error| panic!("parse background issue input: {error}"));
        assert_eq!(background.plan.as_deref(), Some("#12\nextra"));
        assert!(Cli::try_parse_from(["cruise", "exec", "--issue", "12"]).is_err());
    }
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Create an implementation plan for a task.
    Plan(PlanArgs),
    /// Save a task description as a draft, without generating a plan.
    Draft(DraftArgs),
    /// Execute a planned session.
    Run(RunArgs),
    /// Send an instruction to a running session.
    Tell(TellArgs),
    /// Fix the Quint model instead of the code after the final check found mismatches.
    FixModel {
        /// Session ID from `cruise list`.
        session_id: String,
    },
    /// List and manage sessions interactively.
    List(ListArgs),
    /// Discuss and manage repository goals.
    Manager(ManagerArgs),
    /// Show the changes in a session branch and worktree.
    Diff(DiffArgs),
    /// Remove sessions with closed/merged PRs.
    Clean(CleanArgs),
    /// Summarize locally recorded provider usage.
    Usage(crate::usage_cmd::UsageArgs),
    /// Show or update application config (`~/.config/cruise/config.json` or `~/.config/cruise/config.yaml`).
    Config(ConfigArgs),
    /// Execute the workflow config directly in the current directory (no plan, no worktree, no PR).
    Exec(ExecArgs),
    /// Run a cruise command on a remote host through OpenSSH.
    Ssh(SshArgs),
    /// Allow programs to start in a directory that holds AI-tool settings.
    Trust(TrustArgs),
    /// Start, stop, restart, and inspect the resident daemon.
    Daemon(DaemonArgs),
    /// Print the `WebUI` login URL; optionally open it in the browser.
    Webui(WebuiArgs),
    /// Update Cruise itself or inspect an in-progress update.
    Update(UpdateArgs),
    /// Install the latest stable provider CLI or inspect provider status.
    Install(InstallArgs),
    /// List, eject, generate, and install workflows.
    #[command(subcommand)]
    Workflow(WorkflowCommand),
    /// Operate the experimental `MicroVM` runner: doctor, build-image, status, reap, allow, network, close.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    Microvm(MicrovmArgs),
    /// Show UI end-to-end testing policies.
    #[command(subcommand)]
    Docs(DocsCommand),
    #[command(hide = true)]
    Internal(InternalArgs),
    /// Removed MCP bridge, kept so stale jcode registrations fail instead of planning.
    #[command(name = "mcp-bridge", hide = true, disable_help_flag = true)]
    McpBridge(LegacyMcpBridgeArgs),
}

#[derive(Parser, Debug)]
pub struct ManagerArgs {
    #[command(subcommand)]
    pub command: Option<ManagerCommand>,
}

#[derive(Subcommand, Debug)]
pub enum ManagerCommand {
    /// Show the repository's Manager snapshot.
    Status {
        /// Print the snapshot as JSON for scripts.
        #[arg(long)]
        json: bool,
    },
    /// Send a message to Manager.
    Say {
        /// Message text. Read from the terminal or piped stdin when omitted.
        text: Option<String>,
        /// Print the turn ID and return without waiting for the reply.
        #[arg(long)]
        no_wait: bool,
        /// Attach a local PNG, JPEG, GIF, or WebP. Repeat to attach more.
        #[arg(long, value_name = "FILE")]
        image: Vec<std::path::PathBuf>,
        /// Explicitly retry a saved image turn that never started.
        #[arg(long, value_name = "TURN", conflicts_with_all = ["text", "image"])]
        retry_image_turn: Option<String>,
    },
    /// Draft a goal proposal for review.
    Propose {
        /// Print the turn ID and return without waiting for the proposal.
        #[arg(long)]
        no_wait: bool,
    },
    /// Attach a source session's approved Quint model to one task in the pending preview.
    BindQuint {
        /// Exact destination task ID from the proposal.
        task: String,
        /// Source Cruise session ID, not a file path.
        source_session: String,
        /// Exact pending proposal revision before the attachment.
        #[arg(long)]
        revision: u64,
    },
    /// Review and approve a goal proposal.
    Approve(ManagerApprovalArgs),
    /// Pause a goal.
    Pause {
        /// Goal ID from `cruise manager status`.
        goal: String,
    },
    /// Resume a goal or continue an existing task attempt.
    Resume {
        /// Goal ID from `cruise manager status`.
        goal: String,
        /// Continue this task's latest failed or suspended attempt in its worktree.
        task: Option<String>,
    },
    /// Retry a goal or start a fresh task attempt.
    Retry {
        /// Goal ID. Without TASK, retry blocked verification or a proven GitHub title rejection.
        goal: String,
        /// Reserve a fresh attempt for this task.
        task: Option<String>,
    },
    /// Answer a pending goal prompt.
    Answer {
        /// Goal ID from `cruise manager status`.
        goal: String,
        /// Prompt request ID from `cruise manager status`.
        prompt: String,
        /// Answer text for an Ask prompt. Prompted on a terminal when omitted.
        #[arg(conflicts_with_all = ["choice", "option_text"])]
        text: Option<String>,
        /// Exact Option label to select outside a terminal.
        #[arg(long, value_name = "LABEL")]
        choice: Option<String>,
        /// Text for an Option choice that requires text input.
        #[arg(long = "text", requires = "choice", value_name = "TEXT")]
        option_text: Option<String>,
    },
    /// Preview a correction to an approved goal without authorizing it.
    Corrective(ManagerCorrectiveArgs),
    /// Review and approve a corrective preview.
    ApproveCorrective {
        /// Goal ID from `cruise manager status`.
        goal: String,
        #[command(flatten)]
        approval: ManagerApprovalArgs,
    },
}

#[derive(Parser, Debug)]
pub struct ManagerApprovalArgs {
    /// Require this exact revision.
    #[arg(long, value_name = "N")]
    pub revision: Option<u64>,
    /// Explicitly approve without prompting. Requires --revision outside a terminal.
    #[arg(long)]
    pub yes: bool,
}

#[derive(Parser, Debug)]
pub struct ManagerCorrectiveArgs {
    /// Goal ID from `cruise manager status`.
    pub goal: String,
    /// New task ID for corrective work, or the existing task for --resume and --evidence.
    #[arg(required_unless_present_any = ["amend", "retarget"])]
    pub task: Option<String>,
    /// Instructions for the task or for --resume. Read from the terminal or piped stdin when omitted.
    #[arg(long, value_name = "TEXT")]
    pub instructions: Option<String>,
    /// Amend criterion or task wording with the JSON edits in FILE. The original proposal is kept.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["task", "instructions", "resume", "evidence"])]
    pub amend: Option<std::path::PathBuf>,
    /// Preview a fast-forward of the same remote base after a definite GitHub title rejection.
    #[arg(long, conflicts_with_all = ["task", "instructions", "amend", "resume", "evidence"])]
    pub retarget: bool,
    /// Resume TASK's failed attempt in its own worktree with the instructions.
    #[arg(long, conflicts_with = "evidence")]
    pub resume: bool,
    /// Resolve TASK without a change if every approved check of the criteria passes at the Goal tip.
    #[arg(long, conflicts_with = "instructions", requires_all = ["criterion", "path"])]
    pub evidence: bool,
    /// With --evidence: a criterion the tip already satisfies. All of its approved checks run. Repeatable.
    #[arg(long, value_name = "ID", requires = "evidence")]
    pub criterion: Vec<String>,
    /// With --evidence: a reviewed file whose blob at the Goal tip is recorded. Repeatable.
    #[arg(long, value_name = "PATH", requires = "evidence")]
    pub path: Vec<String>,
}

#[derive(Parser, Debug)]
pub struct TellArgs {
    pub session_id: String,
    pub instruction: Option<String>,
    #[arg(long, conflicts_with = "instruction")]
    pub log: bool,
    #[arg(long, hide = true, default_value = "cli", value_parser = ["cli", "github"])]
    pub origin: String,
    #[arg(long, hide = true)]
    pub dedupe_key: Option<String>,
}

#[derive(Parser, Debug)]
pub struct LegacyMcpBridgeArgs {
    /// Arguments of the removed bridge, ignored.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
    pub ignored: Vec<String>,
}

#[derive(Subcommand, Debug)]
pub enum WorkflowCommand {
    /// List the built-in workflows and installed workflow packages.
    List,
    /// Copy a built-in workflow so it can be edited.
    Eject(WorkflowEjectArgs),
    /// Generate a new workflow YAML file from a description using the configured backend.
    Generate(WorkflowGenerateArgs),
    /// Start a conversation to create or revise a workflow YAML (interactive terminal only).
    Make(WorkflowMakeArgs),
    /// Validate workflow YAML without running it (static checks).
    Doctor(WorkflowDoctorArgs),
    /// Install a workflow or manifest bundle from GitHub: `owner/repo[/path][@ref]`.
    Add(WorkflowAddArgs),
    /// Remove an installed workflow package.
    Remove(WorkflowNameArgs),
    /// Update an installed workflow package to its requested ref's latest commit.
    Update(WorkflowUpdateArgs),
}

#[derive(Subcommand, Debug)]
pub enum DocsCommand {
    /// Show common UI E2E policy, or a framework-specific policy.
    E2e {
        /// Framework policy ID (see `cruise docs e2e`).
        #[arg(value_name = "FRAMEWORK")]
        framework: Option<String>,
    },
}

#[derive(Parser, Debug)]
pub struct WorkflowDoctorArgs {
    /// Workflow names or paths to inspect.
    #[arg(conflicts_with = "all")]
    pub targets: Vec<String>,
    /// Inspect local, user, and built-in workflows.
    #[arg(long)]
    pub all: bool,
    /// Emit a JSON report.
    #[arg(long)]
    pub json: bool,
    /// Treat warnings as a failing exit status.
    #[arg(long)]
    pub strict: bool,
    /// Set workflow flags for each target.
    #[arg(long = "flag", short = 'f', value_name = "NAME[=on|off]", value_delimiter = ',', value_parser = crate::flags::parse_assignment, conflicts_with = "all")]
    pub flags: Vec<(String, bool)>,
}

#[derive(Parser, Debug)]
pub struct WorkflowEjectArgs {
    /// Built-in workflow name (see `cruise workflow list`).
    pub name: String,

    /// Destination: `user` (`~/.config/cruise/workflows/`) or `project` (`./.cruise/`).
    #[arg(long, value_enum, default_value_t = EjectDestination::User)]
    pub to: EjectDestination,
}

#[derive(Parser, Debug)]
pub struct WorkflowGenerateArgs {
    /// Description of the workflow to generate.
    pub description: String,

    /// File stem for the new workflow (`<name>.yaml`).
    #[arg(long, value_parser = crate::workflow_generate::validate_name)]
    pub name: String,

    /// Save into the user workflow directory instead of `./.cruise`.
    #[arg(long)]
    pub user: bool,

    /// Backend config used for generation.
    #[arg(long)]
    pub config: Option<String>,
}

#[derive(Parser, Debug)]
pub struct WorkflowMakeArgs {
    /// Initial description of the workflow to create.
    pub description: Option<String>,
    /// File stem for the new workflow (`<name>.yaml`).
    #[arg(long, value_parser = crate::workflow_generate::validate_name)]
    pub name: String,
    /// Save into the user workflow directory instead of `./.cruise`.
    #[arg(long)]
    pub user: bool,
    /// Backend config used for generation.
    #[arg(long)]
    pub config: Option<String>,
    /// Read an existing workflow as a reference.
    #[arg(long)]
    pub from: Option<String>,
}

#[derive(Parser, Debug)]
pub struct WorkflowAddArgs {
    /// Package spec `owner/repo[/path][@ref]`; a root manifest installs its entire bundle.
    pub spec: String,
    /// Install under this name instead of the default.
    #[arg(long)]
    pub name: Option<String>,
    /// Skip the confirmation prompt (the preview is still printed).
    #[arg(long)]
    pub yes: bool,
}

#[derive(Parser, Debug)]
pub struct WorkflowNameArgs {
    /// Installed package name.
    pub name: String,
}

#[derive(Parser, Debug)]
pub struct WorkflowUpdateArgs {
    /// Installed package name.
    pub name: String,
    /// Skip the confirmation prompt (the preview is still printed).
    #[arg(long)]
    pub yes: bool,
}

#[derive(Parser, Debug)]
pub struct InternalArgs {
    #[command(subcommand)]
    pub command: InternalCommand,
}

#[cfg(all(unix, feature = "microvm-experimental"))]
#[derive(Parser, Debug)]
pub struct MicrovmArgs {
    #[command(subcommand)]
    pub command: MicrovmCommand,
}

#[cfg(all(unix, feature = "microvm-experimental"))]
#[derive(Subcommand, Debug)]
pub enum MicrovmCommand {
    /// Check the configuration, credentials, image and permissions with reads only.
    Doctor,
    /// Build the guest image with the local Docker daemon for linux/arm64.
    BuildImage {
        /// Dockerfile instructions appended to the repository's guest image Dockerfile.
        #[arg(long, value_name = "FILE")]
        append: Option<std::path::PathBuf>,
        /// Tag of the built image.
        #[arg(long, default_value = "cruise-microvm-guest:latest")]
        tag: String,
    },
    /// Show every launch on record, its cost estimate, and live VMs no record claims.
    Status,
    /// Reconcile open launches and terminate VMs the ledger owns or cannot account for.
    Reap,
    /// Allow an egress destination in the app configuration.
    Allow {
        /// Host name, or `*.` plus a domain for subdomains.
        host: String,
        /// Allow every method, not only reads.
        #[arg(long)]
        write: bool,
    },
    /// Show the effective egress rules.
    Network,
    /// Release a launch whose VM can never be confirmed. Repeat the id in --confirm.
    Close {
        /// Launch id from `cruise microvm status`.
        launch_id: String,
        /// The same launch id, typed again to confirm.
        #[arg(long, value_name = "LAUNCH_ID")]
        confirm: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum InternalCommand {
    /// Enforce this prompt's jcode pre-tool shell policy.
    JcodePreTool,
    /// Serve Cruise tools to a Devin session over stdio MCP.
    AcpTools,
    #[cfg(feature = "microvm-experimental")]
    MicrovmIsolation,
    /// Serve jcode's tool calls from a guest reached through a host command.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    MicrovmBridge(crate::microvm::bridge::BridgeArgs),
    /// Serve the bridge inside a guest.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    MicrovmGuest(crate::microvm::guest::GuestArgs),
    /// Serve the in-VM endpoint: `/identity`, the `/run` hook and one guest tunnel session.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    MicrovmServe(crate::microvm::serve::ServeArgs),
    /// Carry this process's stdio over one WebSocket to a VM endpoint.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    MicrovmConnect(crate::microvm::connect::ConnectArgs),
    /// Guest-side pack commands for a `MicroVM` run: unpack, export and tree.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    MicrovmPack(crate::microvm::pack_cmd::PackArgs),
    /// Start the guest agent in its own namespaces. Run by `microvm-serve`.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    #[command(hide = true)]
    MicrovmNamespace(crate::microvm::namespace::GuestLaunch),
    #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
    JcodeRelay {
        #[arg(long)]
        socket: std::path::PathBuf,
        #[arg(long)]
        ready: std::path::PathBuf,
        #[arg(long)]
        port: Option<u16>,
    },
    /// Serve a detached daemon instance.
    DaemonServe {
        #[arg(long)]
        instance_id: String,
        #[arg(long)]
        host: String,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long, hide = true)]
        port_implicit: bool,
        #[arg(long)]
        webui_dir: Option<std::path::PathBuf>,
    },
    /// Merge the PR base branch into the current branch.
    SyncBase {
        /// Pull request number.
        pr_number: String,
        /// Pull request URL; a GitLab merge request URL (`/-/merge_requests/`) selects `glab`.
        #[arg(long)]
        url: Option<String>,
    },
    SyncReviewHead,
    TddLedgerSnapshot,
    /// Reject a step report that lacks its mandatory shape (quality gate).
    ReportCheck {
        /// Shape the report must have.
        shape: crate::step_report::Shape,
        /// Session artifact holding the step report.
        report: String,
    },
    /// Record the working tree before a flagged UI E2E step.
    E2eBaseline {
        /// Step whose baseline is recorded.
        step: String,
    },
    /// Reject tooling changes since the baseline and stop on a blocked report.
    E2eGuard {
        /// Step whose baseline is compared.
        step: String,
        /// Session artifact holding the step report with its `E2E_STATUS:` line.
        #[arg(long)]
        report: Option<String>,
    },
    FinishConflictCommit,
    PushAfterSync,
    ClearCiFollowup,
    CaptureCiFollowup,
    FinishCiFollowup,
    RerunUnacquiredCi,
    /// Exit 1 when the next fix in a repair loop needs a premise step, 0 otherwise.
    PremiseCheck {
        /// Repair loop whose gates are checked.
        repair: crate::premise::RepairLoop,
    },
    /// Validate a premise report and record its verdicts (quality gate).
    PremiseRecord {
        /// Repair loop whose pending premise is recorded.
        repair: crate::premise::RepairLoop,
    },
    /// Reset CI premise counts after every check passed.
    PremiseCiPassed,
    /// Record the working tree before the TDD reproduce step (flag `interrogate`).
    InterrogateBaseline,
    /// Keep only reproduced behavioral worklist items (flag `interrogate`).
    InterrogateFilter,
    /// Pick the features a change touches; exit 1 when there is one to drive (flag `evidence`).
    EvidencePrepare,
    /// Validate the evidence report and bind it to the working tree (flag `evidence`).
    EvidenceValidate,
    /// After-PR: exit 1 and mark the section stale when the evidence predates the workspace.
    EvidenceRefreshCheck,
    /// After-PR: validate refreshed evidence and replace the PR/MR section.
    EvidenceRepublish,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum EjectDestination {
    User,
    Project,
}

#[derive(clap::Args, Debug)]
pub struct DaemonArgs {
    #[command(subcommand)]
    pub command: DaemonCommand,
}

#[derive(Subcommand, Debug)]
pub enum DaemonCommand {
    Start(ServeArgs),
    Stop(StopArgs),
    /// Replace the running daemon if it has no active work.
    Restart(RestartArgs),
    Status(StatusArgs),
    Serve(ServeArgs),
}

#[derive(clap::Args, Debug)]
pub struct WebuiArgs {
    /// Open the `WebUI` through a 0600 temporary redirect file.
    #[arg(short = 'o', long)]
    pub open: bool,
}

#[derive(clap::Args, Debug, Clone, Default)]
pub struct ServeArgs {
    /// Interface to bind. `WebUI` access requires the single-use login URL printed by `cruise webui`;
    /// that URL contains a five-minute nonce, never the registry API token.
    #[arg(long)]
    pub host: Option<String>,

    /// TCP port to listen on.
    #[arg(long)]
    pub port: Option<u16>,

    /// Open the `WebUI` using a private temporary HTML redirect file.
    #[arg(short = 'o', long)]
    pub open: bool,

    /// Serve templates and static files from this directory (containing
    /// `templates/` and `static/`) instead of the embedded copy; templates are
    /// re-read on every request (development: `--webui-dir webui`).
    #[arg(long, value_name = "DIR")]
    pub webui_dir: Option<std::path::PathBuf>,
}

#[derive(clap::Args, Debug)]
pub struct RestartArgs {
    #[command(flatten)]
    pub serve: ServeArgs,

    /// Restart even if this cancels active work or the daemon's status cannot be read.
    /// A daemon that another command started in the meantime is still kept.
    #[arg(long)]
    pub force: bool,
}

#[derive(clap::Args, Debug)]
pub struct StopArgs {
    #[arg(long)]
    pub force: bool,
}

#[derive(clap::Args, Debug)]
pub struct StatusArgs {
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Args, Debug)]
pub struct UpdateArgs {
    /// Display in-progress update transactions across installations without network access or changes.
    #[arg(long)]
    pub status: bool,
}

#[derive(clap::Args, Debug)]
pub struct InstallArgs {
    /// Provider to install.
    #[arg(
        value_enum,
        required_unless_present = "status",
        conflicts_with = "status"
    )]
    pub provider: Option<crate::provider_install::Provider>,
    /// Inspect providers without making changes.
    #[arg(long, conflicts_with = "force")]
    pub status: bool,
    /// Reinstall the latest version even when already present.
    #[arg(long)]
    pub force: bool,
}

#[derive(Parser, Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flags are naturally boolean"
)]
pub struct PlanArgs {
    /// Task description.
    pub input: Option<String>,

    /// Fix review threads on an existing GitHub pull request.
    #[arg(long, value_name = "NUMBER", conflicts_with_all = ["grill", "images", "issue"])]
    pub pr: Option<u64>,

    /// Use a GitHub issue as the task.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub issue: Option<u64>,

    /// Path to the workflow config file. The special value `__builtin__`
    /// selects the built-in default workflow;
    /// `builtin:<name>` selects a named built-in workflow.
    #[arg(short = 'c', long)]
    pub config: Option<String>,

    /// Print the plan step without executing it.
    #[arg(long)]
    pub dry_run: bool,
    /// Use the input directly as the plan; skip LLM-based planning.
    #[arg(long)]
    pub skip_planning: bool,

    /// Ignore `force_exec: true` in the workflow config and plan as usual.
    #[arg(long)]
    pub no_force_exec: bool,

    /// "Grill me" planning: interview you one question at a time until the design
    /// is fully pinned down, then write the plan. Requires the jcode SDK backend
    /// and an interactive terminal (errors otherwise). Conflicts with `--skip-planning`.
    #[arg(long, conflicts_with = "skip_planning")]
    pub grill: bool,

    /// Disable interactive planning tools (`submit_plan`/`update_plan`/`ask_user`)
    /// for this session, even if the workflow config has `interactive_planning: true`.
    /// The agent writes `plan.md` directly instead. Useful when using
    /// tool-incapable providers. Conflicts with `--grill`.
    #[arg(long, conflicts_with = "grill")]
    pub no_interactive_planning: bool,

    /// Repository (owner/repository, group/sub/project, or full URL; GitHub or GitLab) to clone into a temporary
    /// directory for planning and execution. The clone is removed after the
    /// plan is approved and again after the PR has been created.
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: Option<String>,

    /// Maximum number of retries per LLM call.
    ///
    /// SDK fallback policies also use this budget for retryable 4xx, 5xx and
    /// network failures and fallback switching.
    #[arg(long, default_value_t = DEFAULT_RATE_LIMIT_RETRIES)]
    pub rate_limit_retries: usize,

    /// Attach an image file (png/jpg/jpeg/webp/gif) to the planning input.
    /// Can be repeated. Images are also auto-detected when their paths are
    /// dragged onto / pasted into the interactive prompt.
    #[arg(long = "image", value_name = "PATH")]
    pub images: Vec<String>,

    /// Set workflow flags. Bare names enable; NAME=off disables. Can be repeated.
    #[arg(long = "flag", short = 'f', value_name = "NAME[=on|off]", value_delimiter = ',', value_parser = crate::flags::parse_assignment)]
    pub flags: Vec<(String, bool)>,

    /// Trust this session's working directory without recording it (for CI and
    /// throwaway checkouts). Kept with the session, so resuming it still applies.
    #[arg(long)]
    pub trust_workspace: bool,
}

#[derive(Parser, Debug)]
pub struct DraftArgs {
    /// Task description.
    pub input: Option<String>,

    /// Use a GitHub issue as the task.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
    pub issue: Option<u64>,

    /// Path to the workflow config file. The special value `__builtin__`
    /// selects the built-in default workflow, and `builtin:<name>` selects a
    /// named built-in workflow.
    #[arg(short = 'c', long)]
    pub config: Option<String>,
}

#[derive(Parser, Debug, Clone)]
#[expect(clippy::struct_excessive_bools)]
pub struct RunArgs {
    /// Session ID to execute (if omitted, picks from pending sessions).
    #[arg(conflicts_with = "all")]
    pub session: Option<String>,

    /// Run all planned or suspended sessions (live dashboard on interactive terminals for non-dry runs).
    #[arg(long)]
    pub all: bool,

    /// Maximum number of sessions executed concurrently by `--all`.
    ///
    /// Defaults to 1 (sequential execution) when omitted. Only valid
    /// together with `--all`; must be at least 1.
    #[arg(long, value_name = "N")]
    pub parallelism: Option<usize>,
    /// Maximum automatic retries per session in a batch.
    #[arg(long, value_name = "N", requires = "all", allow_hyphen_values = true)]
    pub auto_requeue_max_attempts: Option<u32>,

    /// Maximum number of times a budgeted graph transition may be traversed.
    ///
    /// Precedence: this flag, the original explicit exec value when resuming
    /// an exec, the workflow config's top-level `max_retries`, then 3.
    #[arg(long)]
    pub max_retries: Option<usize>,

    /// Maximum number of retries per step.
    ///
    /// SDK fallback policies also use this budget for retryable 4xx, 5xx and
    /// network failures and fallback switching.
    #[arg(long, default_value_t = DEFAULT_RATE_LIMIT_RETRIES)]
    pub rate_limit_retries: usize,

    /// Print the workflow flow without executing it.
    #[arg(long)]
    pub dry_run: bool,
    /// Force-enable post-PR worktree+branch cleanup for this run.
    #[arg(long, conflicts_with = "no_cleanup_after_pr")]
    pub cleanup_after_pr: bool,

    /// Force-disable post-PR worktree+branch cleanup for this run.
    #[arg(long, conflicts_with = "cleanup_after_pr")]
    pub no_cleanup_after_pr: bool,

    /// Set workflow flags. Bare names enable; NAME=off disables. Can be repeated.
    #[arg(long = "flag", short = 'f', value_name = "NAME[=on|off]", value_delimiter = ',', value_parser = crate::flags::parse_assignment, conflicts_with = "all")]
    pub flags: Vec<(String, bool)>,

    /// Trust this session's working directory without recording it (for CI and
    /// throwaway checkouts). Kept with the session, so resuming it still applies.
    #[arg(long)]
    pub trust_workspace: bool,
}
impl RunArgs {
    /// Convert the CLI cleanup flags into an `Option<bool>` override.
    /// Both flags default to `false`; when neither is set, returns `None`.
    #[must_use]
    pub fn cleanup_after_pr_override(&self) -> Option<bool> {
        if self.cleanup_after_pr {
            Some(true)
        } else if self.no_cleanup_after_pr {
            Some(false)
        } else {
            None
        }
    }
}

#[derive(Parser, Debug)]
pub struct CleanArgs {}

#[derive(Parser, Debug)]
pub struct TrustArgs {
    /// Directories to trust, with everything below them. Defaults to the git
    /// repository root, or the current directory outside a repository.
    pub paths: Vec<std::path::PathBuf>,

    /// Remove trust instead. Running processes are not stopped.
    #[arg(long, conflicts_with_all = ["show", "list"])]
    pub untrust: bool,

    /// Show whether the current directory and its parents are trusted.
    #[arg(long, conflicts_with_all = ["list", "paths"])]
    pub show: bool,

    /// List every trusted directory.
    #[arg(long, conflicts_with = "paths")]
    pub list: bool,
}

#[derive(Parser, Debug)]
pub struct ListArgs {
    /// Output all sessions as a JSON array to stdout.
    #[arg(long)]
    pub json: bool,
}

#[derive(Parser, Debug)]
pub struct DiffArgs {
    /// Session ID.
    pub session: String,
    /// Show a summary instead of the patch.
    #[arg(long)]
    pub stat: bool,
}

#[derive(Parser, Debug)]
pub struct ConfigArgs {
    /// Set the interface language, or auto to clear the saved setting.
    #[arg(
        long = "set-language",
        value_name = "LANG|auto",
        value_parser = crate::i18n::resolve::validate_language
    )]
    pub language: Option<String>,
    /// Set the maximum number of sessions the `WebUI` and CLI run concurrently in `run --all` mode.
    ///
    /// Must be >= 1. Omit to show the current configuration. The CLI's one-shot `run --all --parallelism` override is independent.
    #[arg(long = "set-parallelism", value_name = "N")]
    pub parallelism: Option<usize>,
    /// Set the maximum automatic retries per session in a batch.
    #[arg(long = "set-auto-requeue-max-attempts", value_name = "N")]
    pub auto_requeue_max_attempts: Option<u32>,
    /// Set the automatic reruns per PR head of GitHub Actions jobs no runner acquired.
    ///
    /// `0` disables them.
    #[arg(long = "set-ci-unacquired-rerun-max-attempts", value_name = "N")]
    pub ci_unacquired_rerun_max_attempts: Option<u32>,
}

#[derive(Parser, Debug)]
#[expect(clippy::struct_excessive_bools, reason = "independent CLI switches")]
pub struct ExecArgs {
    /// Task description bound to {input}. Optional if your config doesn't reference {input}.
    pub input: Option<String>,

    /// Run an in-memory workflow without a workflow config.
    #[arg(long, conflicts_with_all = ["config", "flags"])]
    pub instant: bool,

    /// Agent SDK for instant execution.
    #[arg(long, requires = "instant", value_name = "NAME")]
    pub sdk: Option<String>,

    /// Model for instant execution.
    #[arg(long, requires = "instant")]
    pub model: Option<String>,

    /// Review and fix confirmed defects after implementation.
    #[arg(long, requires = "instant")]
    pub review: bool,

    /// Maximum number of review passes (default: 2).
    #[arg(long, requires = "review", value_name = "N")]
    pub review_rounds: Option<usize>,

    /// Verification command, repeatable and run in order.
    #[arg(long, requires = "instant", value_name = "COMMAND")]
    pub verify: Vec<String>,

    /// Path to the workflow config file. The special value `__builtin__`
    /// selects the built-in default workflow, and `builtin:<name>` selects a
    /// named built-in workflow.
    #[arg(short = 'c', long)]
    pub config: Option<String>,

    /// Maximum number of times a budgeted graph transition may be traversed.
    ///
    /// When omitted, falls back to the workflow config's top-level `max_retries`
    /// if set, otherwise defaults to 3. An explicitly-passed flag always wins
    /// over the config value.
    #[arg(long)]
    pub max_retries: Option<usize>,

    /// Maximum number of retries per step.
    ///
    /// SDK fallback policies also use this budget for retryable 4xx, 5xx and
    /// network failures and fallback switching.
    #[arg(long, default_value_t = DEFAULT_RATE_LIMIT_RETRIES)]
    pub rate_limit_retries: usize,

    /// Print the workflow flow without executing it.
    #[arg(long)]
    pub dry_run: bool,

    /// Set workflow flags. Bare names enable; NAME=off disables. Can be repeated.
    #[arg(long = "flag", short = 'f', value_name = "NAME[=on|off]", value_delimiter = ',', value_parser = crate::flags::parse_assignment)]
    pub flags: Vec<(String, bool)>,

    /// Trust this session's working directory without recording it (for CI and
    /// throwaway checkouts). Kept with the session, so resuming it still applies.
    #[arg(long)]
    pub trust_workspace: bool,
}

#[derive(Parser, Debug)]
pub struct SshArgs {
    /// OpenSSH destination (`[user@]host` or a configured host alias).
    pub destination: String,

    /// Change to this directory before starting cruise on the remote host.
    #[arg(long, value_name = "PATH")]
    pub cwd: Option<String>,

    /// Remote cruise executable name or path.
    #[arg(long, value_name = "PATH", default_value = "cruise")]
    pub cruise_bin: String,

    /// PTY allocation policy. `auto` follows the local terminal state.
    #[arg(long, value_enum, default_value = "auto")]
    pub tty: SshTtyMode,

    /// Arguments passed to the remote cruise command after `--`.
    #[arg(last = true, value_name = "CRUISE_ARG")]
    pub args: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum SshTtyMode {
    Auto,
    Always,
    Never,
}

pub(crate) fn removed_mcp_bridge_message(mcp_json: &std::path::Path) -> String {
    format!(
        "`cruise mcp-bridge` was removed in Cruise 0.2.9 and no longer serves MCP; Cruise tools now run as jcode SDK session tools. Remove the stale `mcpServers.cruise` entry from {}. To plan a task named `mcp-bridge`, run `cruise plan mcp-bridge`.",
        mcp_json.display()
    )
}

pub fn parse_cli() -> Cli {
    let mut cli = Cli::parse();

    // Backward compat: no subcommand + stdin pipe -> read input from stdin.
    if cli.command.is_none()
        && cli.plan.is_none()
        && cli.input.is_none()
        && !std::io::IsTerminal::is_terminal(&std::io::stdin())
    {
        use std::io::Read;
        let mut input = String::new();
        std::io::stdin().read_to_string(&mut input).ok();
        let trimmed = input.trim().to_string();
        if !trimmed.is_empty() {
            cli.input = Some(trimmed);
        }
    }

    cli
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn explicit_plan_accepts_tell_as_input() {
        let cli = Cli::try_parse_from(["cruise", "plan", "tell"])
            .unwrap_or_else(|error| panic!("failed to parse plan command: {error}"));
        match cli.command {
            Some(Commands::Plan(args)) => assert_eq!(args.input.as_deref(), Some("tell")),
            _ => panic!("expected plan command"),
        }
    }

    #[test]
    fn diff_contract_parses_session_and_optional_stat() {
        for (args, expected_stat) in [
            (vec!["cruise", "diff", "20260101000000000"], false),
            (vec!["cruise", "diff", "20260101000000000", "--stat"], true),
        ] {
            let cli = Cli::try_parse_from(args)
                .unwrap_or_else(|error| panic!("diff arguments should parse: {error}"));
            match cli.command {
                Some(Commands::Diff(args)) => {
                    assert_eq!(args.session, "20260101000000000");
                    assert_eq!(args.stat, expected_stat);
                }
                other => panic!("unexpected parse result: {other:?}"),
            }
        }
    }

    #[test]
    fn diff_contract_requires_session() {
        assert!(Cli::try_parse_from(["cruise", "diff"]).is_err());
    }

    #[test]
    fn test_cli_verify() {
        Cli::command().debug_assert();
    }

    #[test]
    fn internal_sync_base_parses_pr_number_and_is_hidden() {
        let cli = Cli::try_parse_from(["cruise", "internal", "sync-base", "42"])
            .unwrap_or_else(|e| panic!("{e:?}"));
        match cli.command {
            Some(Commands::Internal(InternalArgs {
                command: InternalCommand::SyncBase { pr_number, url },
            })) => {
                assert_eq!(pr_number, "42");
                assert_eq!(url, None);
            }
            other => panic!("unexpected parse result: {other:?}"),
        }
        let mr = "https://gitlab.com/g/p/-/merge_requests/42";
        let cli = Cli::try_parse_from(["cruise", "internal", "sync-base", "42", "--url", mr])
            .unwrap_or_else(|e| panic!("{e:?}"));
        match cli.command {
            Some(Commands::Internal(InternalArgs {
                command: InternalCommand::SyncBase { url, .. },
            })) => assert_eq!(url.as_deref(), Some(mr)),
            other => panic!("unexpected parse result: {other:?}"),
        }
        let internal = Cli::command()
            .find_subcommand("internal")
            .map(clap::Command::is_hide_set);
        assert_eq!(internal, Some(true), "internal must be a hidden subcommand");
    }

    #[test]
    fn internal_sync_base_requires_pr_number() {
        assert!(Cli::try_parse_from(["cruise", "internal", "sync-base"]).is_err());
    }

    #[test]
    fn internal_acp_tools_parses() {
        let cli = Cli::try_parse_from(["cruise", "internal", "acp-tools"])
            .unwrap_or_else(|e| panic!("{e:?}"));
        match cli.command {
            Some(Commands::Internal(InternalArgs {
                command: InternalCommand::AcpTools,
            })) => {}
            other => panic!("unexpected parse result: {other:?}"),
        }
        // It takes no arguments.
        assert!(Cli::try_parse_from(["cruise", "internal", "acp-tools", "extra"]).is_err());
    }

    #[test]
    fn test_plan_subcommand_with_input() {
        let cli = Cli::parse_from(["cruise", "plan", "add feature X"]);
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert_eq!(args.input, Some("add feature X".to_string()));
                assert!(!args.dry_run);
                assert_eq!(args.rate_limit_retries, DEFAULT_RATE_LIMIT_RETRIES);
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_subcommand_with_config() {
        let cli = Cli::parse_from(["cruise", "plan", "-c", "my.yaml", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert_eq!(args.config, Some("my.yaml".to_string()));
                assert_eq!(args.input, Some("task".to_string()));
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_subcommand_dry_run() {
        let cli = Cli::parse_from(["cruise", "plan", "--dry-run", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert!(args.dry_run);
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_grill_defaults_to_false() {
        let cli = Cli::parse_from(["cruise", "plan", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => assert!(!args.grill),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_grill_flag_sets_true() {
        let cli = Cli::parse_from(["cruise", "plan", "--grill", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => assert!(args.grill),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_no_interactive_planning_defaults_to_false() {
        let cli = Cli::parse_from(["cruise", "plan", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => assert!(!args.no_interactive_planning),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_no_interactive_planning_flag_sets_true() {
        let cli = Cli::parse_from(["cruise", "plan", "--no-interactive-planning", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => assert!(args.no_interactive_planning),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_no_interactive_planning_conflicts_with_grill() {
        let result = Cli::try_parse_from([
            "cruise",
            "plan",
            "--no-interactive-planning",
            "--grill",
            "task",
        ]);
        assert!(result.is_err());
    }

    #[test]
    fn test_plan_grill_conflicts_with_skip_planning() {
        // `--grill` (interview to build the plan) is incompatible with
        // `--skip-planning` (use input verbatim as the plan).
        let result = Cli::try_parse_from(["cruise", "plan", "--grill", "--skip-planning", "task"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_run_subcommand_defaults() {
        let cli = Cli::parse_from(["cruise", "run"]);
        match cli.command {
            Some(Commands::Run(args)) => {
                assert_eq!(args.session, None);
                assert_eq!(
                    args.max_retries, None,
                    "--max-retries omitted should parse to None (config/default resolved later)"
                );
                assert_eq!(args.rate_limit_retries, DEFAULT_RATE_LIMIT_RETRIES);
                assert!(!args.dry_run);
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_with_session() {
        let cli = Cli::parse_from(["cruise", "run", "20260306143000"]);
        match cli.command {
            Some(Commands::Run(args)) => {
                assert_eq!(args.session, Some("20260306143000".to_string()));
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_flags() {
        let cli = Cli::parse_from([
            "cruise",
            "run",
            "--max-retries",
            "20",
            "--rate-limit-retries",
            "3",
        ]);
        match cli.command {
            Some(Commands::Run(args)) => {
                assert_eq!(args.max_retries, Some(20));
                assert_eq!(args.rate_limit_retries, 3);
            }
            _ => panic!("expected Run subcommand"),
        }
    }
    #[test]
    fn test_run_subcommand_cleanup_after_pr_flag_defaults_to_false() {
        // Given: run subcommand with no cleanup flags
        let cli = Cli::parse_from(["cruise", "run"]);
        // When/Then: both flags default to false and override is None
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(!args.cleanup_after_pr);
                assert!(!args.no_cleanup_after_pr);
                assert_eq!(args.cleanup_after_pr_override(), None);
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_cleanup_after_pr_flag_sets_override_true() {
        // Given: --cleanup-after-pr is present
        let cli = Cli::parse_from(["cruise", "run", "--cleanup-after-pr"]);
        // When/Then: override is Some(true)
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(args.cleanup_after_pr);
                assert!(!args.no_cleanup_after_pr);
                assert_eq!(args.cleanup_after_pr_override(), Some(true));
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_no_cleanup_after_pr_flag_sets_override_false() {
        // Given: --no-cleanup-after-pr is present
        let cli = Cli::parse_from(["cruise", "run", "--no-cleanup-after-pr"]);
        // When/Then: override is Some(false)
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(!args.cleanup_after_pr);
                assert!(args.no_cleanup_after_pr);
                assert_eq!(args.cleanup_after_pr_override(), Some(false));
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_cleanup_flags_conflict() {
        // Given: both cleanup flags are present
        let result = Cli::try_parse_from([
            "cruise",
            "run",
            "--cleanup-after-pr",
            "--no-cleanup-after-pr",
        ]);
        // Then: parsing fails because the flags are mutually exclusive
        assert!(result.is_err());
    }

    #[test]
    fn test_root_plan_flag_with_inline_input_parses() {
        // Given / When: the new root-level --plan flag is used with inline text
        let cli = Cli::try_parse_from(["cruise", "--plan", "add feature X"])
            .unwrap_or_else(|e| panic!("expected --plan to parse successfully: {e}"));

        // Then: it stays on the root command path instead of falling back to legacy positional input
        assert!(cli.command.is_none(), "expected no subcommand: {cli:?}");
        assert_eq!(cli.plan, Some("add feature X".to_string()));
        assert_eq!(cli.input, None, "legacy positional input should stay empty");
    }

    #[test]
    fn test_root_no_force_exec_defaults_to_false() {
        // Given: a root invocation without the opt-out flag
        let cli = Cli::parse_from(["cruise", "task"]);

        // Then: no_force_exec remains disabled
        assert!(!cli.no_force_exec);
    }

    #[test]
    fn test_root_no_force_exec_flag_sets_true() {
        // Given: a root invocation with --no-force-exec
        let cli = Cli::parse_from(["cruise", "--no-force-exec", "task"]);

        // Then: the opt-out is captured
        assert!(cli.no_force_exec);
    }

    #[test]
    fn test_root_plan_flag_with_stdin_literal_parses() {
        // Given / When: the new root-level --plan flag is used with the explicit stdin sentinel
        let cli = Cli::try_parse_from(["cruise", "--plan", "stdin"])
            .unwrap_or_else(|e| panic!("expected --plan stdin to parse successfully: {e}"));

        // Then: it is accepted as a root invocation
        assert!(cli.command.is_none(), "expected no subcommand: {cli:?}");
        assert_eq!(cli.plan, Some(PLAN_STDIN_SENTINEL.to_string()));
        assert_eq!(cli.input, None, "legacy positional input should stay empty");
    }

    #[test]
    fn test_list_subcommand() {
        let cli = Cli::parse_from(["cruise", "list"]);
        assert!(matches!(cli.command, Some(Commands::List(_))));
    }

    #[test]
    fn test_list_subcommand_json_flag_defaults_to_false() {
        let cli = Cli::parse_from(["cruise", "list"]);
        match cli.command {
            Some(Commands::List(args)) => {
                assert!(!args.json, "--json should default to false");
            }
            _ => panic!("expected List subcommand"),
        }
    }

    #[test]
    fn test_list_subcommand_json_flag_is_true_with_flag() {
        let cli = Cli::parse_from(["cruise", "list", "--json"]);
        match cli.command {
            Some(Commands::List(args)) => {
                assert!(args.json, "--json should be true");
            }
            _ => panic!("expected List subcommand"),
        }
    }

    #[test]
    fn daemon_subcommands_parse() {
        let cli = Cli::parse_from(["cruise", "daemon", "start", "--port", "0"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Daemon(DaemonArgs {
                command: DaemonCommand::Start(ServeArgs { port: Some(0), .. })
            }))
        ));
        assert!(Cli::try_parse_from(["cruise", "daemon", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["cruise", "daemon", "stop", "--force"]).is_ok());
        let cli = Cli::parse_from(["cruise", "daemon", "restart", "--force", "--port", "0"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Daemon(DaemonArgs {
                command: DaemonCommand::Restart(RestartArgs {
                    serve: ServeArgs { port: Some(0), .. },
                    force: true,
                })
            }))
        ));
        assert!(Cli::try_parse_from(["cruise", "daemon", "serve", "--host", "127.0.0.1"]).is_ok());
    }

    #[test]
    fn webui_only_accepts_open_flag() {
        assert!(Cli::try_parse_from(["cruise", "webui"]).is_ok());
        assert!(Cli::try_parse_from(["cruise", "webui", "-o"]).is_ok());
        assert!(Cli::try_parse_from(["cruise", "webui", "start"]).is_err());
    }

    #[test]
    fn internal_daemon_serve_requires_instance_id() {
        assert!(
            Cli::try_parse_from(["cruise", "internal", "daemon-serve", "--host", "127.0.0.1"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "cruise",
                "internal",
                "daemon-serve",
                "--instance-id",
                "abc",
                "--host",
                "127.0.0.1"
            ])
            .is_ok()
        );
    }
    #[test]
    fn workflow_subcommands_parse() {
        let cli = Cli::parse_from(["cruise", "workflow", "add", "org/repo"]);
        match cli.command {
            Some(Commands::Workflow(WorkflowCommand::Add(args))) => {
                assert_eq!(args.spec, "org/repo");
                assert_eq!(args.name, None);
                assert!(!args.yes);
            }
            _ => panic!("expected workflow add"),
        }
        let cli = Cli::parse_from([
            "cruise",
            "workflow",
            "add",
            "org/repo@v1",
            "--name",
            "review",
            "--yes",
        ]);
        match cli.command {
            Some(Commands::Workflow(WorkflowCommand::Add(args))) => {
                assert_eq!(args.spec, "org/repo@v1");
                assert_eq!(args.name.as_deref(), Some("review"));
                assert!(args.yes);
            }
            _ => panic!("expected workflow add with flags"),
        }
        let cli = Cli::parse_from(["cruise", "workflow", "remove", "review"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Workflow(WorkflowCommand::Remove(ref a))) if a.name == "review"
        ));
        let cli = Cli::parse_from(["cruise", "workflow", "update", "review"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Workflow(WorkflowCommand::Update(ref a))) if a.name == "review"
        ));
        let cli = Cli::parse_from(["cruise", "workflow", "list"]);
        assert!(matches!(
            cli.command,
            Some(Commands::Workflow(WorkflowCommand::List))
        ));
    }

    #[test]
    fn test_clean_subcommand_default() {
        let cli = Cli::parse_from(["cruise", "clean"]);
        assert!(matches!(cli.command, Some(Commands::Clean(_))));
    }

    #[test]
    fn test_backward_compat_no_subcommand() {
        let cli = Cli::parse_from(["cruise", "add hello world"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.input, Some("add hello world".to_string()));
    }

    #[test]
    fn legacy_tasks_named_like_subcommands_use_explicit_plan_subcommand() {
        for name in ["ssh", "docs"] {
            let cli = Cli::parse_from(["cruise", "plan", name]);
            match cli.command {
                Some(Commands::Plan(args)) => assert_eq!(args.input.as_deref(), Some(name)),
                _ => panic!("expected explicit plan subcommand for {name}"),
            }
            assert!(Cli::try_parse_from(["cruise", name]).is_err());
        }
    }

    #[test]
    fn removed_mcp_bridge_is_a_hidden_subcommand() {
        let cli = Cli::try_parse_from(["cruise", "mcp-bridge"]).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(matches!(cli.command, Some(Commands::McpBridge(_))));
        assert_eq!(cli.input, None);
        assert_eq!(
            Cli::command()
                .find_subcommand("mcp-bridge")
                .map(clap::Command::is_hide_set),
            Some(true)
        );
    }

    #[test]
    fn removed_mcp_bridge_accepts_legacy_flags() {
        let cli = Cli::try_parse_from(["cruise", "mcp-bridge", "--socket", "/tmp/x.sock"])
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(matches!(cli.command, Some(Commands::McpBridge(_))));
        assert_eq!(cli.input, None);
    }

    #[test]
    fn removed_mcp_bridge_message_includes_source_and_migration() {
        let message = removed_mcp_bridge_message(std::path::Path::new("/x/mcp.json"));
        assert!(message.contains("/x/mcp.json"));
        assert!(message.contains("mcpServers.cruise"));
        assert!(message.contains("cruise plan mcp-bridge"));
        assert!(message.contains("jcode SDK session tools"));
    }

    #[test]
    fn explicit_plan_can_use_mcp_bridge_as_task() {
        let cli = Cli::parse_from(["cruise", "plan", "mcp-bridge"]);
        match cli.command {
            Some(Commands::Plan(args)) => assert_eq!(args.input.as_deref(), Some("mcp-bridge")),
            _ => panic!("expected explicit plan subcommand"),
        }
    }

    #[test]
    fn test_no_args() {
        let cli = Cli::parse_from(["cruise"]);
        assert!(cli.command.is_none());
        assert_eq!(cli.input, None);
    }

    #[test]
    fn test_run_subcommand_all_flag() {
        // Given: only the --all flag is specified
        let cli = Cli::parse_from(["cruise", "run", "--all"]);
        // When/Then: all=true, session=None
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(args.all, "--all should be true");
                assert_eq!(args.session, None);
                assert!(!args.dry_run);
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_all_flag_default_is_false() {
        // Given: run subcommand with no flags
        let cli = Cli::parse_from(["cruise", "run"]);
        // When/Then: all defaults to false
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(!args.all, "--all should default to false");
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_subcommand_all_with_dry_run() {
        // Given: combination of --all and --dry-run
        let cli = Cli::parse_from(["cruise", "run", "--all", "--dry-run"]);
        // When/Then: both flags are active
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(args.all);
                assert!(args.dry_run);
                assert_eq!(args.session, None);
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    // -- Config subcommand ----------------------------------------------------

    #[test]
    fn test_config_subcommand_no_flags_shows_current_config() {
        // Given: `cruise config` with no arguments
        let cli = Cli::parse_from(["cruise", "config"]);
        // When/Then: Config subcommand with no parallelism override (show mode)
        match cli.command {
            Some(Commands::Config(args)) => {
                assert_eq!(
                    args.parallelism, None,
                    "no flags means show-only mode (parallelism is None)"
                );
            }
            _ => panic!("expected Config subcommand"),
        }
    }

    #[test]
    fn test_config_subcommand_set_parallelism_parses_value() {
        // Given: `cruise config --set-parallelism 4`
        let cli = Cli::parse_from(["cruise", "config", "--set-parallelism", "4"]);
        // When/Then: parallelism is Some(4)
        match cli.command {
            Some(Commands::Config(args)) => {
                assert_eq!(args.parallelism, Some(4), "expected parallelism = Some(4)");
            }
            _ => panic!("expected Config subcommand"),
        }
    }

    #[test]
    fn test_config_subcommand_set_parallelism_one() {
        // Given: `cruise config --set-parallelism 1` -- minimum valid value
        let cli = Cli::parse_from(["cruise", "config", "--set-parallelism", "1"]);
        match cli.command {
            Some(Commands::Config(args)) => {
                assert_eq!(args.parallelism, Some(1));
            }
            _ => panic!("expected Config subcommand"),
        }
    }

    #[test]
    fn test_config_subcommand_is_registered_in_cli_verify() {
        // Given/When/Then: clap validates the full command definition including Config
        Cli::command().debug_assert();
    }

    // -- Exec subcommand -------------------------------------------------------

    #[test]
    fn test_exec_subcommand_with_input_and_config() {
        // Given: exec subcommand with explicit config and positional input
        let cli = Cli::parse_from(["cruise", "exec", "-c", "my.yaml", "task"]);
        // When/Then: both args are captured
        match cli.command {
            Some(Commands::Exec(args)) => {
                assert_eq!(args.input, Some("task".to_string()));
                assert_eq!(args.config, Some("my.yaml".to_string()));
            }
            _ => panic!("expected Exec subcommand"),
        }
    }

    #[test]
    fn test_exec_subcommand_defaults() {
        // Given: exec subcommand with no optional flags
        let cli = Cli::parse_from(["cruise", "exec"]);
        // When/Then: all fields take their defaults
        match cli.command {
            Some(Commands::Exec(args)) => {
                assert_eq!(args.input, None);
                assert_eq!(args.config, None);
                assert_eq!(
                    args.max_retries, None,
                    "--max-retries omitted should parse to None (config/default resolved later)"
                );
                assert_eq!(args.rate_limit_retries, DEFAULT_RATE_LIMIT_RETRIES);
                assert!(!args.dry_run);
            }
            _ => panic!("expected Exec subcommand"),
        }
    }

    #[test]
    fn test_exec_subcommand_dry_run_flag() {
        // Given: exec subcommand with --dry-run
        let cli = Cli::parse_from(["cruise", "exec", "--dry-run"]);
        // When/Then: dry_run is true
        match cli.command {
            Some(Commands::Exec(args)) => {
                assert!(args.dry_run);
                assert_eq!(args.input, None);
            }
            _ => panic!("expected Exec subcommand"),
        }
    }

    #[test]
    fn test_exec_subcommand_custom_retries() {
        // Given: exec with explicit retry counts
        let cli = Cli::parse_from([
            "cruise",
            "exec",
            "--max-retries",
            "5",
            "--rate-limit-retries",
            "2",
        ]);
        // When/Then: custom values are parsed
        match cli.command {
            Some(Commands::Exec(args)) => {
                assert_eq!(args.max_retries, Some(5));
                assert_eq!(args.rate_limit_retries, 2);
            }
            _ => panic!("expected Exec subcommand"),
        }
    }

    // -- skip-planning flag on plan subcommand ---------------------------------

    #[test]
    fn test_plan_skip_planning_defaults_to_false() {
        // Given: plan subcommand with no --skip-planning flag
        let cli = Cli::parse_from(["cruise", "plan", "my task"]);
        // When/Then: skip_planning is false by default
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert!(
                    !args.skip_planning,
                    "--skip-planning should default to false"
                );
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_no_force_exec_defaults_to_false() {
        // Given: plan subcommand without the opt-out flag
        let cli = Cli::parse_from(["cruise", "plan", "task"]);

        // Then: no_force_exec remains disabled
        match cli.command {
            Some(Commands::Plan(args)) => assert!(!args.no_force_exec),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_no_force_exec_flag_sets_true() {
        // Given: plan subcommand with --no-force-exec
        let cli = Cli::parse_from(["cruise", "plan", "--no-force-exec", "task"]);

        // Then: the opt-out is captured
        match cli.command {
            Some(Commands::Plan(args)) => assert!(args.no_force_exec),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_skip_planning_flag_sets_true() {
        // Given: --skip-planning flag is present on plan subcommand
        let cli = Cli::parse_from(["cruise", "plan", "--skip-planning", "my task"]);
        // When/Then: skip_planning is true
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert!(
                    args.skip_planning,
                    "--skip-planning should be true when flag is present"
                );
                assert_eq!(args.input, Some("my task".to_string()));
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_skip_planning_combined_with_config() {
        // Given: --skip-planning combined with -c config and positional input
        let cli = Cli::parse_from([
            "cruise",
            "plan",
            "--skip-planning",
            "-c",
            "my.yaml",
            "do task",
        ]);
        // When/Then: all fields captured
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert!(args.skip_planning);
                assert_eq!(args.config, Some("my.yaml".to_string()));
                assert_eq!(args.input, Some("do task".to_string()));
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    // -- skip-planning flag on root --plan form --------------------------------

    #[test]
    fn test_root_skip_planning_defaults_to_false() {
        // Given: --plan flag with no --skip-planning
        let cli = Cli::try_parse_from(["cruise", "--plan", "task"])
            .unwrap_or_else(|e| panic!("parse error: {e}"));
        // When/Then: root-level skip_planning defaults to false
        assert!(
            !cli.skip_planning,
            "root-level --skip-planning should default to false"
        );
    }

    #[test]
    fn test_root_skip_planning_with_plan_flag() {
        // Given: --plan and --skip-planning at root level
        let cli = Cli::try_parse_from(["cruise", "--plan", "task text", "--skip-planning"])
            .unwrap_or_else(|e| panic!("expected --plan --skip-planning to parse: {e}"));
        // When/Then: both flags are captured on the root struct
        assert_eq!(cli.plan, Some("task text".to_string()));
        assert!(
            cli.skip_planning,
            "root-level --skip-planning should be true"
        );
    }

    #[test]
    fn test_root_skip_planning_with_positional_input_parses() {
        // Given: --skip-planning combined with positional [INPUT] (no --plan)
        let cli = Cli::try_parse_from(["cruise", "--skip-planning", "task text"])
            .unwrap_or_else(|e| panic!("expected --skip-planning [INPUT] to parse: {e}"));
        // When/Then: skip_planning is true and the text lands on the positional input
        assert!(cli.command.is_none(), "expected no subcommand: {cli:?}");
        assert!(
            cli.skip_planning,
            "root-level --skip-planning should be true"
        );
        assert_eq!(cli.input, Some("task text".to_string()));
        assert_eq!(cli.plan, None, "--plan should stay empty");
    }

    // -- repo flag --------------------------------------------------------------

    #[test]
    fn test_plan_image_flag_collects_paths() {
        let cli = Cli::parse_from([
            "cruise",
            "plan",
            "--image",
            "/tmp/a.png",
            "--image",
            "/tmp/b.jpg",
            "task",
        ]);
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert_eq!(args.images, vec!["/tmp/a.png", "/tmp/b.jpg"]);
                assert_eq!(args.input, Some("task".to_string()));
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_root_plan_image_flag_collects_paths() {
        let cli = Cli::try_parse_from([
            "cruise",
            "--plan",
            "task",
            "--image",
            "/tmp/a.png",
            "--image",
            "/tmp/b.jpg",
        ])
        .unwrap_or_else(|e| panic!("expected --plan --image to parse: {e}"));
        assert_eq!(cli.images, vec!["/tmp/a.png", "/tmp/b.jpg"]);
    }

    #[test]
    fn test_plan_repo_flag_parses() {
        // Given: plan subcommand with --repo owner/repo
        let cli = Cli::parse_from(["cruise", "plan", "--repo", "owner/repo", "my task"]);
        // When/Then: the repo spec and input are captured
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert_eq!(args.repo, Some("owner/repo".to_string()));
                assert_eq!(args.input, Some("my task".to_string()));
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_plan_repo_defaults_to_none() {
        let cli = Cli::parse_from(["cruise", "plan", "my task"]);
        match cli.command {
            Some(Commands::Plan(args)) => {
                assert_eq!(args.repo, None, "--repo should default to None");
            }
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn test_root_plan_flag_with_repo_parses() {
        // Given: background --plan combined with --repo at root level
        let cli = Cli::try_parse_from(["cruise", "--plan", "task", "--repo", "owner/repo"])
            .unwrap_or_else(|e| panic!("expected --plan --repo to parse: {e}"));
        // When/Then: both are captured on the root struct
        assert_eq!(cli.plan, Some("task".to_string()));
        assert_eq!(cli.repo, Some("owner/repo".to_string()));
    }

    #[test]
    fn test_root_skip_planning_alone_parses() {
        // Given: --skip-planning with neither --plan nor positional input
        let cli = Cli::try_parse_from(["cruise", "--skip-planning"])
            .unwrap_or_else(|e| panic!("expected bare --skip-planning to parse: {e}"));
        // When/Then: it is accepted (input is resolved later via stdin/prompt)
        assert!(cli.skip_planning);
        assert_eq!(cli.input, None);
        assert_eq!(cli.plan, None);
    }

    // -- run --parallelism flag -------------------------------------------------

    #[test]
    fn test_run_parallelism_defaults_to_none() {
        let cli = Cli::parse_from(["cruise", "run", "--all"]);
        match cli.command {
            Some(Commands::Run(args)) => assert_eq!(args.parallelism, None),
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn test_run_all_with_parallelism_parses_value() {
        let cli = Cli::parse_from(["cruise", "run", "--all", "--dry-run", "--parallelism", "4"]);
        match cli.command {
            Some(Commands::Run(args)) => {
                assert!(args.all);
                assert!(args.dry_run);
                assert_eq!(args.parallelism, Some(4));
            }
            _ => panic!("expected Run subcommand"),
        }
    }

    #[test]
    fn ssh_subcommand_defaults_to_bare_cruise_and_auto_tty() {
        let cli = Cli::parse_from(["cruise", "ssh", "devbox"]);
        match cli.command {
            Some(Commands::Ssh(args)) => {
                assert_eq!(args.destination, "devbox");
                assert_eq!(args.cwd, None);
                assert_eq!(args.cruise_bin, "cruise");
                assert_eq!(args.tty, SshTtyMode::Auto);
                assert_eq!(args.args, [] as [String; 0]);
            }
            _ => panic!("expected Ssh subcommand"),
        }
    }

    #[test]
    fn ssh_subcommand_preserves_options_after_separator() {
        let cli = Cli::parse_from([
            "cruise",
            "ssh",
            "devbox",
            "--cwd",
            "/srv/project",
            "--cruise-bin",
            "/opt/cruise",
            "--tty",
            "never",
            "--",
            "--plan",
            "task with spaces",
            "--config",
            "/srv/project/cruise.yaml",
        ]);
        match cli.command {
            Some(Commands::Ssh(args)) => {
                assert_eq!(args.cwd.as_deref(), Some("/srv/project"));
                assert_eq!(args.cruise_bin, "/opt/cruise");
                assert_eq!(args.tty, SshTtyMode::Never);
                assert_eq!(
                    args.args,
                    vec![
                        "--plan",
                        "task with spaces",
                        "--config",
                        "/srv/project/cruise.yaml"
                    ]
                );
            }
            _ => panic!("expected Ssh subcommand"),
        }
    }

    #[test]
    fn workflow_list_is_accepted() {
        assert!(Cli::try_parse_from(["cruise", "workflow", "list"]).is_ok());
    }

    #[test]
    fn workflow_eject_accepts_name_and_destinations() {
        assert!(Cli::try_parse_from(["cruise", "workflow", "eject", "simple"]).is_ok());
        assert!(
            Cli::try_parse_from(["cruise", "workflow", "eject", "simple", "--to", "project"])
                .is_ok()
        );
        assert!(
            Cli::try_parse_from(["cruise", "workflow", "eject", "review", "--to", "user"]).is_ok()
        );
    }

    #[test]
    fn workflow_eject_rejects_unknown_destination_and_missing_name() {
        assert!(
            Cli::try_parse_from(["cruise", "workflow", "eject", "simple", "--to", "elsewhere"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["cruise", "workflow", "eject"]).is_err());
    }

    #[test]
    fn builtin_sentinel_config_arg_is_unchanged() {
        let cli = Cli::parse_from(["cruise", "plan", "-c", "__builtin__", "task"]);
        match cli.command {
            Some(Commands::Plan(args)) => assert_eq!(args.config.as_deref(), Some("__builtin__")),
            _ => panic!("expected Plan subcommand"),
        }
    }

    #[test]
    fn workflow_generate_cli_parses_name_user_and_config() {
        let cli = Cli::try_parse_from([
            "cruise",
            "workflow",
            "generate",
            "build/tests",
            "--name",
            "ci",
        ])
        .unwrap_or_else(|e| panic!("{e:?}"));
        match cli.command {
            Some(Commands::Workflow(WorkflowCommand::Generate(args))) => {
                assert_eq!(args.description, "build/tests");
                assert_eq!(args.name, "ci");
                assert!(!args.user);
                assert_eq!(args.config, None);
            }
            other => panic!("expected workflow generate, got {other:?}"),
        }
        let cli = Cli::try_parse_from([
            "cruise",
            "workflow",
            "generate",
            "d",
            "--name",
            "ci",
            "--user",
            "--config",
            "path.yaml",
        ])
        .unwrap_or_else(|e| panic!("{e:?}"));
        match cli.command {
            Some(Commands::Workflow(WorkflowCommand::Generate(args))) => {
                assert!(args.user);
                assert_eq!(args.config.as_deref(), Some("path.yaml"));
            }
            other => panic!("expected workflow generate, got {other:?}"),
        }
    }

    #[test]
    fn workflow_generate_requires_name() {
        assert!(Cli::try_parse_from(["cruise", "workflow", "generate", "desc"]).is_err());
    }

    #[test]
    fn workflow_generate_rejects_empty_and_path_names() {
        for bad in ["", "a/b", ".", ".."] {
            assert!(
                Cli::try_parse_from(["cruise", "workflow", "generate", "desc", "--name", bad])
                    .is_err(),
                "name {bad:?} must be rejected at parse time"
            );
        }
    }

    #[test]
    fn workflow_generate_help_lists_options() {
        let mut cmd = Cli::command();
        let generate = cmd
            .find_subcommand_mut("workflow")
            .and_then(|w| w.find_subcommand_mut("generate"))
            .map(|g| g.render_long_help().to_string())
            .unwrap_or_default();
        for flag in ["--name", "--user", "--config"] {
            assert!(generate.contains(flag), "help missing {flag}");
        }
    }
}
