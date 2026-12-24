//! `sdk: devin`: drives the Devin CLI over the Agent Client Protocol
//! (`devin acp`, JSON-RPC 2.0 over newline-delimited stdio).
//!
//! One attempt runs on a dedicated worker thread, like the jcode backend, and
//! reports [`StreamChunk`]s to the shared executor. The worker launches
//! `devin --config <generated> --respect-workspace-trust false acp`, negotiates
//! capabilities, pins a prompting session mode, and checks every capability the
//! request needs before it sends any prompt. A missing capability is an
//! explicit error, never a silent downgrade.
//!
//! Conversations continue in three ways, in order of preference: a session
//! kept alive in this process ([`HOSTS`]), `session/resume` or `session/load`
//! on a fresh process when Devin advertises them, or — for requests that do not
//! require the exact conversation — a new session whose prompt is rebuilt from
//! Cruise-owned artifacts such as `plan.md`.
//!
//! [`policy`] decides permission requests and generates the Devin
//! configuration; [`bridge`] is the private per-session tool bridge that Devin
//! launches as a stdio MCP server.

pub(crate) mod bridge;
pub(crate) mod policy;
mod rpc;

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use command_group::{CommandGroup, GroupChild};
use serde_json::{Value, json};

use self::bridge::{ToolBridge, ToolSet};
use self::rpc::{Connection, Incoming, METHOD_NOT_FOUND, RpcError};
use crate::backend::stream::{DevinRefusal, LimitError, StreamChunk, TurnText};
use crate::backend::tool::CruiseTool;
use crate::cancellation::CancellationToken;
use crate::config::{McpServers, PermissionMode};
use crate::error::{CruiseError, Result};
use crate::tool_policy::ToolPolicy;

/// Absolute path override for the Devin CLI, mirroring `CRUISE_JCODE_CLI_PATH`.
pub(crate) const BINARY_ENV: &str = "CRUISE_DEVIN_CLI_PATH";
const PROTOCOL_VERSION: u64 = 1;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the launch gate waits for the tool bridge child to complete the
/// MCP lifecycle. Unit tests shorten it so the failing paths stay quick.
const BRIDGE_READY_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_secs(5)
} else {
    Duration::from_secs(30)
};
/// Same settle window as the jcode backend.
const CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_REAP_AFTER: Duration = Duration::from_mins(30);
const POLL: Duration = Duration::from_millis(50);
const STDERR_TAIL_BYTES: usize = 4096;
const AUTH_HINT: &str = "Devin authentication required: run `devin auth login` or set WINDSURF_API_KEY in the environment that starts Cruise";

/// One `sdk: devin` prompt attempt. Deliberately not `Debug`: `env` may contain
/// credentials.
pub(crate) struct DevinRunnerConfig {
    /// `--trust-workspace`; the launching thread cannot read the task-local.
    pub(crate) trust_workspace: bool,
    pub(crate) binary: PathBuf,
    pub(crate) model: Option<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) env: HashMap<String, String>,
    pub(crate) permission: PermissionMode,
    pub(crate) tool_policy: ToolPolicy,
    pub(crate) tools: Vec<CruiseTool>,
    pub(crate) mcp_servers: McpServers,
    pub(crate) resume_session_id: Option<String>,
    /// The request needs the exact prior conversation (conversation-preserving
    /// verification): starting a fresh session instead is an error.
    pub(crate) strict_resume: bool,
    /// Keep the process and session for a follow-up turn in this process.
    pub(crate) keep_session: bool,
    pub(crate) cancel: Option<CancellationToken>,
}

/// Reject `:effort` suffixes Devin cannot honor instead of silently dropping them.
///
/// # Errors
///
/// Returns an error when the model reference carries a recognized effort suffix.
pub(crate) fn validate_model(model: &str) -> Result<()> {
    let (_, suffix) = crate::backend::effort::split_thinking_suffix(model.trim());
    if suffix.is_some() {
        return Err(CruiseError::InvalidStepConfig(format!(
            "model '{model}' for `sdk: devin` must not carry an `:effort` suffix; Devin selects reasoning effort itself"
        )));
    }
    Ok(())
}

pub(crate) enum ResolveError {
    /// No Devin CLI is installed where Cruise looks: nothing was started.
    NotFound(CruiseError),
    /// `CRUISE_DEVIN_CLI_PATH` is set but unusable.
    Invalid(CruiseError),
}

/// Locate the Devin CLI from `CRUISE_DEVIN_CLI_PATH` or the request's `PATH`.
///
/// # Errors
///
/// Returns an error when the override is not a file or no `devin` executable is
/// found.
pub(crate) fn resolve_binary(
    path: Option<&std::ffi::OsStr>,
    cwd: Option<&Path>,
) -> std::result::Result<PathBuf, ResolveError> {
    if let Some(value) = std::env::var_os(BINARY_ENV).filter(|value| !value.is_empty()) {
        let program = PathBuf::from(value);
        let program = if program.is_absolute() {
            program
        } else {
            cwd.map_or_else(std::env::current_dir, |cwd| Ok(cwd.to_path_buf()))
                .map_err(|error| ResolveError::Invalid(error.into()))?
                .join(program)
        };
        if !program.is_file() {
            return Err(ResolveError::Invalid(CruiseError::Other(format!(
                "{BINARY_ENV} points to '{}', which is not an existing regular file",
                program.display()
            ))));
        }
        return Ok(program);
    }
    let names: &[&str] = if cfg!(windows) {
        &["devin.exe", "devin.cmd"]
    } else {
        &["devin"]
    };
    path.into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| match cwd {
            Some(cwd) if dir.is_relative() => cwd.join(dir),
            _ => dir,
        })
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| {
            ResolveError::NotFound(CruiseError::Other(format!(
                "the Devin CLI was not found on PATH; install it (https://docs.devin.ai/cli) or set {BINARY_ENV}"
            )))
        })
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static FAIL_DEVIN_REAP: Arc<std::sync::atomic::AtomicBool>;
}

