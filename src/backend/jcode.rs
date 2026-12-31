//! `sdk: jcode` backend, implemented through the official Rust SDK.
//!
//! Each prompt attempt launches a private jcode runtime, using Bubblewrap
//! isolation when requested and available. Its session home is private to the
//! Cruise conversation; concurrent conversations never contend for the user's daemon
//! socket or mutable home files. Ordinary session homes live below the effective
//! `JCODE_HOME` (or `~/.jcode`). `MicroVM` session homes use a separate private Unix
//! temporary root. Follow-up turns reuse the home by session ID in the same mode.
//!
//! The SDK is blocking and thread-based. [`stream_agent`] runs it on a worker
//! thread, subscribes before sending the prompt, and answers session-tool calls
//! with the existing in-process handlers.

use jcode_sdk::LaunchOptions;
use jcode_sdk::{
    ApiEvent, JcodeClient, ModelRouteInfo, SessionToolDefinition, ToolConfiguration, TurnStopReason,
};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use crate::backend::effort::{EffortLevel, effort_from_suffix, split_thinking_suffix};
use crate::backend::stream::{LimitError, StreamChunk, TurnText};
use crate::backend::tool::CruiseTool;
use crate::cancellation::CancellationToken;
use crate::error::{CruiseError, Result};
use crate::provider_install::release::JCODE_MIN_VERSION;
use crate::step_workspace::ToolPlacement;

mod credential_sync;
pub(crate) use credential_sync::OAuthStore;
pub(crate) mod reap;
pub(crate) mod step_conversation;
use step_conversation::StepConversation;

#[cfg(all(unix, feature = "microvm-experimental"))]
mod microvm;

#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
mod linux;
#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
pub(crate) use linux_sandbox::verify_ci_snapshot;
#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
mod linux_git;
#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
mod linux_proxy;
#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
mod linux_sandbox;
#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
pub(crate) use linux_proxy::relay;

fn usage_round_from_token_usage(
    input: u64,
    output: u64,
    cache_read_input: Option<u64>,
    cache_creation_input: Option<u64>,
) -> crate::usage::UsageRound {
    crate::usage::UsageRound {
        model: None,
        counts: crate::usage::UsageCounts {
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_input_tokens: cache_read_input,
            cache_creation_input_tokens: cache_creation_input,
            ..Default::default()
        },
    }
}

#[cfg(test)]
#[test]
fn token_usage_event_maps_optional_cache_fields() {
    let round = usage_round_from_token_usage(10, 4, Some(0), None);
    assert_eq!(round.counts.input_tokens, Some(10));
    assert_eq!(round.counts.output_tokens, Some(4));
    assert_eq!(round.counts.cache_read_input_tokens, Some(0));
    assert_eq!(round.counts.cache_creation_input_tokens, None);
}
const JCODE_HOME_ENV: &str = "JCODE_HOME";
const NO_TELEMETRY_ENV: &str = "JCODE_NO_TELEMETRY";
const JCODE_CHECK_UPDATES_ENV: &str = "JCODE_CHECK_UPDATES";
const OPENAI_SERVICE_TIER_ENV: &str = "JCODE_OPENAI_SERVICE_TIER";
const JCODE_PROVIDER_ENV: &str = "JCODE_PROVIDER";
const JCODE_MODEL_ENV: &str = "JCODE_MODEL";
const JCODE_DISABLED_TOOLS_ENV: &str = "JCODE_DISABLED_TOOLS";
const COMPUTER_USE_TOOL: &str = "macos_computer_use";
const JCODE_CONFIG_FILE: &str = "config.toml";
const OPENAI_SERVICE_TIER_DEFAULT: &str = "off";
const SESSION_HOME_DIR: &str = ".cruise-sdk-sessions";
const SESSION_ID_FILE: &str = ".cruise-session-id";
const SANDBOX_SESSION_MARKER: &str = ".cruise-bubblewrap";
const LEGACY_CRUISE_MCP_NAME: &str = "cruise";
const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const STALE_SESSION_HOME_AGE: Duration = Duration::from_hours(24);
const HOME_LOCK_FILE: &str = ".cruise-session.lock";
const MODEL_CATALOG_CACHE_FILES: &[&str] = &[
    "openai_model_catalog_cache.json",
    "anthropic_model_catalog_cache.json",
    "copilot_models_cache.json",
    "gemini_models_cache.json",
    "cursor_models_cache.json",
    "antigravity_models_cache.json",
    "bedrock_models_cache.json",
];

const JCODE_BUBBLEWRAP_ENV: &str = "CRUISE_JCODE_BUBBLEWRAP";

pub(crate) fn bubblewrap_requested() -> bool {
    std::env::var(JCODE_BUBBLEWRAP_ENV).is_ok_and(|value| value == "1")
}

#[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
pub(crate) fn bubblewrap_available() -> bool {
    static AVAILABLE: LazyLock<bool> = LazyLock::new(linux_sandbox::probe_available);
    *AVAILABLE
}

#[cfg(not(all(target_os = "linux", feature = "jcode-bubblewrap")))]
pub(crate) fn bubblewrap_available() -> bool {
    false
}

struct MaterializedExternalCredential {
    original_canonical_path: PathBuf,
    copy_canonical_path: PathBuf,
}

const ROOT_LOCK_FILE: &str = ".cruise-session-prune.lock";
/// One `sdk: jcode` prompt attempt. Deliberately not `Debug`: `env` may contain
/// provider credentials.
#[derive(Default)]
pub(crate) struct JcodeRunnerConfig {
    /// `--trust-workspace`; the worker thread cannot read the task-local.
    pub(crate) trust_workspace: bool,
    pub(crate) binary: Option<PathBuf>,
    pub tool_policy: crate::tool_policy::ToolPolicy,
    pub(crate) permission: crate::config::PermissionMode,
    pub(crate) model: Option<String>,
    pub(crate) provider: Option<String>,
    pub(crate) subagent_provider: Option<String>,
    /// Session swarm default. Explicit worker models still take precedence.
    pub(crate) subagent_model: Option<String>,
    pub(crate) effort: Option<EffortLevel>,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) resume_session_id: Option<String>,
    pub(crate) tools: Vec<CruiseTool>,
    pub(crate) mcp_servers: crate::config::McpServers,
    pub(crate) env: HashMap<String, String>,
    pub(crate) cancel: Option<CancellationToken>,
    pub(crate) keep_session_home: bool,
    /// The workflow step's conversation, when a later attempt may continue it.
    pub(crate) conversation: Option<Arc<StepConversation>>,
    pub(crate) computer_use: bool,
    pub(crate) sandbox_access: SandboxAccess,
}

#[derive(Clone, Default)]
#[cfg_attr(
    not(any(test, all(target_os = "linux", feature = "jcode-bubblewrap"))),
    expect(
        dead_code,
        reason = "only the Bubblewrap backend and tests read filesystem grants"
    )
)]
pub(crate) struct SandboxAccess {
    pub(crate) read_only: bool,
    /// The caller requests Bubblewrap isolation.
    pub(crate) require_bubblewrap: bool,
    /// Effective isolation after checking runtime Bubblewrap availability.
    pub(crate) isolate: bool,
    pub(crate) inputs: Vec<PathBuf>,
    pub(crate) output_file: Option<PathBuf>,
    /// Where the prompt's tools run. Anything but the host needs no sandbox:
    /// the model then has no tool that acts on this host.
    pub(crate) tools: ToolPlacement,
}

/// Cruise's `provider/model[:effort]` syntax, parsed once for each fallback
/// attempt. `provider` is kept separate so known aliases retain their previous
/// route-selection semantics. An omitted model parses to an empty model field;
/// the executor rejects that result before starting a jcode request.
pub(crate) type ModelRef = (Option<String>, Option<String>, Option<EffortLevel>);

pub(crate) fn parse_model_ref(model_ref: Option<&str>) -> Result<ModelRef> {
    let Some(raw) = model_ref.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok((None, None, None));
    };
    let (base, suffix) = split_thinking_suffix(raw);
    let effort = suffix.and_then(effort_from_suffix);
    let base = base.trim();
    if base.is_empty() {
        return Ok((None, None, effort));
    }
    match base.split_once('/') {
        None => Ok((None, Some(base.to_string()), effort)),
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            Ok((Some(provider.to_string()), Some(model.to_string()), effort))
        }
        Some(_) => Err(CruiseError::InvalidStepConfig(format!(
            "invalid model reference '{raw}' for `sdk: jcode`: expected 'provider/model[:effort]' or 'model[:effort]'"
        ))),
    }
}

/// Run one attempt on a dedicated thread, keeping blocking SDK calls off the
/// async executor. The zero-capacity channel ensures the session id reaches the
/// caller before a tool handler can block waiting for user input.
///
/// A start error proves no attempt began only if the worker did not start.
/// A started worker reports its pre-send evidence after cleanup.
pub(crate) fn stream_agent(
    config: JcodeRunnerConfig,
    prompt: String,
) -> std::result::Result<Receiver<StreamChunk>, crate::executor::PromptAttemptError> {
    // The only place that picks a mode, so no caller can send a guest's prompt
    // to a model with host tools.
    let mode = match &config.sandbox_access.tools {
        ToolPlacement::Host => LaunchMode::Default,
        #[cfg(all(unix, feature = "microvm-experimental"))]
        ToolPlacement::Guest(guest) => LaunchMode::MicroVm(microvm::Guest::attached(
            guest
                .open_prompt()
                .map_err(crate::executor::PromptAttemptError::Stop)?,
        )),
        #[cfg(not(all(unix, feature = "microvm-experimental")))]
        ToolPlacement::Guest(_) => {
            return Err(crate::executor::PromptAttemptError::Stop(
                CruiseError::InvalidStepConfig(
                    "this build of cruise cannot run a prompt's tools in a microVM".into(),
                ),
            ));
        }
        #[cfg(all(unix, feature = "microvm-experimental"))]
        ToolPlacement::Nowhere(release) => {
            LaunchMode::MicroVm(microvm::Guest::without_tools(release.clone()))
        }
    };
    stream_attempt(config, prompt, mode)
}

enum LaunchMode {
    Default,
    #[cfg(all(unix, feature = "microvm-experimental"))]
    MicroVm(microvm::Guest),
}

impl LaunchMode {
    fn sdk_remedy(&self, ordinary_action: &str) -> String {
        match self {
            Self::Default => format!(
                "{ordinary_action} jcode to {JCODE_MIN_VERSION} or newer with `cruise install jcode`"
            ),
            #[cfg(all(unix, feature = "microvm-experimental"))]
            Self::MicroVm(_) => {
                "check the supplied checksum-verified MicroVM host jcode release".into()
            }
        }
    }
}