/// Run one attempt on a dedicated thread. The zero-capacity channel ensures the
/// session id reaches the caller before a tool handler can block on the user.
pub(crate) fn stream_agent(
    config: DevinRunnerConfig,
    prompt: String,
    cooldown_model: Option<String>,
) -> std::result::Result<Receiver<StreamChunk>, crate::executor::PromptAttemptError> {
    let (tx, rx) = sync_channel(0);
    #[cfg(test)]
    let fail_reap = FAIL_DEVIN_REAP.try_with(Arc::clone).ok();
    match std::thread::Builder::new()
        .name("cruise-devin".into())
        .spawn(move || {
            let (terminal, finished) = run_attempt(
                &config,
                &prompt,
                &tx,
                cooldown_model.as_deref(),
                #[cfg(test)]
                fail_reap.as_deref(),
            );
            // Close replayable refusals before reporting them. Other results
            // can be delivered first because teardown can take seconds.
            let _ = tx.send(terminal);
            if let Some(host) = finished {
                host.close();
            }
        }) {
        Ok(_worker) => Ok(rx),
        Err(error) => {
            let safe = error.kind() == std::io::ErrorKind::WouldBlock;
            let error = CruiseError::ProcessSpawnError(format!(
                "failed to start Devin worker thread: {error}"
            ));
            Err(if safe {
                crate::executor::PromptAttemptError::Safe(error)
            } else {
                crate::executor::PromptAttemptError::Stop(error)
            })
        }
    }
}

/// Close every conversation held by this process.
pub(crate) fn release_all() {
    let hosts: Vec<Host> = HOSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .drain()
        .map(|(_, host)| host)
        .collect();
    for host in hosts {
        host.close();
    }
}

/// Close a conversation held by this process, if any.
pub(crate) fn release_session(session_id: &str) {
    let host = HOSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session_id);
    if let Some(host) = host {
        host.close();
    }
}

/// Run one attempt and return its terminal chunk plus a host that still has
/// to be closed once the result is delivered.
fn run_attempt(
    config: &DevinRunnerConfig,
    prompt: &str,
    tx: &SyncSender<StreamChunk>,
    cooldown_model: Option<&str>,
    #[cfg(test)] fail_reap: Option<&std::sync::atomic::AtomicBool>,
) -> (StreamChunk, Option<Host>) {
    // A held host already runs, but a new turn is still refused.
    if let Err(error) = crate::trust::check_with(Some(&config.cwd), config.trust_workspace) {
        return (StreamChunk::Error(error.to_string()), None);
    }
    let held = config.resume_session_id.as_deref().and_then(take_host);
    let mut host = match held {
        Some(host) if host.reusable_for(config) => host,
        held => {
            if let Some(host) = held {
                host.close();
            }
            match Host::launch(config) {
                Ok(host) => host,
                Err(Launch::Unstarted(message)) => return (StreamChunk::Unstarted(message), None),
                Err(Launch::Failed(message)) => return (StreamChunk::Error(message), None),
                Err(Launch::Interrupted) => {
                    return (
                        StreamChunk::Error("Devin attempt interrupted".to_owned()),
                        None,
                    );
                }
            }
        }
    };
    let bridge_calls_before = host.bridge.as_ref().map(ToolBridge::tool_calls);
    let mut activity = TurnActivity::default();
    let result = host.run_turn(config, prompt, tx, bridge_calls_before, &mut activity);
    if matches!(
        &result,
        Ok((StreamChunk::Limit(_) | StreamChunk::PromptLimit(_), _))
    ) && let Some(model) = cooldown_model
    {
        crate::retry::RetryPolicy::start_backend_cooldown(
            &crate::model_selection::Sdk::Devin.into(),
            model,
        );
    }
    match result {
        Ok((StreamChunk::PromptLimit(limit), _)) => {
            // Both the proof and the legacy opt-in require the old host to
            // be gone before the executor can start another attempt.
            let (closed, bridge_calls_after) = host.close_observing(
                Some(&mut activity),
                #[cfg(test)]
                fail_reap,
            );
            let chunk = if activity.observed || bridge_calls_after != bridge_calls_before {
                StreamChunk::Limit(limit)
            } else if !closed {
                StreamChunk::DevinLimit(limit, DevinRefusal::CleanupFailed)
            } else if activity.zero_effect_report == Some(true) {
                StreamChunk::DevinLimit(limit, DevinRefusal::ZeroEffectReport)
            } else {
                StreamChunk::PromptLimit(limit)
            };
            (chunk, None)
        }
        Ok((chunk, true)) if config.keep_session => {
            park(host);
            (chunk, None)
        }
        Ok((chunk, _)) => (chunk, Some(host)),
        Err(message) => {
            // A broken session is not worth an orderly close.
            host.kill();
            (StreamChunk::Error(message), None)
        }
    }
}

enum Launch {
    /// Nothing was prompted and the process is gone: safe to try another candidate.
    Unstarted(String),
    Failed(String),
    Interrupted,
}

#[derive(Default)]
struct TurnActivity {
    observed: bool,
    zero_effect_report: Option<bool>,
}

impl TurnActivity {
    fn observe_stop(&mut self, active_session: &str, report: &rpc::StopReport) {
        // Preserve an activity signal even if the peer mis-scoped its report.
        self.observed |= report.counts.contains(&Some(false));
        if report.session_id.as_deref() == Some(active_session) {
            self.zero_effect_report =
                Some(self.zero_effect_report != Some(false) && report.counts == [Some(true); 3]);
        }
    }