fn stream_attempt(
    mut config: JcodeRunnerConfig,
    prompt: String,
    #[cfg_attr(
        not(all(unix, feature = "microvm-experimental")),
        expect(unused_mut, reason = "only a MicroVM attempt has something to finish")
    )]
    mut mode: LaunchMode,
) -> std::result::Result<Receiver<StreamChunk>, crate::executor::PromptAttemptError> {
    let (tx, rx) = sync_channel(0);
    let context = crate::telemetry::capture_jcode_context();
    match std::thread::Builder::new().spawn(move || {
        let _context_guard = context.map(opentelemetry::Context::attach);
        let result = match &mode {
            LaunchMode::Default => run_attempt(&mut config, &prompt, &tx, &mode),
            #[cfg(all(unix, feature = "microvm-experimental"))]
            LaunchMode::MicroVm(guest) => microvm::prepare_prompt(&mut config, &prompt, guest)
                .map_err(|error| error.to_string())
                .and_then(|prompt| run_attempt(&mut config, &prompt, &tx, &mode)),
        };
        #[cfg(all(unix, feature = "microvm-experimental"))]
        let result = match &mut mode {
            LaunchMode::Default => result,
            LaunchMode::MicroVm(guest) => guest.finish(result, &tx),
        };
        let terminal = result.unwrap_or_else(StreamChunk::Error);
        let _ = tx.send(terminal);
    }) {
        Ok(_worker) => Ok(rx),
        Err(error) => Err(thread_spawn_attempt_error(&error)),
    }
}

#[cfg(all(test, unix, feature = "microvm-experimental"))]
mod microvm_contract_tests;

fn thread_spawn_attempt_error(error: &std::io::Error) -> crate::executor::PromptAttemptError {
    let safe_to_retry = error.kind() == std::io::ErrorKind::WouldBlock;
    let error =
        CruiseError::ProcessSpawnError(format!("failed to start jcode SDK worker thread: {error}"));
    if safe_to_retry {
        crate::executor::PromptAttemptError::Safe(error)
    } else {
        crate::executor::PromptAttemptError::Stop(error)
    }
}

#[cfg(test)]
mod thread_spawn_tests {
    use super::*;

    #[test]
    fn only_would_block_thread_spawn_is_safe_to_retry() {
        assert!(matches!(
            thread_spawn_attempt_error(&std::io::Error::from(std::io::ErrorKind::WouldBlock)),
            crate::executor::PromptAttemptError::Safe(_)
        ));
        assert!(matches!(
            thread_spawn_attempt_error(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            crate::executor::PromptAttemptError::Stop(_)
        ));
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one attempt's setup and cleanup stay in their order"
)]
fn run_attempt(
    config: &mut JcodeRunnerConfig,
    prompt: &str,
    tx: &SyncSender<StreamChunk>,
    mode: &LaunchMode,
) -> std::result::Result<StreamChunk, String> {
    let sandbox_attempt = matches!(mode, LaunchMode::Default) && config.sandbox_access.isolate;
    let conversation = config.conversation.clone();
    let conversation = conversation.as_deref();
    let continuation = conversation.and_then(StepConversation::pending);
    let resume_session_id = continuation
        .as_ref()
        .map(|record| record.session_id.as_str())
        .or(config.resume_session_id.as_deref());
    let source_home = continuation.as_ref().map_or_else(
        || resolve_source_home(config.cwd.as_deref()),
        |record| record.source_home.clone(),
    );
    let session_key = resume_session_id.map_or_else(
        || uuid::Uuid::new_v4().simple().to_string(),
        session_storage_key,
    );
    let storage_root = match mode {
        LaunchMode::Default => source_home.join(SESSION_HOME_DIR),
        #[cfg(all(unix, feature = "microvm-experimental"))]
        LaunchMode::MicroVm(_) => microvm::storage_root(
            &source_home,
            config
                .cwd
                .as_deref()
                .ok_or("MicroVM mode requires a repository working directory")?,
        )?,
    };
    let lock = session_lock(&storage_root.join(&session_key));
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut turn = TurnState::default();
    let (mut home, trusted_sources) = match mode {
        LaunchMode::Default => prepare_session_home(
            source_home,
            &session_key,
            resume_session_id,
            &config.mcp_servers,
            sandbox_attempt,
        )
        .map(|home| (home, String::new())),
        #[cfg(all(unix, feature = "microvm-experimental"))]
        LaunchMode::MicroVm(_) => {
            microvm::prepare_home(source_home, storage_root, &session_key, config)
        }
    }
    .inspect_err(|_error| {
        record_failure(
            &mut turn.failure_recorded,
            "session",
            "session_home_prepare_failed",
        );
        if sandbox_attempt {
            let _ = tx.send(StreamChunk::RetryBarrier);
        }
    })?;
    let launched = start_attempt_runtime(
        config,
        &home,
        mode,
        &trusted_sources,
        &mut turn.failure_recorded,
        tx,
        sandbox_attempt,
    );
    let run_result = match launched {
        Ok(runtime) => {
            let result = run_client_turn(
                &runtime.client,
                (config, mode),
                prompt,
                tx,
                &mut home,
                &mut turn,
            );
            #[cfg(all(unix, feature = "microvm-experimental"))]
            let result = match (result, &runtime.staged_host, mode) {
                (Ok(done @ StreamChunk::Done(_)), Some(staged), LaunchMode::MicroVm(guest)) => {
                    microvm::check_tool_calls(config, guest, &turn.tool_calls, &staged.records())
                        .map(|()| done)
                }
                (result, ..) => result,
            };
            if result.is_err() {
                record_failure(
                    &mut turn.failure_recorded,
                    "session",
                    "session_operation_failed",
                );
            }
            // Before the cleanup ends them. A sandbox takes its commands with it.
            let runtime_lost = !sandbox_attempt
                && (runtime.client.is_closed()
                    || !reap::all_running(&home.storage_home, &turn.runtime_processes));
            let attempt = Attempt {
                processes: (!sandbox_attempt).then_some(turn.runtime_processes.as_slice()),
                prompt_sent: turn.prompt_sent,
                failed: !matches!(result, Ok(StreamChunk::Done(_))),
                cancel: config.cancel.as_ref(),
            };
            let (cleanup_result, unconfirmed) =
                stop_attempt(&home.storage_home, &attempt, || runtime.stop(&home));
            if let Some(conversation) = conversation {
                if unconfirmed.is_err() {
                    conversation
                        .block("the previous attempt's commands could not be confirmed stopped");
                }
                conversation.attempt_ended(runtime_lost);
            }
            if let Err(error) = unconfirmed {
                eprintln!("cruise: warning: a failed jcode attempt: {error}");
            }
            if cleanup_result.is_err() {
                record_failure(
                    &mut turn.failure_recorded,
                    "cleanup",
                    "runtime_cleanup_failed",
                );
                if sandbox_attempt {
                    let _ = tx.send(StreamChunk::RetryBarrier);
                }
            }
            match (result, cleanup_result) {
                (Ok(terminal), Ok(())) => Ok(terminal),
                (Err(message), Ok(())) => Err(message),
                (Ok(_), Err(error)) => {
                    Err(format!("could not stop private jcode runtime: {error}"))
                }
                (Err(message), Err(error)) => Err(format!(
                    "{message}; could not stop private jcode runtime: {error}"
                )),
            }
        }
        Err(error) => Err(error),
    };
    let pending = conversation.is_some_and(StepConversation::is_pending);
    let finalize_result = finish_session_home(
        &mut home,
        turn.session_id.as_deref(),
        config.keep_session_home || pending,
    );
    if !pending && let Some(conversation) = conversation {
        conversation.forget_unused();
    }
    if pending
        && !config.keep_session_home
        && let Err(error) = scrub_retained_home(&home.storage_home)
    {
        eprintln!("cruise: warning: could not trim a kept jcode session home: {error}");
    }
    if finalize_result.is_err() {
        record_failure(
            &mut turn.failure_recorded,
            "cleanup",
            "session_home_finalize_failed",
        );
    }
    match (run_result, finalize_result) {
        (Ok(terminal), Ok(())) => Ok(terminal),
        (Err(message), Ok(())) => Err(message),
        (Ok(_), Err(error)) => Err(error.to_string()),
        (Err(message), Err(error)) => Err(format!(
            "{message}; could not persist jcode session home: {error}"
        )),
    }
}

#[derive(Default)]
struct TurnState {
    session_id: Option<String>,
    failure_recorded: bool,
    /// The runtime's own processes, known once a prompt is about to be sent.
    runtime_processes: Vec<reap::Identity>,
    prompt_sent: bool,
    #[cfg(all(unix, feature = "microvm-experimental"))]
    tool_calls: microvm::ToolCalls,
}

/// What has to be known about an attempt to stop what it left running.
struct Attempt<'a> {
    /// `None` for a sandbox, whose pid namespace ends with it.
    processes: Option<&'a [reap::Identity]>,
    prompt_sent: bool,
    failed: bool,
    cancel: Option<&'a CancellationToken>,
}

/// Run `shutdown` and, after a failed, timed-out or interrupted attempt, stop
/// the commands it left running. Returns what `shutdown` did and whether the
/// commands are confirmed gone.
fn stop_attempt<T>(
    home: &Path,
    attempt: &Attempt<'_>,
    shutdown: impl FnOnce() -> T,
) -> (T, std::result::Result<(), String>) {
    // A cancelled turn can still end with an ordinary completion.
    let cancelled = || attempt.cancel.is_some_and(CancellationToken::is_cancelled);
    let processes = attempt.processes.filter(|processes| !processes.is_empty());
    let commands = processes.map(|processes| reap::commands(home, processes));
    let failed = attempt.failed || cancelled();
    let mut unconfirmed = Ok(());
    if failed && let Some(processes) = processes {
        // While the daemon still parents them.
        unconfirmed = reap::stop_commands(home, processes, &[]);
    }
    let stopped = shutdown();
    // A deadline or an interrupt can also arrive while the runtime shuts down,
    // and what it started meanwhile is caught here too.
    if failed || cancelled() {
        if let Some(commands) = commands {
            unconfirmed = unconfirmed.and(reap::stop_commands(home, &[], &commands));
        } else if attempt.prompt_sent && attempt.processes.is_some() {
            // Not even the runtime could be seen, so nothing it started can be
            // ruled out.
            unconfirmed = reap::stop_commands(home, &[], &[]).and(Err(
                "could not confirm that its commands stopped: its runtime processes were not found"
                    .to_string(),
            ));
        }
    }
    (stopped, unconfirmed)
}

fn start_attempt_runtime(
    config: &JcodeRunnerConfig,
    home: &SessionHome,
    mode: &LaunchMode,
    trusted_sources: &str,
    failure_recorded: &mut bool,
    tx: &SyncSender<StreamChunk>,
    sandbox_attempt: bool,
) -> std::result::Result<Runtime, String> {
    // Reclaiming a resumed home may restore the only valid login.
    // MicroVM mode refreshes in `launch_client`, with the staged release.
    if matches!(mode, LaunchMode::Default) {
        credential_sync::refresh_ahead(config, &home.source_home, config.binary.as_deref())
            .inspect_err(|_| {
                record_failure(failure_recorded, "session", "credential_refresh_failed");
            })?;
    }
    launch_client(
        config,
        home,
        mode,
        trusted_sources,
        failure_recorded,
        sandbox_attempt,
    )
    .inspect_err(|_| {
        record_failure(failure_recorded, "launch", "sdk_launch_failed");
        if sandbox_attempt {
            let _ = tx.send(StreamChunk::RetryBarrier);
        }
    })
}

struct Runtime {
    client: JcodeClient,
    #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
    sandbox: Option<linux::Runtime>,
    #[cfg(all(unix, feature = "microvm-experimental"))]
    staged_host: Option<microvm::StagedHostRelease>,
}

impl Runtime {
    fn stop(self, home: &SessionHome) -> std::result::Result<(), String> {
        drop(self.client);
        #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
        if let Some(sandbox) = self.sandbox {
            return sandbox.stop();
        }
        let stopped = clear_private_daemon(&home.storage_home).map_err(|error| error.to_string());
        // Only a stopped runtime has finished writing its private stores.
        if let Err(error) =
            credential_sync::reclaim_rotated_credentials(&home.source_home, &home.storage_home)
        {
            eprintln!("cruise: warning: could not persist a rotated jcode login: {error}");
        }
        stopped
    }
}

fn client_environment(
    config: &JcodeRunnerConfig,
    home: &SessionHome,
    isolated: bool,
) -> HashMap<OsString, OsString> {
    let skip_user_lists = config.computer_use
        && config.permission == crate::config::PermissionMode::Full
        && !config.tool_policy.deny_web
        && !config.tool_policy.deny_subagent;
    let process_disabled_tools = if skip_user_lists {
        None
    } else {
        std::env::var(JCODE_DISABLED_TOOLS_ENV).ok()
    };
    let needs_gate = config.permission == crate::config::PermissionMode::Full
        && !config.tool_policy.shell_rules.is_empty();
    let process_pre_tool = std::env::var("JCODE_HOOK_PRE_TOOL").ok();
    let config_toml = if !needs_gate
        && (skip_user_lists
            || config.env.contains_key(JCODE_DISABLED_TOOLS_ENV)
            || process_disabled_tools.is_some())
    {
        None
    } else {
        let settings_home = if isolated {
            &home.source_home
        } else {
            &home.storage_home
        };
        fs::read_to_string(settings_home.join(JCODE_CONFIG_FILE)).ok()
    };
    let gate_command = if needs_gate {
        match std::env::current_exe() {
            Ok(exe) => Some(format!(
                "'{}' internal jcode-pre-tool",
                exe.to_string_lossy().replace('\'', "'\\''")
            )),
            Err(error) => {
                eprintln!(
                    "cruise: warning: could not locate executable for jcode shell gate: {error}"
                );
                None
            }
        }
    } else {
        None
    };
    if needs_gate
        && (config.env.contains_key("JCODE_HOOKS_DISABLED")
            || std::env::var_os("JCODE_HOOKS_DISABLED").is_some())
    {
        eprintln!("cruise: warning: JCODE_HOOKS_DISABLED disables the jcode shell gate");
    }
    launch_environment(
        &config.env,
        config.provider.as_deref(),
        config.model.as_deref(),
        config.computer_use,
        UserLaunchSettings {
            disabled_tools: process_disabled_tools.as_deref(),
            pre_tool: process_pre_tool.as_deref(),
            config_toml: config_toml.as_deref(),
        },
        LaunchRestrictions {
            permission: config.permission,
            policy: &config.tool_policy,
            gate_command: gate_command.as_deref(),
        },
    )
}

fn launch_client(
    config: &JcodeRunnerConfig,
    home: &SessionHome,
    mode: &LaunchMode,
    trusted_sources: &str,
    failure_recorded: &mut bool,
    isolated: bool,
) -> std::result::Result<Runtime, String> {
    #[cfg(not(all(unix, feature = "microvm-experimental")))]
    let _ = trusted_sources;
    // The directory jcode starts in: in MicroVM mode its private empty repository.
    crate::trust::check_with(config.cwd.as_deref(), config.trust_workspace)
        .map_err(|error| error.to_string())?;
    if !isolated {
        #[cfg(unix)]
        validate_sdk_socket_paths(home.sdk_home()).inspect_err(|_| {
            record_failure(failure_recorded, "launch", "launch_setup_failed");
        })?;
        clear_private_daemon(&home.storage_home).map_err(|error| {
            record_failure(failure_recorded, "cleanup", "stale_runtime_cleanup_failed");
            format!("could not clean up stale private jcode runtime: {error}")
        })?;
    }
    let binary = config.binary.clone();
    #[cfg(all(unix, feature = "microvm-experimental"))]
    let (staged_host, binary) = if let LaunchMode::MicroVm(guest) = mode {
        let (staged, binary) = microvm::StagedHostRelease::new(&guest.release, &home.storage_root)?;
        // Only the verified private copy may touch the user's credential store.
        credential_sync::refresh_ahead(config, &home.source_home, Some(&binary)).inspect_err(
            |_| record_failure(failure_recorded, "session", "credential_refresh_failed"),
        )?;
        (Some(staged), Some(binary))
    } else {
        (None, binary)
    };
    let env = match mode {
        LaunchMode::Default => client_environment(config, home, isolated),
        #[cfg(all(unix, feature = "microvm-experimental"))]
        LaunchMode::MicroVm(guest) => {
            let records = staged_host
                .as_ref()
                .map(microvm::StagedHostRelease::records)
                .ok_or("missing staged MicroVM host jcode release")?;
            microvm::launch_environment(config, home, guest, trusted_sources, &records)
        }
    };
    #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
    if isolated {
        let (client, sandbox) = linux::launch(config, home, env).inspect_err(|_| {
            record_failure(failure_recorded, "launch", "sandbox_setup_failed");
        })?;
        return Ok(Runtime {
            client,
            sandbox: Some(sandbox),
            #[cfg(all(unix, feature = "microvm-experimental"))]
            staged_host: None,
        });
    }
    // The short alias selects sockets, not jcode's real auth directory.
    let mut env = env;
    env.insert(JCODE_HOME_ENV.into(), home.storage_home.as_os_str().into());
    let options = LaunchOptions {
        binary,
        jcode_home: Some(home.sdk_home().to_path_buf()),
        working_dir: config.cwd.clone(),
        inherit_logins: false,
        env,
        ..Default::default()
    };
    #[cfg(all(test, unix, feature = "microvm-experimental"))]
    if matches!(mode, LaunchMode::MicroVm(_)) {
        microvm_contract_tests::observe_launch(&options);
    }
    JcodeClient::launch(options)
        .map(|client| Runtime {
            client,
            #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
            sandbox: None,
            #[cfg(all(unix, feature = "microvm-experimental"))]
            staged_host,
        })
        .map_err(|error| {
            record_sdk_failure(failure_recorded, "launch", &error);
            sdk_startup_error(mode, &error)
        })
}

fn sdk_startup_error(mode: &LaunchMode, error: &jcode_sdk::Error) -> String {
    let hint = if matches!(
        &error.kind,
        jcode_sdk::ErrorKind::JcodeNotFound
            | jcode_sdk::ErrorKind::HandshakeFailed
            | jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnsupportedVersion)
    ) {
        format!("; {}", mode.sdk_remedy("install or upgrade"))
    } else {
        String::new()
    };
    format!("could not start the jcode SDK runtime{hint}: {error}")
}

fn sdk_failure_reason(kind: &jcode_sdk::ErrorKind) -> &'static str {
    match kind {
        jcode_sdk::ErrorKind::ConnectFailed => "sdk_connect_failed",
        jcode_sdk::ErrorKind::HandshakeFailed => "sdk_handshake_failed",
        jcode_sdk::ErrorKind::Timeout => "sdk_timeout",
        jcode_sdk::ErrorKind::Disconnected => "sdk_disconnected",
        jcode_sdk::ErrorKind::UnexpectedReply => "sdk_unexpected_reply",
        jcode_sdk::ErrorKind::Harness(code) => match code {
            jcode_sdk::api::ErrorCode::UnsupportedVersion => "sdk_harness_unsupported_version",
            jcode_sdk::api::ErrorCode::UnknownRequest => "sdk_harness_unknown_request",
            jcode_sdk::api::ErrorCode::UnknownSession => "sdk_harness_unknown_session",
            jcode_sdk::api::ErrorCode::InvalidRequest => "sdk_harness_invalid_request",
            jcode_sdk::api::ErrorCode::Internal => "sdk_harness_internal",
        },
        jcode_sdk::ErrorKind::Transport => "sdk_transport",
        jcode_sdk::ErrorKind::LaunchFailed => "sdk_launch_failed",
        jcode_sdk::ErrorKind::JcodeNotFound => "sdk_jcode_not_found",
        jcode_sdk::ErrorKind::StartupFailed => "sdk_startup_failed",
        jcode_sdk::ErrorKind::StartupTimeout => "sdk_startup_timeout",
        jcode_sdk::ErrorKind::InvalidInstanceHome => "sdk_invalid_instance_home",
        jcode_sdk::ErrorKind::InvalidOption => "sdk_invalid_option",
        jcode_sdk::ErrorKind::UnsupportedTransport => "sdk_unsupported_transport",
        jcode_sdk::ErrorKind::EventBufferOverflow => "sdk_event_buffer_overflow",
    }
}

// Cleanup and finalization must not replace the first observed failure.
fn record_failure(recorded: &mut bool, stage: &'static str, reason: &'static str) {
    if !*recorded {
        *recorded = true;
        crate::telemetry::record_jcode_failure(stage, reason);
    }
}

fn record_sdk_failure(recorded: &mut bool, stage: &'static str, error: &jcode_sdk::Error) {
    record_failure(recorded, stage, sdk_failure_reason(&error.kind));
}

fn turn_stop_failure_reason(reason: TurnStopReason) -> &'static str {
    match reason {
        TurnStopReason::Interrupted => "turn_interrupted",
        TurnStopReason::Failure => "turn_failure",
        TurnStopReason::Crash => "turn_crash",
        TurnStopReason::ProviderGuardrail => "turn_provider_guardrail",
        TurnStopReason::LimitReached => "turn_limit_reached",
        TurnStopReason::Unknown => "turn_unknown",
    }
}

fn api_error_failure_reason(code: jcode_sdk::api::ErrorCode) -> &'static str {
    match code {
        jcode_sdk::api::ErrorCode::UnsupportedVersion => "harness_unsupported_version",
        jcode_sdk::api::ErrorCode::UnknownRequest => "harness_unknown_request",
        jcode_sdk::api::ErrorCode::UnknownSession => "harness_unknown_session",
        jcode_sdk::api::ErrorCode::InvalidRequest => "harness_invalid_request",
        jcode_sdk::api::ErrorCode::Internal => "harness_internal",
    }
}

#[derive(Clone, Copy)]
struct UserLaunchSettings<'a> {
    disabled_tools: Option<&'a str>,
    pre_tool: Option<&'a str>,
    config_toml: Option<&'a str>,
}

#[derive(Clone, Copy)]
struct LaunchRestrictions<'a> {
    permission: crate::config::PermissionMode,
    policy: &'a crate::tool_policy::ToolPolicy,
    gate_command: Option<&'a str>,
}