    fn observe_notification(&mut self, method: &str, params: &Value) {
        match method {
            "session/update" => {
                self.observed |= !matches!(
                    params["update"]["sessionUpdate"].as_str(),
                    Some(
                        "usage_update"
                            | "config_option_update"
                            | "session_info_update"
                            | "available_commands_update"
                    )
                );
            }
            "_cognition.ai/connection_retry"
            | "_cognition.ai/turn_stats"
            | "_cognition.ai/output"
            | "_cognition.ai/mcp/serversChanged" => {}
            _ => self.observed = true,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct AgentCaps {
    load_session: bool,
    resume: bool,
    close: bool,
}

impl AgentCaps {
    fn parse(result: &Value) -> Self {
        let caps = &result["agentCapabilities"];
        let session = &caps["sessionCapabilities"];
        Self {
            load_session: caps["loadSession"].as_bool().unwrap_or(false),
            resume: session.get("resume").is_some_and(|value| !value.is_null()),
            close: session.get("close").is_some_and(|value| !value.is_null()),
        }
    }
}

/// What a held session must match to serve another turn unchanged.
#[derive(PartialEq)]
struct HostKey {
    binary: PathBuf,
    model: Option<String>,
    cwd: PathBuf,
    permission: PermissionMode,
    policy: ToolPolicy,
    mcp_servers: String,
    env: Vec<(String, String)>,
}

impl HostKey {
    fn of(config: &DevinRunnerConfig) -> Self {
        let mut env: Vec<_> = config
            .env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        env.sort();
        Self {
            binary: config.binary.clone(),
            model: config.model.clone(),
            cwd: config.cwd.clone(),
            permission: config.permission,
            policy: config.tool_policy.clone(),
            mcp_servers: serde_json::to_string(&config.mcp_servers).unwrap_or_default(),
            env,
        }
    }
}

struct Host {
    child: GroupChild,
    conn: Connection,
    session_id: String,
    caps: AgentCaps,
    mode: String,
    bridge: Option<ToolBridge>,
    tools: ToolSet,
    config_dir: PathBuf,
    stderr: Arc<Mutex<Vec<u8>>>,
    key: HostKey,
    /// Last cumulative session cost Devin reported in USD.
    cost_usd: Option<f64>,
    /// Latest `configOptions` Devin reported for the session.
    config_options: Value,
    /// This process created the session with `session/new`.
    created_session: bool,
    last_used: Instant,
}

impl DevinRunnerConfig {
    fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

impl Host {
    fn launch(config: &DevinRunnerConfig) -> std::result::Result<Self, Launch> {
        crate::trust::check_with(Some(&config.cwd), config.trust_workspace)
            .map_err(|error| Launch::Failed(error.to_string()))?;
        let config_dir = private_dir().map_err(|error| {
            Launch::Failed(format!(
                "could not create a private Devin config directory: {error}"
            ))
        })?;
        let user_mcp: Vec<String> = config.mcp_servers.keys().cloned().collect();
        let user_config =
            policy::user_config_path().and_then(|path| std::fs::read_to_string(path).ok());
        let generated = policy::launch_config(
            user_config.as_deref(),
            config.permission,
            &config.tool_policy,
            &user_mcp,
        );
        let config_file = config_dir.join("config.json");
        if let Err(error) = write_private_file(&config_file, &generated) {
            remove_dir(&config_dir);
            return Err(Launch::Failed(format!(
                "could not write the generated Devin config: {error}"
            )));
        }
        let mut command = std::process::Command::new(&config.binary);
        command.arg("--config").arg(&config_file).args([
            "--respect-workspace-trust",
            "false",
            "acp",
        ]);
        if let Some(model) = &config.model {
            command.args(["--model", model]);
        }
        command
            .current_dir(&config.cwd)
            .envs(&config.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if config.is_cancelled() {
            remove_dir(&config_dir);
            return Err(Launch::Interrupted);
        }
        let mut child = match command.group_spawn() {
            Ok(child) => child,
            Err(error) => {
                remove_dir(&config_dir);
                let message = format!(
                    "could not start the Devin CLI '{}': {error}",
                    config.binary.display()
                );
                return Err(
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::WouldBlock
                    ) {
                        Launch::Unstarted(message)
                    } else {
                        Launch::Failed(message)
                    },
                );
            }
        };
        let (Some(stdin), Some(stdout), Some(stderr_pipe)) = (
            child.inner().stdin.take(),
            child.inner().stdout.take(),
            child.inner().stderr.take(),
        ) else {
            let _ = child.kill();
            let _ = child.wait();
            remove_dir(&config_dir);
            return Err(Launch::Failed(
                "Devin CLI pipes were not available".to_owned(),
            ));
        };
        let stderr = Arc::new(Mutex::new(Vec::new()));
        drain_stderr(stderr_pipe, Arc::clone(&stderr));
        let mut host = Self {
            child,
            conn: Connection::new(stdout, stdin),
            session_id: String::new(),
            caps: AgentCaps::default(),
            mode: policy::session_mode(config.permission).to_owned(),
            bridge: None,
            tools: Arc::new(RwLock::new(config.tools.clone())),
            config_dir,
            stderr,
            key: HostKey::of(config),
            cost_usd: None,
            config_options: Value::Null,
            created_session: false,
            last_used: Instant::now(),
        };
        match host.handshake(config) {
            Ok(()) => Ok(host),
            Err(failure) => {
                host.abandon();
                Err(failure)
            }
        }
    }

    fn handshake(&mut self, config: &DevinRunnerConfig) -> std::result::Result<(), Launch> {
        let cancel = config.cancel.as_ref();
        let init = self.call(
            "initialize",
            &json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {"readTextFile": false, "writeTextFile": false},
                    "terminal": false
                },
                "clientInfo": {"name": "cruise", "version": env!("CARGO_PKG_VERSION")}
            }),
            cancel,
        )?;
        let version = init["protocolVersion"].as_u64();
        if version != Some(PROTOCOL_VERSION) {
            return Err(Launch::Failed(format!(
                "Devin speaks ACP protocol version {}, but Cruise supports only version {PROTOCOL_VERSION}",
                init["protocolVersion"]
            )));
        }
        self.caps = AgentCaps::parse(&init);

        if !config.tools.is_empty() {
            let bridge = ToolBridge::start(Arc::clone(&self.tools)).map_err(|error| {
                Launch::Failed(format!("could not start the Cruise tool bridge: {error}"))
            })?;
            self.bridge = Some(bridge);
        }
        let mcp_servers = self.mcp_servers(config).map_err(Launch::Failed)?;
        let cwd = config.cwd.to_string_lossy().into_owned();
        let session = match config.resume_session_id.as_deref() {
            Some(id) if self.caps.resume => {
                id.clone_into(&mut self.session_id);
                self.call(
                    "session/resume",
                    &json!({"sessionId": id, "cwd": cwd, "mcpServers": mcp_servers}),
                    cancel,
                )?
            }
            Some(id) if self.caps.load_session => {
                id.clone_into(&mut self.session_id);
                self.call(
                    "session/load",
                    &json!({"sessionId": id, "cwd": cwd, "mcpServers": mcp_servers}),
                    cancel,
                )?
            }
            Some(_) if config.strict_resume => {
                return Err(Launch::Failed(capability_missing(
                    "session resume (`sessionCapabilities.resume` or `loadSession`), required to continue the saved conversation",
                )));
            }
            _ => {
                let created = self.call(
                    "session/new",
                    &json!({"cwd": cwd, "mcpServers": mcp_servers}),
                    cancel,
                )?;
                let Some(id) = created["sessionId"].as_str() else {
                    return Err(Launch::Failed(
                        "Devin did not return a session id".to_owned(),
                    ));
                };
                id.clone_into(&mut self.session_id);
                self.created_session = true;
                created
            }
        };
        self.config_options = session["configOptions"].clone();
        self.pin_mode(&session, cancel)?;
        if let Some(model) = &config.model {
            // Apply option updates Devin already sent after the session response.
            while let Some(message) = self.conn.recv_timeout(Duration::ZERO) {
                if let Incoming::Notification { method, params } = message
                    && method == "session/update"
                {
                    self.track_update(&params["update"]);
                }
            }
            check_model(&self.config_options, model).map_err(Launch::Failed)?;
        }
        if let Some(bridge) = &self.bridge
            && !bridge.wait_ready(BRIDGE_READY_TIMEOUT, cancel)
        {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(Launch::Interrupted);
            }
            // `skip_step` has the plain-text NO_CHANGES_INTENTIONAL fallback;
            // the bridge is stopped, so the turn runs without it, not ready.
            if config
                .tools
                .iter()
                .any(|tool| tool.name != crate::sdk_tools::SKIP_STEP_TOOL)
            {
                return Err(Launch::Failed(capability_missing(
                    "Cruise tools: Devin did not complete the MCP lifecycle (`initialize`, then `notifications/initialized`) with the Cruise tool bridge passed in `mcpServers`",
                )));
            }
            if let Some(bridge) = self.bridge.take() {
                bridge.stop();
            }
        }
        Ok(())
    }