fn launch_environment(
    workflow_env: &HashMap<String, String>,
    provider: Option<&str>,
    model: Option<&str>,
    computer_use: bool,
    user: UserLaunchSettings<'_>,
    restrictions: LaunchRestrictions<'_>,
) -> HashMap<OsString, OsString> {
    let LaunchRestrictions {
        permission,
        policy,
        gate_command,
    } = restrictions;
    let mut env: HashMap<OsString, OsString> = workflow_env
        .iter()
        .filter(|(key, _)| key.as_str() != JCODE_HOME_ENV)
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    env.insert(OsString::from(NO_TELEMETRY_ENV), OsString::from("1"));
    env.insert(OsString::from(JCODE_CHECK_UPDATES_ENV), OsString::from("0"));
    if !workflow_env.contains_key(OPENAI_SERVICE_TIER_ENV)
        && std::env::var_os(OPENAI_SERVICE_TIER_ENV).is_none()
    {
        env.insert(
            OsString::from(OPENAI_SERVICE_TIER_ENV),
            OsString::from(OPENAI_SERVICE_TIER_DEFAULT),
        );
    }
    if let Some(provider) = provider {
        env.insert(OsString::from(JCODE_PROVIDER_ENV), OsString::from(provider));
    }
    if let Some(model) = model {
        env.insert(
            OsString::from(JCODE_MODEL_ENV),
            OsString::from(routed_model_arg(provider, model).as_ref()),
        );
    }
    let restricted = permission != crate::config::PermissionMode::Full;
    if restricted || !computer_use || policy.deny_web || policy.deny_subagent {
        let mut disabled_tools = computer_use_disabled_tools(
            workflow_env
                .get(JCODE_DISABLED_TOOLS_ENV)
                .map(String::as_str),
            user.disabled_tools,
            user.config_toml,
            restricted || !computer_use,
        );
        let extra = [
            (policy.deny_web, "webfetch"),
            (policy.deny_web, "websearch"),
            (policy.deny_web, "browser"),
            (policy.deny_subagent, "swarm"),
        ];
        for tool in permission_disabled_tools(permission).iter().copied().chain(
            extra
                .into_iter()
                .filter_map(|(deny, tool)| deny.then_some(tool)),
        ) {
            if !disabled_tools.split(',').any(|existing| existing == tool) {
                if !disabled_tools.is_empty() {
                    disabled_tools.push(',');
                }
                disabled_tools.push_str(tool);
            }
        }
        env.insert(
            OsString::from(JCODE_DISABLED_TOOLS_ENV),
            OsString::from(disabled_tools),
        );
    }
    if permission == crate::config::PermissionMode::Full
        && !policy.shell_rules.is_empty()
        && let Some(gate) = gate_command
    {
        let mut hooks = workflow_env
            .get("JCODE_HOOK_PRE_TOOL")
            .map(String::as_str)
            .or(user.pre_tool)
            .map_or_else(
                || configured_pre_tool_hooks(user.config_toml),
                parse_pre_tool_hooks,
            );
        let hook = if hooks.is_empty() {
            gate.to_string()
        } else {
            hooks.push(gate.to_string());
            toml::Value::Array(hooks.into_iter().map(toml::Value::String).collect()).to_string()
        };
        match serde_json::to_string(&policy.shell_rules) {
            Ok(rules) => {
                env.insert(OsString::from("JCODE_HOOK_PRE_TOOL"), OsString::from(hook));
                env.insert(
                    OsString::from("CRUISE_JCODE_SHELL_DENY"),
                    OsString::from(rules),
                );
            }
            Err(error) => {
                eprintln!("cruise: warning: could not serialize jcode shell policy: {error}");
            }
        }
    }
    env
}

fn parse_pre_tool_hooks(value: &str) -> Vec<String> {
    if value.trim_start().starts_with('[')
        && let Ok(table) = toml::from_str::<toml::Table>(&format!("hooks = {value}"))
        && let Some(hooks) = table.get("hooks").and_then(toml::Value::as_array)
    {
        return hooks
            .iter()
            .filter_map(toml::Value::as_str)
            .map(str::to_string)
            .collect();
    }
    if value.trim().is_empty() {
        Vec::new()
    } else {
        vec![value.to_string()]
    }
}

fn configured_pre_tool_hooks(config: Option<&str>) -> Vec<String> {
    let Some(value) = config
        .and_then(|value| toml::from_str::<toml::Table>(value).ok())
        .and_then(|mut table| {
            table
                .get_mut("hooks")
                .and_then(toml::Value::as_table_mut)
                .and_then(|hooks| hooks.remove("pre_tool"))
        })
    else {
        return Vec::new();
    };
    match value {
        toml::Value::String(value) => vec![value],
        toml::Value::Array(values) => values
            .into_iter()
            .filter_map(|value| value.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

/// Tools a permission mode removes on top of the user's disabled list.
fn permission_disabled_tools(permission: crate::config::PermissionMode) -> &'static [&'static str] {
    match permission {
        crate::config::PermissionMode::ReadOnly => {
            &["bash", "edit", "write", "apply_patch", "replace"]
        }
        crate::config::PermissionMode::Edit => &["bash"],
        crate::config::PermissionMode::Full => &[],
    }
}

fn computer_use_disabled_tools(
    workflow_value: Option<&str>,
    process_value: Option<&str>,
    config_toml: Option<&str>,
    disable_computer_use: bool,
) -> String {
    let mut disabled_tools = workflow_value.or(process_value).map_or_else(
        || config_toml.map_or_else(Vec::new, configured_disabled_tools),
        |value| {
            value
                .split([',', '\n'])
                .map(str::trim)
                .filter(|tool| !tool.is_empty())
                .map(str::to_string)
                .collect()
        },
    );

    let mut unique_tools = Vec::with_capacity(disabled_tools.len() + 1);
    for tool in disabled_tools.drain(..) {
        if !unique_tools.contains(&tool) {
            unique_tools.push(tool);
        }
    }
    if disable_computer_use && !unique_tools.iter().any(|tool| tool == COMPUTER_USE_TOOL) {
        unique_tools.push(COMPUTER_USE_TOOL.to_string());
    }
    unique_tools.join(",")
}

fn configured_disabled_tools(config_toml: &str) -> Vec<String> {
    let Ok(config) = toml::from_str::<toml::Table>(config_toml) else {
        return Vec::new();
    };
    config
        .get("tools")
        .and_then(toml::Value::as_table)
        .and_then(|tools| tools.get("disabled"))
        .and_then(toml::Value::as_array)
        .map(|disabled| {
            disabled
                .iter()
                .filter_map(toml::Value::as_str)
                .flat_map(|value| value.split([',', '\n']))
                .map(str::trim)
                .filter(|tool| !tool.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn check_sdk_capabilities(
    client: &JcodeClient,
    needs_tools: bool,
    mode: &LaunchMode,
    failure_recorded: &mut bool,
) -> std::result::Result<(), String> {
    let (capability, reason) = if !client.supports("sessions") {
        ("sessions", "sdk_sessions_unsupported")
    } else if needs_tools && !client.supports("session_tools") {
        ("session tools", "sdk_session_tools_unsupported")
    } else {
        return Ok(());
    };
    record_failure(failure_recorded, "session", reason);
    Err(format!(
        "the jcode harness does not support {capability}; {}",
        mode.sdk_remedy("upgrade")
    ))
}

#[expect(
    clippy::too_many_lines,
    reason = "one ordered loop handles text, tools, stops, and cancellation"
)]
fn run_client_turn(
    client: &JcodeClient,
    (config, mode): (&JcodeRunnerConfig, &LaunchMode),
    prompt: &str,
    tx: &SyncSender<StreamChunk>,
    home: &mut SessionHome,
    turn: &mut TurnState,
) -> std::result::Result<StreamChunk, String> {
    let TurnState {
        session_id,
        failure_recorded,
        runtime_processes,
        prompt_sent,
        #[cfg(all(unix, feature = "microvm-experimental"))]
        tool_calls,
    } = turn;
    #[cfg(all(test, unix, feature = "microvm-experimental"))]
    let fixture_client = matches!(mode, LaunchMode::MicroVm(_))
        .then(tests::microvm_attached_fixture)
        .flatten();
    #[cfg(all(test, unix, feature = "microvm-experimental"))]
    let client = fixture_client.as_ref().unwrap_or(client);
    check_sdk_capabilities(client, !config.tools.is_empty(), mode, failure_recorded)?;
    let working_dir = config
        .cwd
        .as_deref()
        .map(|path| path.to_string_lossy().into_owned());
    let conversation = config.conversation.as_deref();
    let continuation = conversation.and_then(StepConversation::pending);
    let resume_session_id = continuation
        .as_ref()
        .map(|record| record.session_id.as_str())
        .or(config.resume_session_id.as_deref());
    let session = match resume_session_id {
        Some(id) => match client.attach_session(id) {
            Ok(session) => {
                #[cfg(all(unix, feature = "microvm-experimental"))]
                if matches!(mode, LaunchMode::MicroVm(_))
                    && !config.cwd.as_deref().is_some_and(|cwd| {
                        microvm::working_dir_matches(session.working_dir.as_deref(), cwd)
                    })
                {
                    return Err(
                        "MicroVM attached jcode session has missing or invalid working_dir".into(),
                    );
                }
                session
            }
            Err(error)
                if continuation.is_none()
                    && !home.resume_session_found
                    && matches!(
                        &error.kind,
                        jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnknownSession)
                    ) =>
            {
                client.create_session(working_dir).map_err(|error| {
                    record_sdk_failure(failure_recorded, "session", &error);
                    error.to_string()
                })?
            }
            Err(error) => {
                record_sdk_failure(failure_recorded, "session", &error);
                if let Some(conversation) = conversation
                    && matches!(
                        &error.kind,
                        jcode_sdk::ErrorKind::Harness(jcode_sdk::api::ErrorCode::UnknownSession)
                    )
                {
                    conversation.block("the saved conversation could not be reopened");
                }
                return Err(error.to_string());
            }
        },
        None => match client.create_session(working_dir) {
            Ok(session) => session,
            Err(error) => {
                record_sdk_failure(failure_recorded, "session", &error);
                let message = error.to_string();
                // This was a session RPC, not a prompt send. The worker reports
                // this outcome only if runtime and session-home cleanup succeed.
                if matches!(
                    error.kind,
                    jcode_sdk::ErrorKind::Timeout | jcode_sdk::ErrorKind::Disconnected
                ) {
                    return Ok(StreamChunk::Unstarted(message));
                }
                return Err(message);
            }
        },
    };
    *session_id = Some(session.session_id.clone());
    write_session_id(home, &session.session_id).map_err(|error| {
        record_failure(failure_recorded, "session", "session_state_persist_failed");
        error.to_string()
    })?;
    tx.send(StreamChunk::Session(session.session_id.clone()))
        .map_err(|_| {
            record_failure(failure_recorded, "stream", "output_stream_closed");
            "jcode output stream was closed".to_string()
        })?;

    if let Some(record) = &continuation {
        let history = client.get_history(&session.session_id).map_err(|error| {
            record_sdk_failure(failure_recorded, "session", &error);
            error.to_string()
        })?;
        if !history
            .iter()
            .any(|message| message.role == "user" && message.content.contains(&record.prompt))
        {
            let reason = "the saved conversation does not hold the first request";
            if let Some(conversation) = conversation {
                conversation.block(reason);
            }
            return Err(reason.to_string());
        }
    }

    if !config.tools.is_empty() {
        let custom = config
            .tools
            .iter()
            .map(|tool| {
                let parameters = tool.parameters.as_object().cloned().ok_or_else(|| {
                    format!("tool '{}' parameters must be a JSON object", tool.name)
                })?;
                Ok(SessionToolDefinition {
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters,
                })
            })
            .collect::<std::result::Result<Vec<_>, String>>()
            .inspect_err(|_error| {
                record_failure(
                    failure_recorded,
                    "configuration",
                    "tool_configuration_invalid",
                );
            })?;
        client
            .configure_tools(
                &session.session_id,
                ToolConfiguration {
                    custom,
                    ..Default::default()
                },
            )
            .map_err(|error| {
                record_sdk_failure(failure_recorded, "configuration", &error);
                error.to_string()
            })?;
    }

    let runtime = if config.model.is_some() || config.subagent_model.is_some() {
        Some(
            client
                .get_runtime_info(&session.session_id)
                .map_err(|error| {
                    record_sdk_failure(failure_recorded, "configuration", &error);
                    error.to_string()
                })?,
        )
    } else {
        None
    };
    if let (Some(model), Some(runtime)) = (config.model.as_deref(), runtime.as_ref()) {
        let model_request =
            model_switch_request(config.provider.as_deref(), model, &runtime.routes);
        client
            .set_model(&session.session_id, &model_request)
            .map_err(|error| {
                record_sdk_failure(failure_recorded, "configuration", &error);
                error.to_string()
            })?;
    }
    if let Some(effort) = config.effort {
        client
            .set_reasoning_effort(&session.session_id, effort.as_str())
            .map_err(|error| {
                record_sdk_failure(failure_recorded, "configuration", &error);
                error.to_string()
            })?;
    }

    if let (Some(model), Some(runtime)) = (config.subagent_model.as_deref(), runtime.as_ref()) {
        let model_request =
            model_switch_request(config.subagent_provider.as_deref(), model, &runtime.routes);
        client
            .runtime_command(
                &session.session_id,
                jcode_sdk::api::RuntimeCommand::Agents,
                vec!["swarm".to_string(), model_request],
            )
            .map_err(|error| {
                record_sdk_failure(failure_recorded, "configuration", &error);
                format!("failed to set the jcode subagent model: {error}")
            })?;
    }

    // Subscribe before sending so early text and tool events cannot be missed.
    let events = client.events(Some(&session.session_id));
    if config
        .cancel
        .as_ref()
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err("jcode prompt cancelled before submission".into());
    }
    *runtime_processes = reap::runtime_processes(&home.storage_home);
    // Set before sending: a failed send may still have reached the model.
    *prompt_sent = true;
    let sent = if continuation.is_some() {
        if let Some(conversation) = conversation {
            conversation.resume();
        }
        client.send_message_with_reminder(
            &session.session_id,
            "",
            Vec::new(),
            Some(step_conversation::CONTINUATION),
            None,
        )
    } else {
        if let Some(conversation) = conversation {
            conversation.begin(&session.session_id, &home.source_home, prompt);
        }
        client.send_message(&session.session_id, prompt, Vec::new(), None)
    };
    sent.map_err(|error| {
        record_sdk_failure(failure_recorded, "send", &error);
        error.to_string()
    })?;

    let mut text = TurnText::default();
    let mut stopped = None;
    let mut cancel_deadline = None;
    loop {
        if cancel_deadline.is_none()
            && config
                .cancel
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
        {
            cancel_deadline = Some(Instant::now() + CANCEL_SETTLE_TIMEOUT);
            client.cancel(&session.session_id).map_err(|error| {
                record_sdk_failure(failure_recorded, "send", &error);
                error.to_string()
            })?;
        }
        if cancel_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            record_failure(failure_recorded, "stream", "session_cancel_timeout");
            return Err("jcode did not stop after the session cancellation request".to_string());
        }
        let Some(event) = events.next_timeout(Duration::from_millis(50)) else {
            if client.is_closed() {
                record_failure(failure_recorded, "stream", "sdk_disconnected");
                return Err("jcode harness disconnected before the turn finished".to_string());
            }
            continue;
        };
        #[cfg(all(unix, feature = "microvm-experimental"))]
        if let LaunchMode::MicroVm(guest) = mode {
            microvm::observe_tool_call(config, guest, tool_calls, &event)?;
        }
        match event {
            ApiEvent::TokenUsage {
                input,
                output,
                cache_read_input,
                cache_creation_input,
                ..
            } => {
                if tx
                    .send(StreamChunk::Usage(usage_round_from_token_usage(
                        input,
                        output,
                        cache_read_input,
                        cache_creation_input,
                    )))
                    .is_err()
                {
                    record_failure(failure_recorded, "stream", "output_stream_closed");
                    if let Err(error) = client.cancel(&session.session_id) {
                        record_sdk_failure(failure_recorded, "cleanup", &error);
                    }
                    return Err(
                        "jcode output stream was closed; the active session was cancelled"
                            .to_string(),
                    );
                }
            }
            ApiEvent::TextDelta {
                text: delta,
                message_id,
                ..
            } => {
                text.append(message_id, &delta);
                if tx.send(StreamChunk::Delta(delta)).is_err() {
                    record_failure(failure_recorded, "stream", "output_stream_closed");
                    if let Err(error) = client.cancel(&session.session_id) {
                        record_sdk_failure(failure_recorded, "cleanup", &error);
                    }
                    return Err(
                        "jcode output stream was closed; the active session was cancelled"
                            .to_string(),
                    );
                }
            }
            ApiEvent::TextReplace {
                text: replacement,
                message_id,
                ..
            } => text.replace(message_id, replacement),
            ApiEvent::TextDone { message_id, .. } => text.finish_message(message_id.as_ref()),
            ApiEvent::ToolStart { call_id, name, .. }
            | ApiEvent::ToolExec { call_id, name, .. } => {
                note_tool(config, &call_id, &name);
            }
            ApiEvent::ToolDone {
                call_id, output, ..
            } => {
                if let Some(conversation) = config.conversation.as_deref() {
                    conversation.call_finished(&call_id, &output);
                }
            }
            ApiEvent::ToolCall {
                session_id: tool_session,
                call_id,
                name,
                input,
            } => {
                note_tool(config, &call_id, &name);
                let tool = config.tools.iter().find(|tool| tool.name == name);
                let (output, error) = match tool {
                    Some(tool) => match (tool.handler)(input) {
                        Ok(output) => (output, None),
                        Err(message) => (String::new(), Some(message)),
                    },
                    None => (
                        String::new(),
                        Some(format!("unknown cruise session tool '{name}'")),
                    ),
                };
                client
                    .submit_tool_result(&tool_session, &call_id, &output, error)
                    .map_err(|error| {
                        record_sdk_failure(failure_recorded, "send", &error);
                        error.to_string()
                    })?;
            }
            ApiEvent::TurnStopped {
                reason, message, ..
            } => {
                record_failure(
                    failure_recorded,
                    "turn_stop",
                    turn_stop_failure_reason(reason),
                );
                stopped = Some((reason, message));
            }
            ApiEvent::TurnDone { .. } => {
                return Ok(match stopped {
                    Some((reason, message)) => {
                        stop_chunk(reason, message, config.provider.as_deref())
                    }
                    None => text.done(tx),
                });
            }
            ApiEvent::Error { code, message } => {
                record_failure(
                    failure_recorded,
                    "api_event",
                    api_error_failure_reason(code),
                );
                if let Some((reason, stop_message)) = stopped {
                    let detail = if stop_message.trim().is_empty() {
                        message.clone()
                    } else {
                        stop_message
                    };
                    if jcode_fallback::is_limit_message(&detail) {
                        return Ok(StreamChunk::Limit(LimitError {
                            provider: config.provider.as_deref().unwrap_or("jcode").to_string(),
                            detail,
                        }));
                    }
                    if reason == TurnStopReason::LimitReached {
                        return Ok(StreamChunk::Error(format!(
                            "jcode turn stopped ({reason:?}): {detail}"
                        )));
                    }
                }
                return Ok(error_chunk(
                    format!("{code:?}: {message}"),
                    config.provider.as_deref(),
                ));
            }
            _ => {}
        }
    }
}

fn note_tool(config: &JcodeRunnerConfig, call: &str, name: &str) {
    if let Some(conversation) = config.conversation.as_deref() {
        conversation.note_tool(
            call,
            name,
            config.tools.iter().any(|tool| tool.name == name),
        );
    }
}

fn stop_chunk(reason: TurnStopReason, message: String, provider: Option<&str>) -> StreamChunk {
    if jcode_fallback::is_limit_message(&message) {
        StreamChunk::Limit(LimitError {
            provider: provider.unwrap_or("jcode").to_string(),
            detail: message,
        })
    } else {
        let detail = if message.trim().is_empty() {
            format!("jcode turn stopped: {reason:?}")
        } else {
            format!("jcode turn stopped ({reason:?}): {message}")
        };
        StreamChunk::Error(detail)
    }
}

fn error_chunk(message: String, provider: Option<&str>) -> StreamChunk {
    if jcode_fallback::is_limit_message(&message) {
        StreamChunk::Limit(LimitError {
            provider: provider.unwrap_or("jcode").to_string(),
            detail: message,
        })
    } else {
        StreamChunk::Error(message)
    }
}

fn model_switch_request(provider: Option<&str>, model: &str, routes: &[ModelRouteInfo]) -> String {
    let Some(provider) = provider else {
        return model.to_string();
    };
    let legacy_route = routed_model_arg(Some(provider), model);
    if legacy_route != model {
        return legacy_route.into_owned();
    }
    let route = routes
        .iter()
        .find(|route| route.model == model && route_matches_provider(route, provider));
    let prefix = route.and_then(route_prefix).unwrap_or(provider);
    format!("{prefix}:{model}")
}

fn route_matches_provider(route: &ModelRouteInfo, requested: &str) -> bool {
    let requested = normalized_provider(requested);
    let profile = route.api_method.strip_prefix("openai-compatible:");
    [
        Some(route.provider.as_str()),
        Some(route.api_method.as_str()),
        profile,
    ]
    .into_iter()
    .flatten()
    .any(|candidate| normalized_provider(candidate) == requested)
}

fn normalized_provider(provider: &str) -> String {
    provider
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .flat_map(char::to_lowercase)
        .collect()
}

fn route_prefix(route: &ModelRouteInfo) -> Option<&str> {
    let api_method = route.api_method.as_str();
    if let Some(profile) = api_method.strip_prefix("openai-compatible:") {
        return (!profile.is_empty()).then_some(profile);
    }
    Some(match api_method {
        "anthropic-api-key" | "claude-api" => "claude-api",
        "claude-oauth" => "claude-oauth",
        "openai-api-key" | "openai-api" => "openai-api",
        "openai-oauth" => "openai-oauth",
        "code-assist-oauth" => "gemini",
        "antigravity-https" => "antigravity",
        "https" if normalized_provider(&route.provider) == "antigravity" => "antigravity",
        "openrouter" | "copilot" | "cursor" | "bedrock" | "antigravity" | "gemini" => api_method,
        _ if !api_method.is_empty() && !api_method.contains(':') => api_method,
        _ => return None,
    })
}

/// Retains the legacy CLI's explicit provider-prefix semantics. Those prefixes
/// are the harness's model route ids; the provider and model are no longer
/// separate SDK arguments.
fn routed_model_arg<'a>(provider: Option<&str>, model: &'a str) -> Cow<'a, str> {
    let prefix = match provider {
        Some("anthropic-api") => "claude-api",
        Some("claude-subprocess") => "claude",
        Some(
            provider @ ("claude" | "openai" | "openai-api" | "copilot" | "openrouter" | "bedrock"),
        ) => provider,
        _ => return Cow::Borrowed(model),
    };
    Cow::Owned(format!("{prefix}:{model}"))
}

struct SessionHome {
    source_home: PathBuf,
    storage_root: PathBuf,
    storage_home: PathBuf,
    expected_home: Option<PathBuf>,
    temporary_alias: Option<PathBuf>,
    stable_alias_root: Option<PathBuf>,
    fresh: bool,
    resume_session_found: bool,
    active_lock: Option<std::fs::File>,
}