    fn mcp_servers(&self, config: &DevinRunnerConfig) -> std::result::Result<Vec<Value>, String> {
        let mut servers = Vec::with_capacity(config.mcp_servers.len() + 1);
        if let Some(bridge) = &self.bridge {
            let exe = std::env::current_exe()
                .map_err(|error| format!("could not locate the Cruise executable: {error}"))?;
            servers.push(bridge.mcp_server(&exe));
        }
        for (name, server) in &config.mcp_servers {
            let Some(command) = server.command.as_deref() else {
                continue;
            };
            servers.push(json!({
                "name": name,
                "command": absolute_command(command, &config.cwd, config.env.get("PATH")),
                "args": server.args,
                "env": server
                    .env
                    .iter()
                    .map(|(name, value)| json!({"name": name, "value": value}))
                    .collect::<Vec<_>>(),
            }));
        }
        Ok(servers)
    }

    /// Pin a mode that asks before acting. Cruise never runs Devin in a bypass mode.
    fn pin_mode(
        &mut self,
        session: &Value,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<(), Launch> {
        let modes = &session["modes"];
        let available = modes["availableModes"].as_array().ok_or_else(|| {
            Launch::Failed(capability_missing(
                "session modes; Cruise must pin a mode that asks before edits and commands",
            ))
        })?;
        if !available
            .iter()
            .any(|mode| mode["id"].as_str() == Some(self.mode.as_str()))
        {
            return Err(Launch::Failed(capability_missing(&format!(
                "session mode `{}`",
                self.mode
            ))));
        }
        if modes["currentModeId"].as_str() != Some(self.mode.as_str()) {
            let params = json!({"sessionId": self.session_id, "modeId": self.mode});
            self.call("session/set_mode", &params, cancel)?;
        }
        Ok(())
    }

    /// Send a handshake request and wait for its response, answering anything
    /// the agent asks in the meantime.
    fn call(
        &mut self,
        method: &str,
        params: &Value,
        cancel: Option<&CancellationToken>,
    ) -> std::result::Result<Value, Launch> {
        let id = self
            .conn
            .request(method, params)
            .map_err(|error| self.unstarted(&format!("could not write to Devin: {error}")))?;
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        loop {
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return Err(Launch::Interrupted);
            }
            if Instant::now() >= deadline {
                return Err(self.unstarted(&format!("Devin did not answer `{method}` in time")));
            }
            match self.conn.recv_timeout(POLL) {
                Some(Incoming::Response { id: got, result }) if got == id => {
                    return result.map_err(|error| launch_rpc_error(method, &error));
                }
                Some(Incoming::Closed) => {
                    return Err(self.unstarted(&format!("Devin exited during `{method}`")));
                }
                Some(Incoming::Request { id, method, .. }) => {
                    // No prompt is running: nothing may be approved yet.
                    let _ = if method == "session/request_permission" {
                        self.conn
                            .respond(&id, &json!({"outcome": {"outcome": "cancelled"}}))
                    } else {
                        self.conn
                            .respond_error(&id, METHOD_NOT_FOUND, "not supported by Cruise")
                    };
                }
                Some(Incoming::Notification { method, params }) if method == "session/update" => {
                    self.track_update(&params["update"]);
                }
                // Other handshake updates (including `session/load` history
                // replay) are not output of the coming turn.
                None
                | Some(
                    Incoming::Notification { .. }
                    | Incoming::StopReport(_)
                    | Incoming::Response { .. }
                    | Incoming::Unknown,
                ) => {}
            }
        }
    }

    /// Track the latest session configuration and the cumulative session cost,
    /// so the gate checks current settings and the next turn reports only its share.
    fn track_update(&mut self, update: &Value) {
        match update["sessionUpdate"].as_str() {
            Some("config_option_update") if update["configOptions"].is_array() => {
                self.config_options = update["configOptions"].clone();
            }
            Some("usage_update")
                if update["cost"]["currency"].as_str() == Some("USD")
                    && let Some(amount) = update["cost"]["amount"].as_f64() =>
            {
                self.cost_usd = Some(amount);
            }
            _ => {}
        }
    }

    fn unstarted(&self, message: &str) -> Launch {
        Launch::Unstarted(with_stderr(message, &self.stderr))
    }

    fn reusable_for(&self, config: &DevinRunnerConfig) -> bool {
        self.key == HostKey::of(config) && (config.tools.is_empty() || self.bridge.is_some())
    }

    /// Run one prompt turn on the held session. Returns the terminal chunk and
    /// whether the session may serve a follow-up turn.
    #[expect(
        clippy::too_many_lines,
        reason = "one event loop owns the prompt, its updates, permissions and cancellation"
    )]
    fn run_turn(
        &mut self,
        config: &DevinRunnerConfig,
        prompt: &str,
        tx: &SyncSender<StreamChunk>,
        bridge_calls_before: Option<usize>,
        activity: &mut TurnActivity,
    ) -> std::result::Result<(StreamChunk, bool), String> {
        self.tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone_from(&config.tools);
        let closed = || "Cruise output stream was closed".to_owned();
        tx.send(StreamChunk::Session(self.session_id.clone()))
            .map_err(|_| closed())?;
        tx.send(StreamChunk::RetryBarrier).map_err(|_| closed())?;
        let cost_before = self.cost_usd;
        let prompt_id = self
            .conn
            .request(
                "session/prompt",
                &json!({
                    "sessionId": self.session_id,
                    "prompt": [{"type": "text", "text": prompt}],
                }),
            )
            .map_err(|error| format!("could not send the prompt to Devin: {error}"))?;
        let user_mcp: Vec<String> = config.mcp_servers.keys().cloned().collect();
        let context = policy::PermissionContext {
            permission: config.permission,
            policy: &config.tool_policy,
            worktree: &config.cwd,
            user_mcp_servers: &user_mcp,
        };
        let mut text = TurnText::default();
        let mut violation: Option<String> = None;
        let mut cancel_deadline: Option<Instant> = None;
        // Devin 3000.17.20 sends the full tool call as a `tool_call` session
        // update, then passes only its id and permission metadata in
        // `session/request_permission`. Correlate both so execute decisions
        // audit the command actually requested; missing details still fail closed.
        let mut observed_tool_calls = HashMap::<String, Value>::new();
        // Any turn activity Cruise observed: output, tool or permission
        // requests, mode changes, other notifications, or a bridge tool call.
        // Absence proves nothing about what Devin did; it only rules out a
        // refusal after activity Cruise already saw. A cost increase proves
        // the model spent tokens on this prompt, so it is never quiet either.
        loop {
            if cancel_deadline.is_none()
                && (violation.is_some()
                    || config
                        .cancel
                        .as_ref()
                        .is_some_and(CancellationToken::is_cancelled))
            {
                let _ = self
                    .conn
                    .notify("session/cancel", &json!({"sessionId": self.session_id}));
                cancel_deadline = Some(Instant::now() + CANCEL_SETTLE_TIMEOUT);
            }
            if cancel_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(violation.unwrap_or_else(|| {
                    "Devin did not stop within the cancellation window".to_owned()
                }));
            }
            let Some(message) = self.conn.recv_timeout(POLL) else {
                continue;
            };
            match message {
                Incoming::Response { id, result } if id == prompt_id => {
                    self.last_used = Instant::now();
                    let response = match result {
                        Ok(response) => response,
                        Err(error) => {
                            let quiet = !activity.observed
                                && cancel_deadline.is_none()
                                && !config
                                    .cancel
                                    .as_ref()
                                    .is_some_and(CancellationToken::is_cancelled)
                                && config.resume_session_id.is_none()
                                && self.cost_usd == cost_before
                                && self.bridge.as_ref().map(ToolBridge::tool_calls)
                                    == bridge_calls_before;
                            return Ok((prompt_error(&error, quiet), false));
                        }
                    };
                    if let Some(round) = usage_round(
                        &response["usage"],
                        config.model.as_deref(),
                        cost_before,
                        self.cost_usd,
                    ) {
                        tx.send(StreamChunk::Usage(round)).map_err(|_| closed())?;
                    }
                    if let Some(violation) = violation {
                        return Ok((StreamChunk::Error(violation), false));
                    }
                    let reason = response["stopReason"].as_str().unwrap_or("unknown");
                    return Ok(match reason {
                        "end_turn" => (text.done(tx), true),
                        "cancelled" if cancel_deadline.is_some() => {
                            (StreamChunk::Error("Devin turn cancelled".to_owned()), true)
                        }
                        other => (
                            StreamChunk::Error(format!(
                                "Devin stopped the turn without completing it (stopReason: {other})"
                            )),
                            true,
                        ),
                    });
                }
                Incoming::Response { .. } | Incoming::Unknown => activity.observed = true,
                Incoming::StopReport(report) => activity.observe_stop(&self.session_id, &report),
                Incoming::Notification { method, params } => {
                    activity.observe_notification(&method, &params);
                    if method != "session/update" {
                        continue;
                    }
                    let update = &params["update"];
                    match update["sessionUpdate"].as_str() {
                        Some("agent_message_chunk") => {
                            if update["content"]["type"] == "text"
                                && let Some(delta) = update["content"]["text"].as_str()
                            {
                                let message_id = update["messageId"].as_str();
                                text.append(message_id.map(str::to_owned), delta);
                                tx.send(StreamChunk::Delta(delta.to_owned()))
                                    .map_err(|_| closed())?;
                            }
                        }
                        Some("current_mode_update") => {
                            let mode = update["currentModeId"].as_str().unwrap_or_default();
                            if mode != self.mode && violation.is_none() {
                                violation = Some(format!(
                                    "Devin switched the session to mode `{mode}`; Cruise allows only `{}` and cancelled the turn",
                                    self.mode
                                ));
                            }
                        }
                        Some("tool_call") => {
                            // `messageId` is optional in ACP. Without it, a tool
                            // call is the only sign that the message ended.
                            text.finish_message(None);
                            if let Some(id) = update["toolCallId"].as_str() {
                                observed_tool_calls.insert(id.to_owned(), update.clone());
                            }
                        }
                        Some("tool_call_update") => {
                            if matches!(
                                update["status"].as_str(),
                                Some("completed" | "failed" | "cancelled")
                            ) && let Some(id) = update["toolCallId"].as_str()
                            {
                                observed_tool_calls.remove(id);
                            }
                        }
                        Some("usage_update" | "config_option_update") => {
                            self.track_update(update);
                            activity.observed |= self.cost_usd != cost_before;
                        }
                        _ => {}
                    }
                }
                Incoming::Request { id, method, params } => {
                    activity.observed = true;
                    let reply = if method == "session/request_permission" {
                        let options = params["options"].as_array().map_or(&[][..], Vec::as_slice);
                        let requested = &params["toolCall"];
                        let correlated = requested["toolCallId"]
                            .as_str()
                            .and_then(|id| observed_tool_calls.get(id))
                            .map(|observed| {
                                let mut merged = observed.clone();
                                if let (Some(target), Some(source)) =
                                    (merged.as_object_mut(), requested.as_object())
                                {
                                    for (key, value) in source {
                                        target.insert(key.clone(), value.clone());
                                    }
                                }
                                merged
                            });
                        let tool_call = correlated.as_ref().unwrap_or(requested);
                        let decision = if violation.is_some() || cancel_deadline.is_some() {
                            policy::Decision::Reject
                        } else {
                            policy::decide(&context, tool_call)
                        };
                        let response = if cancel_deadline.is_some() {
                            json!({"outcome": {"outcome": "cancelled"}})
                        } else {
                            policy::permission_response(decision, options)
                        };
                        self.conn.respond(&id, &response)
                    } else {
                        self.conn
                            .respond_error(&id, METHOD_NOT_FOUND, "not supported by Cruise")
                    };
                    reply.map_err(|error| format!("could not answer Devin: {error}"))?;
                }
                Incoming::Closed => {
                    return Err(with_stderr(
                        "Devin exited before finishing the turn",
                        &self.stderr,
                    ));
                }
            }
        }
    }

    /// Orderly shutdown: `session/close` when advertised, then EOF, then kill.
    fn close(self) {
        self.close_observing(
            None,
            #[cfg(test)]
            None,
        );
    }

    /// Return whether shutdown and reaping succeeded and the final tool count.
    fn close_observing(
        mut self,
        mut activity: Option<&mut TurnActivity>,
        #[cfg(test)] fail_reap: Option<&std::sync::atomic::AtomicBool>,
    ) -> (bool, Option<usize>) {
        let cost_before = self.cost_usd;
        let mut closed = !self.caps.close;
        if self.caps.close
            && let Ok(id) = self
                .conn
                .request("session/close", &json!({"sessionId": self.session_id}))
        {
            let deadline = Instant::now() + CLOSE_TIMEOUT;
            while Instant::now() < deadline {
                match self.conn.recv_timeout(POLL) {
                    Some(Incoming::Response { id: got, result }) if got == id => {
                        closed = result.is_ok();
                        break;
                    }
                    Some(Incoming::Closed) => break,
                    Some(message) => {
                        if let Some(activity) = activity.as_deref_mut() {
                            self.observe_closing_frame(message, activity, cost_before);
                        }
                    }
                    None => {}
                }
            }
        }
        closed &= self.conn.close_output().is_ok();
        #[cfg(test)]
        let fail_reap = fail_reap.filter(|_| self.caps.close && closed);
        let deadline = Instant::now() + CLOSE_TIMEOUT;
        let mut reaped = false;
        while Instant::now() < deadline {
            #[cfg(test)]
            if fail_reap.is_some() {
                break;
            }
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    reaped = true;
                    break;
                }
                Ok(None) => std::thread::sleep(POLL),
                Err(_) => break,
            }
        }
        // Still stop any MCP descendants. ESRCH is expected on Unix if the
        // reaped host was the last member of the group.
        let killed = match self.child.kill() {
            Ok(()) => true,
            #[cfg(unix)]
            Err(error) if reaped && error.raw_os_error() == Some(libc::ESRCH) => true,
            Err(_) => false,
        };
        let reaped = reaped
            || (killed && {
                let status = self.child.wait();
                #[cfg(test)]
                let status = status.and_then(|status| {
                    if let Some(reached_wait) = fail_reap {
                        // The fixture child is already reaped. Only the confirmation fails.
                        reached_wait.store(true, std::sync::atomic::Ordering::Relaxed);
                        return Err(std::io::Error::other("injected Devin child wait failure"));
                    }
                    Ok(status)
                });
                status.is_ok()
            });
        if closed
            && killed
            && reaped
            && let Some(activity) = activity
        {
            // A response and child exit do not mean all queued frames were read.
            let deadline = Instant::now() + CLOSE_TIMEOUT;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match self.conn.recv_timeout(remaining) {
                    Some(Incoming::Closed) => break,
                    Some(message) if !remaining.is_zero() => {
                        self.observe_closing_frame(message, activity, cost_before);
                    }
                    _ => {
                        closed = false;
                        break;
                    }
                }
            }
        }
        let bridge_calls = self.release_resources();
        (closed && killed && reaped, bridge_calls)
    }

    fn observe_closing_frame(
        &mut self,
        message: Incoming,
        activity: &mut TurnActivity,
        cost_before: Option<f64>,
    ) {
        match message {
            Incoming::StopReport(report) => activity.observe_stop(&self.session_id, &report),
            Incoming::Notification { method, params } => {
                activity.observe_notification(&method, &params);
                if method == "session/update" {
                    self.track_update(&params["update"]);
                    activity.observed |= self.cost_usd != cost_before;
                }
            }
            _ => activity.observed = true,
        }
    }

    /// Tear down after a failed handshake: a session this process created is
    /// closed once (bounded) when Devin supports it, then the process is killed.
    /// The caller keeps reporting the original failure.
    fn abandon(mut self) {
        if self.created_session
            && self.caps.close
            && let Ok(id) = self
                .conn
                .request("session/close", &json!({"sessionId": self.session_id}))
        {
            let deadline = Instant::now() + CLOSE_TIMEOUT;
            while Instant::now() < deadline {
                match self.conn.recv_timeout(POLL) {
                    Some(Incoming::Response { id: got, .. }) if got == id => break,
                    Some(Incoming::Closed) => break,
                    _ => {}
                }
            }
        }
        self.kill();
    }

    /// Kill the Devin process group (its MCP children included) and release
    /// every per-session resource.
    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.release_resources();
    }

    fn release_resources(&mut self) -> Option<usize> {
        let bridge_calls = self.bridge.take().map(ToolBridge::stop);
        remove_dir(&self.config_dir);
        bridge_calls
    }
}