impl SessionHome {
    fn sdk_home(&self) -> &Path {
        self.temporary_alias
            .as_deref()
            .unwrap_or(&self.storage_home)
    }
}

impl Drop for SessionHome {
    fn drop(&mut self) {
        // A fork can retain the open file description until exec; explicitly unlock when its owner ends.
        if let Some(file) = self.active_lock.as_ref() {
            let _ = fs2::FileExt::unlock(file);
        }
    }
}

fn session_is_bubblewrapped(storage_home: &Path) -> std::io::Result<bool> {
    match fs::read(storage_home.join(SANDBOX_SESSION_MARKER)) {
        Ok(marker) if marker == b"bubblewrap" => Ok(true),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid jcode isolation marker",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn prepare_session_home(
    source_home: PathBuf,
    session_key: &str,
    resume_session_id: Option<&str>,
    mcp_servers: &crate::config::McpServers,
    isolated: bool,
) -> std::result::Result<SessionHome, String> {
    let storage_root = source_home.join(SESSION_HOME_DIR);
    let home = claim_session_home(source_home, storage_root, session_key, resume_session_id)
        .map_err(|error| error.to_string())?;
    let SessionHome {
        source_home,
        storage_home,
        fresh,
        ..
    } = &home;
    if isolated && !mcp_servers.is_empty() {
        return Err(
            "workflow MCP servers are not supported by the Bubblewrap jcode backend".into(),
        );
    }
    let has_isolation_marker =
        session_is_bubblewrapped(storage_home).map_err(|error| error.to_string())?;
    if !fresh && has_isolation_marker != isolated {
        return Err("a saved jcode conversation cannot be resumed in a different isolation mode; start a new conversation".into());
    }
    if isolated && !has_isolation_marker {
        let marker = storage_home.join(SANDBOX_SESSION_MARKER);
        fs::write(&marker, "bubblewrap").map_err(|error| error.to_string())?;
        set_private_file(&marker).map_err(|error| error.to_string())?;
    }

    if !isolated {
        // Relinking discards a resumed home's private store, which may hold the
        // only valid rotation if a previous attempt ended before reclaiming it.
        if !fresh
            && let Err(error) =
                credential_sync::reclaim_rotated_credentials(source_home, storage_home)
        {
            eprintln!("cruise: warning: could not persist a rotated jcode login: {error}");
        }
        let linked_credentials = jcode_sdk::inherit_credentials(source_home, storage_home)
            .map_err(|error| error.to_string())?;
        copy_private_model_catalog_caches(source_home, storage_home)
            .map_err(|error| error.to_string())?;
        let copied_external_credentials =
            materialize_external_credentials(storage_home, &linked_credentials)
                .map_err(|error| error.to_string())?;
        copy_external_auth_trust(storage_home, &copied_external_credentials)
            .map_err(|error| error.to_string())?;
        write_session_mcp(source_home, storage_home, mcp_servers)
            .map_err(|error| error.to_string())?;
    }

    #[cfg(unix)]
    if !isolated {
        let alias_root = short_home_alias_root();
        ensure_private_alias_root(&alias_root).map_err(|error| error.to_string())?;
        let alias_key = resume_session_id.map_or_else(
            || session_key[..16].to_string(),
            |id| stable_alias_key(source_home, id),
        );
        let alias = alias_root.join(alias_key);
        ensure_home_alias(&alias, storage_home).map_err(|error| error.to_string())?;
        let mut home = home;
        home.temporary_alias = Some(alias);
        home.stable_alias_root = Some(alias_root);
        return Ok(home);
    }
    Ok(home)
}

fn claim_session_home(
    source_home: PathBuf,
    storage_root: PathBuf,
    session_key: &str,
    resume_session_id: Option<&str>,
) -> std::io::Result<SessionHome> {
    ensure_private_dir(&storage_root)?;
    let root_lock = lock_session_root(&storage_root)?;
    prune_unclaimed_session_homes_locked(&storage_root, SystemTime::now())?;
    let expected = storage_root.join(session_key);
    let existing_home =
        resume_session_id.and_then(|id| find_session_home(&storage_root, &expected, id));
    let resume_session_found = existing_home.is_some();
    let storage_home = existing_home.unwrap_or_else(|| expected.clone());
    let fresh = !storage_home.exists();
    ensure_private_dir(&storage_home)?;
    let active_lock = lock_session_home(&storage_home)?;
    drop(root_lock);
    Ok(SessionHome {
        source_home,
        storage_root,
        storage_home,
        expected_home: resume_session_id.map(|_| expected),
        temporary_alias: None,
        stable_alias_root: None,
        fresh,
        resume_session_found,
        active_lock,
    })
}
fn copy_private_model_catalog_caches(
    source_home: &Path,
    storage_home: &Path,
) -> std::io::Result<()> {
    let source_dir = source_app_config_dir(source_home);
    let destination_dir = storage_home.join("config/jcode");
    ensure_private_dir(&destination_dir)?;
    for name in MODEL_CATALOG_CACHE_FILES {
        let source = source_dir.join(name);
        if !source.is_file() {
            continue;
        }
        let destination = destination_dir.join(name);
        let _ = fs::remove_file(&destination);
        fs::copy(&source, &destination)?;
        set_private_file(&destination)?;
    }
    Ok(())
}

fn source_app_config_dir(source_home: &Path) -> PathBuf {
    if std::env::var_os(JCODE_HOME_ENV).is_some() {
        source_home.join("config/jcode")
    } else {
        jcode_sdk::user_app_config_dir()
    }
}

fn materialize_external_credentials(
    storage_home: &Path,
    linked_credentials: &[PathBuf],
) -> std::io::Result<Vec<MaterializedExternalCredential>> {
    let mut copied = Vec::new();
    for linked_path in linked_credentials {
        if !linked_path.starts_with("external") {
            continue;
        }
        copied.push(materialize_external_credential(
            &storage_home.join(linked_path),
        )?);
    }
    Ok(copied)
}

fn materialize_external_credential(
    link_path: &Path,
) -> std::io::Result<MaterializedExternalCredential> {
    let original = fs::canonicalize(link_path)?;
    let _ = fs::remove_file(link_path);
    fs::copy(&original, link_path)?;
    set_private_file(link_path)?;
    let copy = fs::canonicalize(link_path)?;
    Ok(MaterializedExternalCredential {
        original_canonical_path: original,
        copy_canonical_path: copy,
    })
}

fn copy_external_auth_trust(
    storage_home: &Path,
    copied: &[MaterializedExternalCredential],
) -> std::io::Result<()> {
    if copied.is_empty() {
        return Ok(());
    }
    let config_path = storage_home.join(JCODE_CONFIG_FILE);
    let config = match fs::read_to_string(&config_path) {
        Ok(config) => config,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let Ok(mut instance_config) = toml::from_str::<toml::Table>(&config) else {
        return Ok(());
    };
    // jcode ignores path trust when the inherited config is unparsable.
    let trusted_source_paths = instance_config
        .get("auth")
        .and_then(toml::Value::as_table)
        .and_then(|auth| auth.get("trusted_external_source_paths"))
        .and_then(toml::Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        });
    let Some(trusted_source_paths) = trusted_source_paths else {
        return Ok(());
    };
    let auth = instance_config
        .entry("auth")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(auth) = auth.as_table_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "jcode config auth setting must be a table",
        ));
    };
    let trusted_instance_paths = auth
        .entry("trusted_external_source_paths")
        .or_insert_with(|| toml::Value::Array(Vec::new()));
    let Some(trusted_instance_paths) = trusted_instance_paths.as_array_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "jcode trusted_external_source_paths setting must be an array",
        ));
    };
    let mut changed = false;
    for credential in copied {
        for source_entry in &trusted_source_paths {
            let Some((source_id, source_path)) = source_entry.trim().split_once('|') else {
                continue;
            };
            if source_id.trim().is_empty()
                || !source_path
                    .trim()
                    .eq_ignore_ascii_case(&credential.original_canonical_path.to_string_lossy())
            {
                continue;
            }
            let instance_entry = format!(
                "{}|{}",
                source_id.trim(),
                credential
                    .copy_canonical_path
                    .to_string_lossy()
                    .to_ascii_lowercase()
            );
            if !trusted_instance_paths.iter().any(|entry| {
                entry
                    .as_str()
                    .is_some_and(|entry| entry.trim().eq_ignore_ascii_case(&instance_entry))
            }) {
                trusted_instance_paths.push(toml::Value::String(instance_entry));
                changed = true;
            }
        }
    }
    if changed {
        let serialized = toml::to_string(&instance_config)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        fs::write(&config_path, serialized)?;
        set_private_file(&config_path)?;
    }
    Ok(())
}

fn finish_session_home(
    home: &mut SessionHome,
    session_id: Option<&str>,
    keep: bool,
) -> std::io::Result<()> {
    if !keep {
        remove_home_aliases_for_target(&home.storage_home)?;
        if home.storage_home.exists() {
            fs::remove_dir_all(&home.storage_home)?;
        }
        return Ok(());
    }
    if let Some(session_id) = session_id {
        write_session_id(home, session_id)?;
        let expected = home
            .expected_home
            .clone()
            .unwrap_or_else(|| home.storage_root.join(session_storage_key(session_id)));
        if home.storage_home != expected && !expected.exists() {
            fs::rename(&home.storage_home, &expected)?;
            home.storage_home.clone_from(&expected);
        }
        #[cfg(unix)]
        if let Some(alias_root) = &home.stable_alias_root {
            let stable_alias = alias_root.join(stable_alias_key(&home.source_home, session_id));
            ensure_home_alias(&stable_alias, &home.storage_home)?;
            if home.temporary_alias.as_ref() != Some(&stable_alias)
                && let Some(alias) = &home.temporary_alias
            {
                remove_home_alias(alias)?;
            }
        }
    } else if home.fresh {
        remove_home_aliases_for_target(&home.storage_home)?;
        fs::remove_dir_all(&home.storage_home)?;
    }
    Ok(())
}

/// A home kept to continue its conversation holds only that conversation:
/// no credential, setting or log outlives the attempt. The next attempt's setup
/// writes them again.
fn scrub_retained_home(home: &Path) -> std::io::Result<()> {
    retain_entries(
        home,
        &[
            "sessions",
            "todos",
            SESSION_ID_FILE,
            HOME_LOCK_FILE,
            SANDBOX_SESSION_MARKER,
            "bubblewrap",
        ],
    )?;
    let sandbox = home.join("bubblewrap");
    if sandbox.is_dir() {
        retain_entries(&sandbox, &["jcode"])?;
        retain_entries(&sandbox.join("jcode"), &["sessions", "todos"])?;
    }
    Ok(())
}

/// Stop what an earlier Cruise process left running for a conversation, its
/// runtime included, and drop the logins and settings that attempt left behind.
fn stop_leftover_commands(source_home: &Path, session_id: &str) -> std::result::Result<(), String> {
    let root = source_home.join(SESSION_HOME_DIR);
    let expected = root.join(session_storage_key(session_id));
    let Some(home) = find_session_home(&root, &expected, session_id) else {
        return Ok(());
    };
    // A sandbox ends with the process that started it.
    if !session_is_bubblewrapped(&home).map_err(|error| error.to_string())? {
        reap::stop_commands(&home, &[], &[])?;
        if let Err(error) = credential_sync::reclaim_rotated_credentials(source_home, &home) {
            eprintln!("cruise: warning: could not persist a rotated jcode login: {error}");
        }
    }
    if let Err(error) = scrub_retained_home(&home) {
        eprintln!("cruise: warning: could not trim a kept jcode session home: {error}");
    }
    Ok(())
}