static HOSTS: LazyLock<Mutex<HashMap<String, Host>>> = LazyLock::new(|| {
    std::thread::Builder::new()
        .name("cruise-devin-reaper".into())
        .spawn(|| {
            loop {
                std::thread::sleep(Duration::from_secs(60));
                reap_idle(IDLE_REAP_AFTER);
            }
        })
        .ok();
    Mutex::new(HashMap::new())
});

fn take_host(session_id: &str) -> Option<Host> {
    HOSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session_id)
}

fn park(host: Host) {
    let previous = HOSTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(host.session_id.clone(), host);
    if let Some(previous) = previous {
        previous.close();
    }
}

fn reap_idle(after: Duration) {
    let idle: Vec<Host> = {
        let mut hosts = HOSTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ids: Vec<String> = hosts
            .iter()
            .filter(|(_, host)| host.last_used.elapsed() >= after)
            .map(|(id, _)| id.clone())
            .collect();
        ids.iter().filter_map(|id| hosts.remove(id)).collect()
    };
    for host in idle {
        host.close();
    }
}

fn capability_missing(feature: &str) -> String {
    format!("Devin capability missing: {feature}")
}

fn is_auth_error(error: &RpcError) -> bool {
    error.code == -32000
        || error.message.to_lowercase().contains("auth")
        || jcode_fallback::is_auth_failure(&error.message)
}

fn launch_rpc_error(method: &str, error: &RpcError) -> Launch {
    if is_auth_error(error) {
        return Launch::Failed(AUTH_HINT.to_owned());
    }
    Launch::Failed(format!("Devin rejected `{method}`: {error}"))
}

/// `quiet`: a fresh session whose turn showed no activity before this
/// response. A usage limit then becomes [`StreamChunk::PromptLimit`], which
/// still records that the prompt was sent.
fn prompt_error(error: &RpcError, quiet: bool) -> StreamChunk {
    if is_auth_error(error) {
        return StreamChunk::Error(AUTH_HINT.to_owned());
    }
    let detail = error.to_string();
    if jcode_fallback::names_rate_limit(&error.message) {
        let limit = LimitError {
            provider: "devin".to_owned(),
            detail,
        };
        return if quiet {
            StreamChunk::PromptLimit(limit)
        } else {
            StreamChunk::Limit(limit)
        };
    }
    StreamChunk::Error(format!("Devin failed the turn: {detail}"))
}

/// One `select` session config option: its current value and every listed value.
struct Selector<'a> {
    current: &'a str,
    values: Vec<&'a str>,
}

/// Find the single option with `kind` as its id or category. Several matches,
/// a non-`select` type, or a current value outside its list are errors: the
/// gate cannot tell what the session will use.
fn selector<'a>(
    options: &'a [Value],
    kind: &str,
) -> std::result::Result<Option<Selector<'a>>, String> {
    let mut found = options
        .iter()
        .filter(|option| option["id"] == kind || option["category"] == kind);
    let Some(option) = found.next() else {
        return Ok(None);
    };
    if found.next().is_some() {
        return Err(format!("Devin reported several `{kind}` session options"));
    }
    let values: Vec<&str> = option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) => group.iter().collect::<Vec<_>>(),
            None => vec![entry],
        })
        .filter_map(|entry| entry["value"].as_str())
        .collect();
    match option["currentValue"].as_str() {
        Some(current) if option["type"] == "select" && values.contains(&current) => {
            Ok(Some(Selector { current, values }))
        }
        _ => Err(format!(
            "Devin reported an unreadable `{kind}` session option"
        )),
    }
}