/// Remove every entry of `dir` not named in `keep`, without following links.
fn retain_entries(dir: &Path, keep: &[&str]) -> std::io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        if keep.iter().any(|name| entry.file_name() == *name) {
            continue;
        }
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(crate) fn cleanup_session_home_at(source_home: &Path, session_id: &str) -> std::io::Result<()> {
    let root = source_home.join(SESSION_HOME_DIR);
    let expected = root.join(session_storage_key(session_id));
    let Some(home) = find_session_home(&root, &expected, session_id) else {
        return Ok(());
    };
    let _active_lock = lock_session_home(&home)?;
    stop_private_daemon(&home)?;
    remove_home_aliases_for_target(&home)?;
    fs::remove_dir_all(home)
}

#[cfg(all(test, any(unix, windows)))]
fn prune_unclaimed_session_homes_at(root: &Path, now: SystemTime) -> std::io::Result<()> {
    if !root.exists() {
        return Ok(());
    }
    let _root_lock = lock_session_root(root)?;
    prune_unclaimed_session_homes_locked(root, now)
}

fn prune_unclaimed_session_homes_locked(root: &Path, now: SystemTime) -> std::io::Result<()> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries.flatten() {
        let home = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&home) else {
            continue;
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        if home.join(SESSION_ID_FILE).is_file() {
            continue;
        }
        let stale = metadata.modified().is_ok_and(|modified| {
            now.duration_since(modified).unwrap_or_default() >= STALE_SESSION_HOME_AGE
        });
        if stale && let Some(_home_lock) = lock_existing_session_home(&home)? {
            stop_private_daemon(&home)?;
            remove_home_aliases_for_target(&home)?;
            fs::remove_dir_all(home)?;
        }
    }
    Ok(())
}

fn lock_session_root(root: &Path) -> std::io::Result<Option<File>> {
    let path = root.join(ROOT_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    set_private_file(&path)?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(Some(file))
}

fn lock_session_home(home: &Path) -> std::io::Result<Option<File>> {
    let path = home.join(HOME_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    set_private_file(&path)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if is_lock_contended(&error) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "jcode session home is already active",
        )),
        Err(error) => Err(error),
    }
}