/// Split a trailing `-<level>` off `id` when `<level>` is a listed thought level.
fn split_level<'a, 'b>(id: &'a str, levels: &[&'b str]) -> (&'a str, Option<&'b str>) {
    levels
        .iter()
        .find_map(|value| {
            id.strip_suffix(value)
                .and_then(|base| base.strip_suffix('-'))
                .filter(|base| !base.is_empty())
                .map(|base| (base, Some(*value)))
        })
        .unwrap_or((id, None))
}

/// The session must run exactly the requested model before any prompt.
///
/// Devin splits a model id such as `swe-2-1-max` into two selectors: `model`
/// (the family plus a level suffix, e.g. `swe-2-1-medium`) and `thought_level`
/// (e.g. `max`). A trailing `-<level>` counts as a level only when it is one of
/// the session's `thought_level` values, so the family must match exactly and a
/// requested level must be the session's current level. A speed selector must be
/// `standard`, the normal-speed id a measured session reported; the value order
/// is only a SHOULD in ACP, so position proves nothing. Missing, ambiguous, or
/// conflicting settings fail closed.
fn check_model(options: &Value, requested: &str) -> std::result::Result<(), String> {
    let options = options
        .as_array()
        .ok_or_else(|| capability_missing("session config options reporting the model"))?;
    let model = selector(options, "model")?
        .ok_or_else(|| capability_missing("a `model` session config option"))?;
    let level = selector(options, "thought_level")?;
    let levels = level
        .as_ref()
        .map_or(&[][..], |level| level.values.as_slice());
    let (wanted_family, wanted_level) = split_level(requested, levels);
    let (family, _) = split_level(model.current, levels);
    let level_matches = match (wanted_level, &level) {
        (None, _) => true,
        (Some(wanted), Some(level)) => level.current == wanted,
        (Some(_), None) => false,
    };
    let speed_standard = match options
        .iter()
        .find(|option| option["id"] == "speed" || option["category"] == "speed")
    {
        None => true,
        Some(option) if option["type"] == "boolean" => option["currentValue"] == false,
        Some(_) => selector(options, "speed")?.is_some_and(|speed| speed.current == "standard"),
    };
    if wanted_family == family && level_matches && speed_standard {
        return Ok(());
    }
    let level = level.map_or("<none>", |level| level.current);
    Err(format!(
        "requested Devin model '{requested}' does not match this session (model '{}', thought level '{level}'){}",
        model.current,
        if speed_standard {
            ""
        } else {
            " and the speed is not `standard`"
        }
    ))
}

fn usage_round(
    usage: &Value,
    model: Option<&str>,
    cost_before: Option<f64>,
    cost_after: Option<f64>,
) -> Option<crate::usage::UsageRound> {
    let field = |name: &str| usage.get(name).and_then(Value::as_u64);
    let cost_usd = match (cost_before, cost_after) {
        (before, Some(after)) => {
            Some(after - before.unwrap_or(0.0)).filter(|cost| cost.is_finite() && *cost >= 0.0)
        }
        _ => None,
    };
    let counts = crate::usage::UsageCounts {
        input_tokens: field("inputTokens"),
        output_tokens: field("outputTokens"),
        reasoning_tokens: field("thoughtTokens"),
        cache_read_input_tokens: field("cachedReadTokens"),
        cache_creation_input_tokens: field("cachedWriteTokens"),
        cost_usd,
    };
    (!counts.is_empty()).then(|| crate::usage::UsageRound {
        model: model.map(str::to_owned),
        counts,
    })
}

fn absolute_command(command: &str, cwd: &Path, path: Option<&String>) -> String {
    let candidate = Path::new(command);
    if candidate.is_absolute() {
        return command.to_owned();
    }
    if candidate.components().count() > 1 {
        return cwd.join(candidate).to_string_lossy().into_owned();
    }
    let path = path
        .map(OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    path.iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(command))
        .find(|candidate| candidate.is_file())
        .map_or_else(
            || command.to_owned(),
            |found| found.to_string_lossy().into_owned(),
        )
}

fn drain_stderr(mut pipe: impl Read + Send + 'static, tail: Arc<Mutex<Vec<u8>>>) {
    std::thread::spawn(move || {
        let mut buf = [0_u8; 4096];
        while let Ok(read) = pipe.read(&mut buf) {
            if read == 0 {
                break;
            }
            let mut tail = tail
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tail.extend_from_slice(&buf[..read]);
            let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
            tail.drain(..excess);
        }
    });
}

fn with_stderr(message: &str, tail: &Mutex<Vec<u8>>) -> String {
    let tail = tail
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let text = String::from_utf8_lossy(&tail);
    let text = text.trim();
    if text.is_empty() {
        message.to_owned()
    } else {
        format!("{message}; Devin stderr: {text}")
    }
}

fn private_dir() -> std::io::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("cruise-devin-{}", uuid::Uuid::new_v4().simple()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(dir)
}

fn write_private_file(path: &Path, value: &Value) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()
}

fn remove_dir(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(test)]
mod tests;