fn lock_existing_session_home(home: &Path) -> std::io::Result<Option<File>> {
    let path = home.join(HOME_LOCK_FILE);
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if is_lock_contended(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_lock_contended(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

fn find_session_home(root: &Path, expected: &Path, session_id: &str) -> Option<PathBuf> {
    let matches_session = |path: &Path| {
        fs::symlink_metadata(path)
            .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            && fs::read_to_string(path.join(SESSION_ID_FILE))
                .is_ok_and(|id| id.trim() == session_id)
    };
    if matches_session(expected) {
        return Some(expected.to_path_buf());
    }
    let entries = fs::read_dir(root).ok()?;
    entries
        .filter_map(std::result::Result::ok)
        .find_map(|entry| {
            let path = entry.path();
            matches_session(&path).then_some(path)
        })
}

#[cfg(unix)]
fn home_aliases_for_target(home: &Path) -> std::io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(short_home_alias_root()) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(entries
        .flatten()
        .filter_map(|entry| {
            let alias = entry.path();
            (fs::symlink_metadata(&alias).is_ok_and(|metadata| metadata.file_type().is_symlink())
                && fs::read_link(&alias).is_ok_and(|target| target == home))
            .then_some(alias)
        })
        .collect())
}

fn remove_home_aliases_for_target(home: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    for alias in home_aliases_for_target(home)? {
        fs::remove_file(alias)?;
    }
    #[cfg(not(unix))]
    let _ = home;
    Ok(())
}

#[cfg(unix)]
fn stop_private_daemon(home: &Path) -> std::io::Result<()> {
    stop_private_daemons(&private_daemon_sockets(home)?)
}

#[cfg(unix)]
fn private_daemon_sockets(home: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut sockets = Vec::new();
    let physical_socket = home.join("run/jcode.sock");
    sockets.push(physical_socket);
    if let Ok(runtime_dir) = fs::canonicalize(home.join("run")) {
        let raw = match fs::read(home.join("servers.json")) {
            Ok(raw) => Some(raw),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if let Some(raw) = raw
            && let Ok(registry) = serde_json::from_slice::<serde_json::Value>(&raw)
            && let Some(entries) = registry.as_object()
        {
            for entry in entries.values() {
                let Some(socket) = entry
                    .get("socket")
                    .and_then(serde_json::Value::as_str)
                    .map(PathBuf::from)
                else {
                    continue;
                };
                if socket.file_name().and_then(|name| name.to_str()) == Some("jcode.sock")
                    && socket.parent().is_some_and(|parent| {
                        fs::canonicalize(parent).is_ok_and(|p| p == runtime_dir)
                    })
                    && !sockets.contains(&socket)
                {
                    sockets.push(socket);
                }
            }
        }
    }
    let aliases = home_aliases_for_target(home)?;
    for alias in aliases {
        let socket = alias.join("run/jcode.sock");
        if !sockets.contains(&socket) {
            sockets.push(socket);
        }
    }
    Ok(sockets)
}

#[cfg(unix)]
fn stop_private_daemons(sockets: &[PathBuf]) -> std::io::Result<()> {
    for socket in sockets {
        for pid in private_daemon_pids(socket)? {
            signal_private_process(pid, socket, libc::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline && private_daemon_matches(pid, socket) {
                std::thread::sleep(Duration::from_millis(50));
            }
            if private_daemon_matches(pid, socket) {
                signal_private_process(pid, socket, libc::SIGKILL);
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline && private_daemon_matches(pid, socket) {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            if private_daemon_matches(pid, socket) {
                return Err(std::io::Error::other(format!(
                    "private jcode daemon {pid} survived SIGKILL"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn private_daemon_pids(socket: &Path) -> std::io::Result<Vec<i32>> {
    let output = Command::new("ps")
        .args(["-axo", "pid=,command="])
        .output()?;
    if !output.status.success() {
        return Err(std::io::Error::other("could not inspect jcode processes"));
    }
    let mut pids = Vec::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let mut fields = line.split_whitespace();
        let Some(pid) = fields.next().and_then(|pid| pid.parse::<i32>().ok()) else {
            continue;
        };
        let command = fields.collect::<Vec<_>>().join(" ");
        if jcode_server_command(&command) && private_daemon_matches(pid, socket) {
            pids.push(pid);
        }
    }
    Ok(pids)
}

#[cfg(windows)]
fn stop_private_daemon(home: &Path) -> std::io::Result<()> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    let mut sockets = vec![home.join("run").join("jcode.sock")];
    if let Ok(raw) = fs::read(home.join("servers.json"))
        && let Ok(registry) = serde_json::from_slice::<serde_json::Value>(&raw)
        && let Some(entries) = registry.as_object()
    {
        for entry in entries.values() {
            if let Some(socket) = entry.get("socket").and_then(serde_json::Value::as_str) {
                sockets.push(PathBuf::from(socket));
            }
        }
    }
    let identifiers: Vec<String> = std::iter::once(home.to_string_lossy().into_owned())
        .chain(sockets.iter().map(|s| s.to_string_lossy().into_owned()))
        .collect();

    let mut system = System::new().map_err(std::io::Error::other)?;
    system.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_exe(UpdateKind::Always)
            .with_environ(UpdateKind::Always),
    );
    // Identity is the executable plus `serve` plus this private home, runtime
    // or socket. A PID from `servers.json` alone is never trusted.
    let matched: Vec<sysinfo::Pid> = system
        .processes()
        .iter()
        .filter(|(_, process)| {
            let is_jcode = process
                .exe()
                .and_then(Path::file_stem)
                .or_else(|| {
                    process
                        .cmd()
                        .first()
                        .map(Path::new)
                        .and_then(Path::file_stem)
                })
                .is_some_and(|stem| stem.eq_ignore_ascii_case("jcode"));
            let serves = process.cmd().iter().any(|arg| arg == "serve");
            let private = process
                .cmd()
                .iter()
                .chain(process.environ())
                .map(|value| value.to_string_lossy())
                .any(|value| identifiers.iter().any(|id| value.contains(id.as_str())));
            is_jcode && serves && private
        })
        .map(|(pid, _)| *pid)
        .collect();
    for root in matched {
        // Stop the whole tree: descendants first, then the daemon.
        let mut tree = vec![root];
        let mut index = 0;
        while index < tree.len() {
            let parent = tree[index];
            for (pid, process) in system.processes() {
                if process.parent() == Some(parent) && !tree.contains(pid) {
                    tree.push(*pid);
                }
            }
            index += 1;
        }
        for pid in tree.into_iter().rev() {
            if let Some(process) = system.process(pid) {
                let _ = process.kill_and_wait();
            }
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn stop_private_daemon(_home: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Stop only daemons whose command and private runtime identify the Cruise home.
fn clear_private_daemon(home: &Path) -> std::io::Result<()> {
    let stopped = stop_private_daemon(home);
    let cleared = match fs::remove_file(home.join("servers.json")) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    stopped.and(cleared)
}

#[cfg(unix)]
fn signal_private_process(pid: i32, socket: &Path, signal: i32) {
    if !private_daemon_matches(pid, socket) {
        return;
    }
    // SAFETY: the process was identified as the jcode daemon serving this
    // private socket immediately before signaling.
    unsafe {
        libc::kill(pid, signal);
    }
}

/// `servers.json` can retain a recycled PID, so verify the running process is
/// jcode serving this private socket before signaling it.
#[cfg(unix)]
fn private_daemon_matches(pid: i32, socket: &Path) -> bool {
    let pid = pid.to_string();
    let command = Command::new("ps")
        .args(["-p", &pid, "-o", "command="])
        .output();
    let environment = Command::new("ps").args(["eww", "-p", &pid]).output();
    let (Ok(command), Ok(environment)) = (command, environment) else {
        return false;
    };
    if !command.status.success() || !environment.status.success() {
        return false;
    }
    private_daemon_identity_matches(
        &String::from_utf8_lossy(&command.stdout),
        &String::from_utf8_lossy(&environment.stdout),
        socket,
    )
}

#[cfg(unix)]
fn private_daemon_identity_matches(command: &str, environment: &str, socket: &Path) -> bool {
    if !jcode_server_command(command) {
        return false;
    }
    let socket_arg =
        command.contains("--socket") && socket.to_str().is_some_and(|path| command.contains(path));
    let Some(runtime_dir) = socket.parent() else {
        return false;
    };
    let Some(home) = runtime_dir.parent() else {
        return false;
    };
    socket_arg
        || (environment_has_path(environment, "JCODE_HOME", home)
            && environment_has_path(environment, "JCODE_RUNTIME_DIR", runtime_dir)
            && environment_has_path(environment, "JCODE_SOCKET", socket))
}

#[cfg(unix)]
fn jcode_server_command(command: &str) -> bool {
    let mut arguments = command.split_whitespace();
    arguments.next().is_some_and(|executable| {
        // The staged MicroVM host release keeps its pinned asset filename, so
        // its daemon never appears as plain `jcode`.
        matches!(
            Path::new(executable)
                .file_name()
                .and_then(|name| name.to_str()),
            Some(
                "jcode"
                    | "jcode-macos-aarch64"
                    | "jcode-macos-x86_64"
                    | "jcode-linux-aarch64"
                    | "jcode-linux-x86_64"
                    | "jcode-linux-x86_64.bin"
            )
        )
    }) && arguments.any(|argument| argument == "serve")
}

#[cfg(unix)]
fn environment_has_path(environment: &str, key: &str, value: &Path) -> bool {
    let assignment = format!("{key}={}", value.display());
    environment.match_indices(&assignment).any(|(start, _)| {
        let before_matches = start == 0 || environment.as_bytes()[start - 1].is_ascii_whitespace();
        let end = start + assignment.len();
        let after_matches = environment
            .as_bytes()
            .get(end)
            .is_none_or(u8::is_ascii_whitespace);
        before_matches && after_matches
    })
}

fn write_session_id(home: &SessionHome, session_id: &str) -> std::io::Result<()> {
    let path = home.storage_home.join(SESSION_ID_FILE);
    fs::write(&path, session_id)?;
    set_private_file(&path)
}

fn write_session_mcp(
    source_home: &Path,
    storage_home: &Path,
    workflow: &crate::config::McpServers,
) -> std::io::Result<()> {
    let source = source_home.join("mcp.json");
    let destination = storage_home.join("mcp.json");
    if workflow.is_empty() {
        let mut contents = match fs::read(&source) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::symlink_metadata(&destination) {
                    Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_file() => {
                        fs::remove_file(&destination)?;
                    }
                    Ok(_) => {
                        return Err(std::io::Error::other(
                            "jcode mcp.json destination is not a file",
                        ));
                    }
                    Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                    Err(missing) => return Err(missing),
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&contents)
            && let Some(servers) = value
                .get_mut("mcpServers")
                .and_then(serde_json::Value::as_object_mut)
            && servers.remove(LEGACY_CRUISE_MCP_NAME).is_some()
        {
            contents = serde_json::to_vec_pretty(&value).map_err(std::io::Error::other)?;
        }
        fs::write(&destination, contents)?;
        return set_private_file(&destination);
    }

    let contents = match fs::read(&source) {
        Ok(contents) => Some(contents),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let mut value = match contents {
        Some(contents) => {
            serde_json::from_slice::<serde_json::Value>(&contents).map_err(|error| {
                std::io::Error::other(format!(
                    "cannot merge workflow mcp_servers into {}: {error}",
                    source.display()
                ))
            })?
        }
        None => serde_json::json!({}),
    };
    let Some(root) = value.as_object_mut() else {
        return Err(std::io::Error::other(format!(
            "cannot merge workflow mcp_servers into {}: source must be a JSON object",
            source.display()
        )));
    };
    let server_key = if root.contains_key("mcpServers") {
        "mcpServers"
    } else if root.contains_key("servers") {
        "servers"
    } else {
        "mcpServers"
    };
    if server_key == "mcpServers" {
        root.remove("servers");
    } else {
        root.remove("mcpServers");
    }
    let Some(servers) = root
        .entry(server_key.to_string())
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
    else {
        return Err(std::io::Error::other(format!(
            "cannot merge workflow mcp_servers into {}: `{server_key}` must be a JSON object",
            source.display()
        )));
    };
    servers.remove(LEGACY_CRUISE_MCP_NAME);
    for (name, server) in workflow {
        servers.insert(name.clone(), server.to_backend_json());
    }
    let contents = serde_json::to_vec_pretty(&value).map_err(std::io::Error::other)?;
    fs::write(&destination, contents)?;
    set_private_file(&destination)
}

pub(crate) fn resolve_source_home(cwd: Option<&Path>) -> PathBuf {
    let default_base = home::home_dir()
        .or_else(|| crate::paths::data_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let configured = std::env::var_os(JCODE_HOME_ENV).filter(|value| !value.is_empty());
    let Some(configured) = configured else {
        return default_base.join(".jcode");
    };
    let path = PathBuf::from(configured);
    if path.is_absolute() {
        return path;
    }
    let base = match cwd {
        Some(cwd) if cwd.is_absolute() => cwd.to_path_buf(),
        Some(cwd) => default_base.join(cwd),
        None => default_base,
    };
    base.join(path)
}

fn session_storage_key(session_id: &str) -> String {
    sha256_hex(session_id.as_bytes())
}

fn stable_alias_key(source_home: &Path, session_id: &str) -> String {
    let mut key = source_home.as_os_str().as_encoded_bytes().to_vec();
    key.push(0);
    key.extend_from_slice(session_id.as_bytes());
    sha256_hex(&key)[..16].to_string()
}

fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(output, "{byte:02x}");
    }
    output
}

fn session_lock(path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let mut locks = LOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() > 0);
    if let Some(lock) = locks.get(path).and_then(Weak::upgrade) {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    locks.insert(path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

#[cfg(unix)]
fn short_home_alias_root() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    PathBuf::from(format!("/tmp/cruise-jcode-{uid}"))
}

#[cfg(not(unix))]
fn short_home_alias_root() -> PathBuf {
    std::env::temp_dir().join("cruise-jcode")
}

#[cfg(unix)]
fn ensure_private_alias_root(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    ensure_private_dir(path)?;
    let uid = unsafe { libc::getuid() };
    if fs::symlink_metadata(path)?.uid() != uid {
        return Err(std::io::Error::other(format!(
            "jcode home alias root must be owned by uid {uid}: {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn validate_sdk_socket_paths(sdk_home: &Path) -> std::result::Result<(), String> {
    let path = sdk_home.join("run/jcode-debug.sock");
    std::os::unix::net::SocketAddr::from_pathname(&path)
        .map(|_| ())
        .map_err(|error| {
            format!(
                "jcode SDK socket path is not supported: {}: {error}",
                path.display()
            )
        })
}

fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)?;
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(std::io::Error::other(format!(
            "jcode session path must be a real directory: {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(windows)]
    crate::platform::set_owner_only_acl(path)?;
    Ok(())
}

#[cfg(unix)]
fn ensure_home_alias(alias: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::symlink;
    match fs::symlink_metadata(alias) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            if fs::read_link(alias)? == target {
                return Ok(());
            }
            fs::remove_file(alias)?;
        }
        Ok(_) => {
            return Err(std::io::Error::other(
                "jcode session alias is not a symlink",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    symlink(target, alias)
}

#[cfg(unix)]
fn remove_home_alias(alias: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(alias) {
        Ok(metadata) if metadata.file_type().is_symlink() => fs::remove_file(alias),
        Ok(_) => Err(std::io::Error::other(
            "jcode session alias is not a symlink",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn remove_home_alias(_alias: &Path) -> std::io::Result<()> {
    Ok(())
}

fn set_private_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(windows)]
    crate::platform::set_owner_only_acl(path)?;
    Ok(())
}

#[cfg(test)]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    const LOCK_PROBE_ENV: &str = "CRUISE_ROOT_LOCK_PROBE";

    /// Child half of the cross-process lock test. A no-op unless spawned by it.
    #[test]
    fn windows_root_lock_child_probe() {
        let Ok(spec) = std::env::var(LOCK_PROBE_ENV) else {
            return;
        };
        let (mode, dir) = spec
            .split_once('|')
            .unwrap_or_else(|| panic!("bad probe spec"));
        let file =
            File::open(Path::new(dir).join(ROOT_LOCK_FILE)).unwrap_or_else(|e| panic!("{e}"));
        let locked = fs2::FileExt::try_lock_exclusive(&file).is_ok();
        println!("PROBE_RAN:{mode}:{locked}");
        std::process::exit(i32::from(locked != (mode == "free")));
    }

    fn run_lock_probe(mode: &str, dir: &Path) -> bool {
        let output =
            std::process::Command::new(std::env::current_exe().unwrap_or_else(|e| panic!("{e}")))
                .args([
                    "--exact",
                    "backend::jcode::windows_tests::windows_root_lock_child_probe",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(LOCK_PROBE_ENV, format!("{mode}|{}", dir.display()))
                .output()
                .unwrap_or_else(|e| panic!("{e}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(&format!("PROBE_RAN:{mode}:")),
            "probe did not run: {stdout}"
        );
        output.status.success()
    }

    #[test]
    fn windows_root_lock_excludes_second_process() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let first = lock_session_root(dir.path())
            .unwrap_or_else(|e| panic!("{e}"))
            .unwrap_or_else(|| panic!("expected lock"));
        assert!(
            run_lock_probe("blocked", dir.path()),
            "child must not acquire a held lock"
        );
        drop(first);
        assert!(
            run_lock_probe("free", dir.path()),
            "child must acquire a released lock"
        );
    }

    #[test]
    fn windows_runtime_directories_have_owner_only_dacl() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let nested = root.path().join("a").join("b");
        ensure_private_dir(&nested).unwrap_or_else(|e| panic!("{e}"));
        crate::platform::assert_owner_only_dacl(&nested);
    }

    #[test]
    fn windows_private_files_have_owner_only_dacl() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let file = root.path().join("private.txt");
        fs::write(&file, b"x").unwrap_or_else(|e| panic!("{e}"));
        set_private_file(&file).unwrap_or_else(|e| panic!("{e}"));
        crate::platform::assert_owner_only_dacl(&file);
        let _held = lock_session_home(root.path()).unwrap_or_else(|e| panic!("{e}"));
        crate::platform::assert_owner_only_dacl(&root.path().join(HOME_LOCK_FILE));
    }

    #[test]
    fn windows_home_lock_is_released_when_session_home_drops() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = root.path().to_path_buf();
        let lock = lock_session_home(&home).unwrap_or_else(|e| panic!("{e}"));
        let session_home = SessionHome {
            source_home: home.clone(),
            storage_root: home.clone(),
            storage_home: home.clone(),
            expected_home: None,
            temporary_alias: None,
            stable_alias_root: None,
            fresh: true,
            resume_session_found: false,
            active_lock: lock,
        };
        assert!(lock_session_home(&home).is_err());
        drop(session_home);
        assert!(lock_session_home(&home).is_ok());
    }

    #[test]
    fn windows_active_session_home_lock_returns_would_block() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let _held = lock_session_home(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let error = lock_session_home(dir.path()).expect_err("second lock must fail");
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    }

    #[test]
    fn windows_stale_prune_skips_locked_home() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let home = root.path().join("home");
        fs::create_dir(&home).unwrap_or_else(|e| panic!("{e}"));
        let held = lock_session_home(&home).unwrap_or_else(|e| panic!("{e}"));
        let later = SystemTime::now() + STALE_SESSION_HOME_AGE * 2;
        prune_unclaimed_session_homes_at(root.path(), later).unwrap_or_else(|e| panic!("{e}"));
        assert!(home.exists(), "locked home must not be pruned");
        drop(held);
        prune_unclaimed_session_homes_at(root.path(), later).unwrap_or_else(|e| panic!("{e}"));
        assert!(!home.exists(), "unlocked stale home must be pruned");
    }

    #[test]
    fn windows_stale_home_cleanup_ignores_unrelated_registry_pid() {
        let home = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let pid = std::process::id();
        fs::write(
            home.path().join("servers.json"),
            format!(
                "{{\"x\":{{\"pid\":{pid},\"socket\":\"{}\"}}}}",
                "C:/nope/jcode.sock"
            ),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        clear_private_daemon(home.path()).unwrap_or_else(|e| panic!("{e}"));
        assert!(!home.path().join("servers.json").exists());
    }
}
