//! The workload behind the [`Controller`]: moves the base commit into the VM,
//! runs command steps over the tunnel, and imports the result.
//!
//! One launch gets one [`Tunnel`]: the VM serves a single session in its
//! lifetime, and a second connection is refused with HTTP 409 even after the
//! first ends. A restarted driver therefore never reconnects; recovery winds
//! the launch down. The host end is a `microvm-connect` child process in
//! production ([`ConnectTransport`]); tests substitute any byte stream through
//! the [`Transport`] seam. The token lives only in a 0600 config file that the
//! launcher deletes once the session is proven open. It never appears in
//! argv, an environment variable, a log or an error.
//!
//! Command steps are the exec-worker's `bash` calls. A per-call marker in the
//! harness's own stdout carries the exit code, because the worker's result
//! schema belongs to the pinned jcode and is not part of this contract. Output
//! is reconstructed from the streamed chunks; the final result text is never
//! parsed for content. Calls that outlive the worker's per-call timeout are
//! not theirs to finish, so long-running commands run as tracked detached
//! jobs: a per-job token in their environment spares them from the guest
//! agent's per-call cleanup, and the driver polls their control directory —
//! outside the workspace, where no `git clean` can reach it — until they exit.

use super::egress::{AllowRule, Policy, Rejection, TranslationSettings, UserSettings};
use super::lifecycle::{HookError, Workload, WorkloadPoll};
use super::messages::Reply;

pub use super::messages::Stream;
use super::pack::{self, BaseSnapshot, ImportOutcome, Payload};
use super::proxy::{self, Upstream};
use super::streams::Streams;
use super::tunnel::{Channel, Frame, HEARTBEAT_INTERVAL, read_frames, write_frames};
use crate::error::{CruiseError, Result};
use crate::microvm::config::NetworkConfig;
use crate::microvm::host_release::HostRelease;
use crate::step_workspace::GuestPrompt;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

pub(super) const QUEUE: usize = 16;
/// Receives one streamed output chunk of a call.
type ChunkSink<'a> = &'a mut (dyn FnMut(Stream, &str) + Send);
/// Base64 bytes per `write` call. One frame holds far more, but a smaller chunk
/// keeps one failure cheap to repeat and bounds memory per call.
const WRITE_CHUNK: usize = 256 * 1024;
/// Bytes read back per `dd` call. The pinned worker cuts a `bash` answer after
/// 30000 characters, so one read plus the exit marker stays below that.
const READ_CHUNK: u64 = 24 * 1024;
/// The worker is given this long to answer a file transfer or housekeeping call.
const TRANSFER_TIMEOUT_MS: u64 = 120_000;
/// Time the transport child may take to exit once its input is closed.
const REAP_GRACE: Duration = Duration::from_secs(10);
/// The longest a control call may take: starting, polling, stopping or
/// removing a detached command. None of them does more than a few seconds of
/// work, and each stays far under the pinned worker's promotion ceiling, so
/// the worker never promotes a call to its untracked background.
const CONTROL_TIMEOUT_MS: u64 = 30_000;
/// How often a running command's output and status files are read.
const DETACHED_POLL: Duration = Duration::from_secs(1);
/// Output bytes of one stream one poll reads at most. Base64 of both streams
/// stays under the 30000 characters the worker keeps of one answer, and a busy
/// command drains over several polls instead of breaking one.
const POLL_CHUNK: u64 = 9 * 1024;
/// Output bytes of one stream the host keeps in total. Beyond it the text is
/// dropped once noted; the command itself is never truncated.
const OUTPUT_TOTAL_CAP: usize = 64 * 1024 * 1024;
/// Guest directories the driver scribbles in. Both live outside the
/// workspace, so `git clean` or the export's `git add --all` can never reach
/// them, and a runaway command wiping one is detected as a lost status.
const JOBS_ROOT: &str = "/tmp/cruise-jobs";

/// Ends a transport once its input stream is closed.
pub type Reaper = Box<dyn FnOnce() -> BoxFuture<'static, io::Result<()>> + Send>;

/// A byte stream pair with a reaper for whatever carries it.
pub struct TransportSession {
    pub read: Box<dyn AsyncRead + Unpin + Send>,
    pub write: Box<dyn AsyncWrite + Unpin + Send>,
    /// Ends whatever carries the stream and reclaims it. Called at most once.
    pub reaper: Reaper,
}

/// What carries the tunnel bytes. Production dials the VM endpoint through
/// `microvm-connect`; tests drive the same protocol over memory or processes.
pub trait Transport: Send + Sync {
    /// Open the stream. `home` is the launch's private directory; a config
    /// file written into it must be mode 0600.
    fn open<'a>(
        &'a self,
        home: &'a Path,
        endpoint: &'a str,
        token: &'a str,
    ) -> BoxFuture<'a, io::Result<TransportSession>>;
}

/// A VM's endpoint and a fresh auth token for it. The token is never logged,
/// never written outside the 0600 connect config, and never part of an error.
pub struct VmEndpoint {
    pub url: String,
    pub token: String,
}

/// Resolves a VM's endpoint and mints a token once the launch knows the VM id.
/// The id only exists after the controller's launch answer, so resolution is
/// lazy: the first tunnel opening asks for it. Production is the AWS client.
pub trait EndpointSource: Send + Sync {
    /// Resolve the endpoint and a fresh token. Error text must never carry
    /// the token, an account id, or service message bodies.
    fn resolve<'a>(
        &'a self,
        vm_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<VmEndpoint, String>>;
}

/// The production transport: `cruise internal microvm-connect --config <file>`.
#[derive(Debug, Clone)]
pub struct ConnectTransport {
    /// Absolute path of the cruise binary, because the child is started with a
    /// cleared environment.
    pub cruise: PathBuf,
}

impl Transport for ConnectTransport {
    fn open<'a>(
        &'a self,
        home: &'a Path,
        endpoint: &'a str,
        token: &'a str,
    ) -> BoxFuture<'a, io::Result<TransportSession>> {
        Box::pin(async move {
            let config = home.join("connect.json");
            write_connect_config(&config, endpoint, token)?;
            let mut child = Command::new(&self.cruise)
                .args(["internal", "microvm-connect", "--config"])
                .arg(&config)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .process_group(0)
                .kill_on_drop(true)
                .spawn()
                .map_err(|error| {
                    io::Error::other(format!("could not start microvm-connect: {error}"))
                })?;
            let (Some(write), Some(read)) = (child.stdin.take(), child.stdout.take()) else {
                return Err(io::Error::other("microvm-connect has no stdio"));
            };
            let reaper = move || -> BoxFuture<'static, io::Result<()>> {
                Box::pin(async move {
                    match timeout(REAP_GRACE, child.wait()).await {
                        Ok(Ok(_status)) => Ok(()),
                        Ok(Err(error)) => Err(error),
                        Err(_) => {
                            if let Some(group) = child.id().and_then(|pid| i32::try_from(pid).ok())
                            {
                                // SAFETY: the unreaped child still owns this process group ID.
                                unsafe { libc::killpg(group, libc::SIGKILL) };
                            }
                            child.wait().await.map(|_| ())
                        }
                    }
                })
            };
            Ok(TransportSession {
                read: Box::new(read),
                write: Box::new(write),
                reaper: Box::new(reaper),
            })
        })
    }
}

/// Write the connect config as a 0600 file owned by this user. The tunnel URL
/// is the endpoint's `/tunnel` path, `https` rewritten to `wss`.
fn write_connect_config(path: &Path, endpoint: &str, token: &str) -> io::Result<()> {
    use std::io::Write as _;
    let base = endpoint.trim_end_matches('/');
    let url = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}/tunnel")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}/tunnel")
    } else {
        base.to_owned()
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(&serde_json::to_vec(&json!({ "url": url, "token": token }))?)
}

/// One message of the tool channel routed to its call.
pub(super) enum ToolEvent {
    Reply(Reply),
    /// The tunnel broke or the guest broke the protocol.
    Broken,
}

/// Who waits for the answers to one call.
pub(super) enum Caller {
    Waiting(mpsc::Sender<ToolEvent>),
    /// The call was given up. An answer that is already on its way is dropped.
    Gone,
}

/// Most output one call may stream before the session is broken.
const MAX_CALL_OUTPUT: usize = 64 * 1024 * 1024;

/// The live tunnel of one launch. Command steps clone the channel that owns
/// it, so parallel steps share the VM like they share a worktree locally.
pub(crate) struct Tunnel {
    pub(super) inner: Arc<TunnelInner>,
}

pub(super) struct TunnelInner {
    pub(super) to_guest: mpsc::Sender<Frame>,
    pending: Mutex<HashMap<u64, Caller>>,
    next_id: AtomicU64,
    /// Once broken, every call fails. A broken tunnel never recovers, because
    /// the VM serves one session in its lifetime.
    pub(super) broken: watch::Sender<bool>,
    closed: AtomicBool,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Run only after the input stream is closed: it kills a child that does
    /// not exit, so running it earlier would end the session.
    reaper: Mutex<Option<Reaper>>,
}

impl TunnelInner {
    pub(super) fn lock(&self) -> MutexGuard<'_, HashMap<u64, Caller>> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self) -> bool {
        !*self.broken.borrow()
    }

    /// Reserve an id whose answers go to `events`.
    pub(super) fn register(&self, events: mpsc::Sender<ToolEvent>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock().insert(id, Caller::Waiting(events));
        id
    }

    /// One exec-worker call. Chunks go to `on_chunk` as they arrive. The
    /// answer is the worker's result: its text and its error.
    pub(super) async fn call(
        self: &Arc<Self>,
        name: &str,
        input: Value,
        timeout_ms: u64,
        mut on_chunk: Option<ChunkSink<'_>>,
    ) -> std::result::Result<(String, Option<String>), GuestError> {
        let broken = || GuestError::Transport("the session ended".into());
        if !self.is_open() {
            return Err(broken());
        }
        let (events, mut receiver) = mpsc::channel(QUEUE);
        let id = self.register(events);
        let request = json!({
            "type": "call",
            "id": id,
            "name": name,
            "input": input,
            "session_id": format!("microvm-{id}"),
            "message_id": format!("message-{id}"),
            "tool_call_id": format!("microvm-call-{id}"),
            "working_dir": null,
        });
        let frame = Frame {
            channel: Channel::Tool,
            payload: serde_json::to_vec(&request)
                .map_err(|error| GuestError::Transport(error.to_string()))?,
        };
        if self.to_guest.send(frame).await.is_err() {
            self.lock().remove(&id);
            return Err(broken());
        }
        let deadline = Duration::from_millis(timeout_ms + 30_000);
        let mut buffered = 0_usize;
        let outcome = timeout(deadline, async {
            loop {
                match receiver.recv().await {
                    Some(ToolEvent::Reply(Reply::OutputChunk { stream, data, .. })) => {
                        // The guest is hostile: what the host buffers is capped.
                        buffered = buffered.saturating_add(data.len());
                        if buffered > MAX_CALL_OUTPUT {
                            break_session(self);
                            return Err(GuestError::Transport(
                                "the guest sent too much output".into(),
                            ));
                        }
                        if let Some(on_chunk) = on_chunk.as_deref_mut() {
                            on_chunk(stream, &data);
                        }
                    }
                    Some(ToolEvent::Reply(Reply::Result { output, error, .. })) => {
                        return Ok((output, error));
                    }
                    Some(ToolEvent::Reply(Reply::EnvInfo { .. })) => {
                        break_session(self);
                        return Err(GuestError::Transport(
                            "the guest answered a call that is not open".into(),
                        ));
                    }
                    Some(ToolEvent::Broken) | None => return Err(broken()),
                }
            }
        })
        .await;
        if let Ok(result) = outcome {
            self.lock().remove(&id);
            return result;
        }
        // The answer may still come, and must not count as unasked for.
        self.lock().insert(id, Caller::Gone);
        Err(GuestError::Transport(
            "the guest did not answer in time".into(),
        ))
    }
}

impl Tunnel {
    /// Start the session over one transport stream. The first frame is the
    /// relay authority's certificate, as the guest agent requires.
    pub(crate) fn start(session: TransportSession, relay: Arc<proxy::Relay>) -> io::Result<Self> {
        let (to_guest, outgoing) = mpsc::channel(QUEUE);
        let (incoming, from_guest) = mpsc::channel(QUEUE);
        let inner = Arc::new(TunnelInner {
            to_guest,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            broken: watch::Sender::new(false),
            closed: AtomicBool::new(false),
            tasks: Mutex::new(Vec::new()),
            reaper: Mutex::new(None),
        });
        // The certificate is the first frame: it is queued before any call.
        inner
            .to_guest
            .try_send(Frame {
                channel: Channel::Authority,
                payload: relay.ca_certificate_pem().as_bytes().to_vec(),
            })
            .map_err(|_| io::Error::other("the tunnel queue is not open"))?;
        let writer = tokio::spawn(async move {
            let _ = write_frames(session.write, outgoing).await;
        });
        let reader = tokio::spawn(read_frames(session.read, incoming));
        let heartbeat = tokio::spawn(heartbeats(inner.to_guest.clone()));
        let dispatch = tokio::spawn(dispatch(inner.clone(), from_guest, relay));
        inner
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend([writer, reader, heartbeat, dispatch]);
        inner
            .reaper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(session.reaper);
        Ok(Self { inner })
    }

    /// Run `task` until the session closes.
    pub(super) fn keep(&self, task: JoinHandle<()>) {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }

    /// See [`TunnelInner::call`].
    async fn call(
        &self,
        name: &str,
        input: Value,
        timeout_ms: u64,
        on_chunk: Option<ChunkSink<'_>>,
    ) -> std::result::Result<(String, Option<String>), GuestError> {
        self.inner.call(name, input, timeout_ms, on_chunk).await
    }

    /// Cancel every open call. Best effort: the worker drops cancelled calls,
    /// and the guest agent stops their processes.
    fn cancel_open(&self) {
        let ids: Vec<u64> = self
            .inner
            .lock()
            .iter()
            .filter(|(_, caller)| matches!(caller, Caller::Waiting(_)))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let payload =
                serde_json::to_vec(&json!({"type": "cancel", "id": id})).unwrap_or_default();
            let _ = self.inner.to_guest.try_send(Frame {
                channel: Channel::Tool,
                payload,
            });
        }
    }

    /// End the session. Cancels open calls, closes the transport's input so
    /// the guest agent stops its work, and gives the transport its grace to
    /// exit before what is left is torn down. Idempotent.
    pub(crate) async fn close(&self) {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        self.cancel_open();
        // Closing the write side is what tells the guest to finish. The writer
        // task owns it; aborting the task drops the stream.
        let tasks: Vec<JoinHandle<()>> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect();
        for task in &tasks {
            task.abort();
        }
        // An aborted task drops its stream only once it has been joined.
        for task in tasks {
            let _ = task.await;
        }
        let reaper = self
            .inner
            .reaper
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(reaper) = reaper {
            let _ = timeout(REAP_GRACE * 2, reaper()).await;
        }
        self.inner.broken.send_replace(true);
    }
}

/// A tunnel dropped without `close` (an error path, a cancelled driver) must
/// not keep heartbeating its guest. Dropping the reaper kills the child.
impl Drop for Tunnel {
    fn drop(&mut self) {
        for task in self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
        drop(
            self.inner
                .reaper
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

async fn heartbeats(to_guest: mpsc::Sender<Frame>) {
    let mut ticks = tokio::time::interval(HEARTBEAT_INTERVAL);
    loop {
        ticks.tick().await;
        if to_guest
            .send(Frame {
                channel: Channel::Heartbeat,
                payload: Vec::new(),
            })
            .await
            .is_err()
        {
            return;
        }
    }
}

/// Route guest frames to their calls and the proxy streams. Any protocol
/// violation by the hostile guest breaks the session: no further call runs.
async fn dispatch(
    inner: Arc<TunnelInner>,
    mut from_guest: mpsc::Receiver<io::Result<Frame>>,
    relay: Arc<proxy::Relay>,
) {
    let streams = Streams::new(inner.to_guest.clone());
    loop {
        let Some(Ok(frame)) = from_guest.recv().await else {
            break_session(&inner);
            return;
        };
        match frame {
            Frame {
                channel: Channel::Tool,
                payload,
            } => {
                let Ok(mut reply) = Reply::parse(&payload) else {
                    break_session(&inner);
                    return;
                };
                if reply.sanitize().is_err() {
                    break_session(&inner);
                    return;
                }
                let sender = {
                    let mut pending = inner.lock();
                    match pending.get(&reply.id()) {
                        Some(Caller::Waiting(sender)) => Some(Some(sender.clone())),
                        Some(Caller::Gone) => {
                            if reply.is_last() {
                                pending.remove(&reply.id());
                            }
                            Some(None)
                        }
                        None => None,
                    }
                };
                let Some(sender) = sender else {
                    break_session(&inner);
                    return;
                };
                let Some(sender) = sender else {
                    continue;
                };
                let _ = sender.send(ToolEvent::Reply(reply)).await;
            }
            Frame {
                channel: Channel::Proxy,
                payload,
            } => {
                if streams.receive_from_guest(&payload, &relay).is_err() {
                    break_session(&inner);
                    return;
                }
            }
            Frame {
                channel: Channel::Authority | Channel::Heartbeat,
                ..
            } => {
                break_session(&inner);
                return;
            }
        }
    }
}

fn break_session(inner: &Arc<TunnelInner>) {
    inner.broken.send_replace(true);
    for caller in inner.lock().values() {
        if let Caller::Waiting(sender) = caller {
            let _ = sender.try_send(ToolEvent::Broken);
        }
    }
}

/// Base64 length of a pack of `bytes` bytes.
fn encoded_len(bytes: u64) -> u64 {
    bytes.div_ceil(3) * 4
}

/// Read calls that fetch `encoded` base64 bytes, one [`READ_CHUNK`] each.
fn read_calls(encoded: u64) -> u64 {
    encoded.div_ceil(READ_CHUNK)
}

/// Longest a `collect` may run. It is one export call, then one read call per
/// chunk, each with its own [`TRANSFER_TIMEOUT_MS`] deadline. The budget covers
/// the largest pack the host accepts, so it never waits on a single fixed hook
/// limit for a transfer whose length grows with the workspace.
fn collect_time_limit() -> Duration {
    let largest = encoded_len(u64::try_from(pack::MAX_PACK_BYTES).unwrap_or(u64::MAX));
    let calls = 1 + read_calls(largest);
    Duration::from_millis(TRANSFER_TIMEOUT_MS) * u32::try_from(calls).unwrap_or(u32::MAX)
}

/// Shell-quote one word for `sh`.
pub(crate) fn shell_quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

/// The outcome of one bash call whose harness answered its marker.
pub struct BashOutcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Why a call failed. `Transport` means the outcome is unknown; the work may
/// or may not have run. `Tool` means the worker itself reported the failure,
/// so the call is over.
#[derive(Debug)]
pub enum GuestError {
    Transport(String),
    Tool(String),
}

impl std::fmt::Display for GuestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(detail) => write!(f, "the tunnel broke: {detail}"),
            Self::Tool(detail) => write!(f, "the guest reported: {detail}"),
        }
    }
}

/// The guest workspace channel the engine's steps run over. Implements the
/// operations `Workspace::Guest` needs, plus the launch's file transfer.
#[derive(Clone)]
pub struct GuestChannel {
    tunnel: Arc<Tunnel>,
    /// Serializes the transfer bash calls; concurrent command steps share the
    /// VM freely, but the pack transfer must not interleave with them.
    transfer: Arc<AsyncMutex<()>>,
    workdir: String,
    /// The transfer scratch directory, outside the workspace so the export's
    /// `git add --all` never packs it.
    scratch: String,
    /// The launch's private host directory, for the bridges' sockets.
    home: PathBuf,
    prompts: Option<Arc<PromptSetup>>,
}

/// What prompt steps need besides the tunnel. The model runs on the host in the
/// pinned jcode release; its tools reach the guest through a bridge.
#[derive(Debug)]
pub(crate) struct PromptSetup {
    pub(crate) release: HostRelease,
    /// Absolute path of the cruise binary that provides the bridge.
    pub(crate) cruise: PathBuf,
    pub(crate) base_commit: String,
}

impl std::fmt::Debug for GuestChannel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuestChannel")
            .field("workdir", &self.workdir)
            .finish_non_exhaustive()
    }
}

impl GuestChannel {
    pub(crate) fn new(tunnel: Tunnel, workdir: String, home: PathBuf) -> Self {
        Self {
            home,
            prompts: None,
            tunnel: Arc::new(tunnel),
            transfer: Arc::new(AsyncMutex::new(())),
            workdir,
            scratch: format!("/tmp/cruise-transfer-{}", uuid::Uuid::new_v4().simple()),
        }
    }

    /// Let this channel run prompt steps too.
    pub(crate) fn with_prompts(mut self, setup: PromptSetup) -> Self {
        self.prompts = Some(Arc::new(setup));
        self
    }

    /// Put a text file into a new directory outside the guest workspace, where
    /// steps can read it and the export does not see it. Returns its path.
    pub(crate) async fn write_input(&self, name: &str, text: &str) -> Result<PathBuf> {
        let directory = format!("/tmp/cruise-input-{}", uuid::Uuid::new_v4().simple());
        let outcome = self
            .bash(
                &format!("mkdir -m 700 {}", shell_quote(&directory)),
                &HashMap::new(),
                TRANSFER_TIMEOUT_MS,
            )
            .await
            .map_err(CruiseError::from)?;
        if outcome.exit_code != 0 {
            return Err(CruiseError::Other(
                "microVM guest: the input directory could not be created".into(),
            ));
        }
        let path = format!("{directory}/{name}");
        self.write_file(&path, text)
            .await
            .map_err(CruiseError::from)?;
        Ok(path.into())
    }

    fn scratch(&self) -> String {
        self.scratch.clone()
    }

    /// One bash call with the marker harness. `command` runs as `sh -c` inside
    /// the guest workspace with `env` added. The exit code comes only from the
    /// marker. An `exit_code` of -1 means the marker never arrived: the worker
    /// killed the harness or the promotion ceiling hit, and the guest agent
    /// has stopped every process of the call before answering, so the call is
    /// over but failed.
    pub(crate) async fn bash(
        &self,
        command: &str,
        env: &HashMap<String, String>,
        timeout_ms: u64,
    ) -> std::result::Result<BashOutcome, GuestError> {
        let marker = format!("CRUISE_RESULT_{}", uuid::Uuid::new_v4().simple());
        let env_prefix = env
            .iter()
            .map(|(key, value)| shell_quote(&format!("{key}={value}")))
            .collect::<Vec<_>>()
            .join(" ");
        let cd = shell_quote(&self.workdir);
        let env_word = if env_prefix.is_empty() {
            String::new()
        } else {
            format!("env {env_prefix} ")
        };
        let harness = format!(
            "mkdir -p {cd} && cd {cd} && {env_word}sh -c {command}\ncode=$?\nprintf '\\n{marker}=%s\\n' \"$code\"\n",
            command = shell_quote(command),
        );
        let mut stdout = String::new();
        let mut stderr = String::new();
        let (output, error) = self
            .tunnel
            .call(
                "bash",
                json!({"command": harness, "timeout": timeout_ms, "run_in_background": false}),
                timeout_ms,
                Some(&mut |stream: Stream, data: &str| match stream {
                    Stream::Stdout => stdout.push_str(data),
                    Stream::Stderr => stderr.push_str(data),
                }),
            )
            .await?;
        // The pinned worker answers `bash` with the whole output in the result:
        // stdout, then stderr. Chunks take precedence where a worker streams.
        let streamed = !stdout.is_empty() || !stderr.is_empty();
        if !streamed {
            stdout = output;
        }
        let marker_line = format!("{marker}=");
        let Some(position) = stdout.rfind(&marker_line) else {
            let detail = error.unwrap_or_else(|| {
                format!("the command did not report its exit within the {timeout_ms}ms limit")
            });
            return Ok(BashOutcome {
                exit_code: -1,
                stdout,
                stderr: format!(
                    "{stderr}{}cruise: microVM command outcome incomplete: {detail}",
                    if stderr.is_empty() { "" } else { "\n" }
                ),
            });
        };
        let tail = &stdout[position + marker_line.len()..];
        let (code, rest) = tail.split_once('\n').unwrap_or((tail, ""));
        let code: i32 = code
            .trim()
            .parse()
            .map_err(|_| GuestError::Transport("a malformed result marker".into()))?;
        if !streamed {
            rest.strip_prefix('\n')
                .unwrap_or(rest)
                .clone_into(&mut stderr);
        }
        // The marker is the harness's own output, not the command's. The
        // harness always prints one newline before the marker line, so exactly
        // one trailing newline belongs to the harness.
        stdout.truncate(position);
        if stdout.ends_with('\n') {
            stdout.pop();
        }
        Ok(BashOutcome {
            exit_code: code,
            stdout,
            stderr,
        })
    }

    /// Write text as one file through the `write` tool.
    async fn write_file(&self, path: &str, text: &str) -> std::result::Result<(), GuestError> {
        let (.., error) = self
            .tunnel
            .call(
                "write",
                json!({"file_path": path, "content": text}),
                TRANSFER_TIMEOUT_MS,
                None,
            )
            .await?;
        match error {
            None => Ok(()),
            Some(error) => Err(GuestError::Tool(error)),
        }
    }

    /// Transfer the base pack: base64 chunks as part files, assembled and
    /// checked in the guest, then unpacked. No error carries pack content.
    pub(crate) async fn deliver_pack(&self, base: &BaseSnapshot, pack_bytes: &[u8]) -> Result<()> {
        let _guard = self.transfer.lock().await;
        let scratch = self.scratch();
        self.bash(
            &format!("mkdir -p {}", shell_quote(&scratch)),
            &HashMap::new(),
            TRANSFER_TIMEOUT_MS,
        )
        .await
        .map_err(CruiseError::from)?;
        let encoded = STANDARD.encode(pack_bytes);
        let parts = encoded.len().div_ceil(WRITE_CHUNK);
        for (index, chunk) in encoded
            .as_bytes()
            .chunks(WRITE_CHUNK)
            .enumerate()
            .take(parts)
        {
            let part = format!("{scratch}/pack.b64.part{index:04}");
            let text = std::str::from_utf8(chunk)
                .map_err(|_| CruiseError::Other("base64 is not UTF-8".into()))?;
            self.write_file(&part, text)
                .await
                .map_err(CruiseError::from)?;
        }
        let expected_sha = pack::sha256_hex(pack_bytes);
        let assemble = format!(
            "cruise-runtime internal microvm-pack assemble --scratch {} --out {} --sha256 {}",
            shell_quote(&scratch),
            shell_quote(&format!("{scratch}/pack.bin")),
            shell_quote(&expected_sha),
        );
        let outcome = self
            .bash(&assemble, &HashMap::new(), TRANSFER_TIMEOUT_MS)
            .await
            .map_err(CruiseError::from)?;
        if outcome.exit_code != 0 {
            let detail = outcome
                .stderr
                .lines()
                .next()
                .map(|line| format!(": {line}"))
                .unwrap_or_default();
            return Err(CruiseError::Other(format!(
                "microVM guest: the pack did not survive the transfer (exit {}){detail}",
                outcome.exit_code
            )));
        }
        let unpack = format!(
            "cruise-runtime internal microvm-pack unpack --dest {} --base-commit {} --pack {}",
            shell_quote(&self.workdir),
            shell_quote(&base.commit),
            shell_quote(&format!("{scratch}/pack.bin")),
        );
        let outcome = self
            .bash(&unpack, &HashMap::new(), TRANSFER_TIMEOUT_MS)
            .await
            .map_err(CruiseError::from)?;
        if outcome.exit_code != 0 {
            return Err(CruiseError::Other(format!(
                "microVM guest: the guest could not unpack the base pack: {}",
                outcome.stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        let reported = outcome.stdout.trim_end();
        pack::verify_unpacked_tree(reported, base)
            .map_err(|error| CruiseError::Other(format!("microVM guest: {error}")))?;
        Ok(())
    }

    /// Export the workspace in the guest and import it on the host.
    /// Fetch the guest workspace's export. Nothing is imported here: the caller
    /// imports once the VM is confirmed gone, so the import never holds a VM up.
    pub(crate) async fn fetch_pack(&self, base: &BaseSnapshot) -> Result<FetchedPack> {
        let _guard = self.transfer.lock().await;
        let scratch = self.scratch();
        let pack_path = format!("{scratch}/export.pack");
        let export = format!(
            "cruise-runtime internal microvm-pack export --workspace {} --base-commit {} --out {} --base64-out {}.b64",
            shell_quote(&self.workdir),
            shell_quote(&base.commit),
            shell_quote(&pack_path),
            shell_quote(&pack_path),
        );
        let outcome = self
            .bash(&export, &HashMap::new(), TRANSFER_TIMEOUT_MS)
            .await
            .map_err(CruiseError::from)?;
        if outcome.exit_code != 0 {
            return Err(CruiseError::Other(format!(
                "microVM guest: the guest could not export the workspace: {}",
                outcome.stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        let report: Value = serde_json::from_str(outcome.stdout.trim()).map_err(|_| {
            CruiseError::Other("microVM guest: the export report is not valid JSON".into())
        })?;
        let tree = report["tree"].as_str().unwrap_or_default().to_owned();
        let sha256 = report["sha256"].as_str().unwrap_or_default().to_owned();
        let bytes = report["bytes"].as_u64().unwrap_or(0);
        let encoded_len = encoded_len(bytes);
        if bytes == 0 || encoded_len == 0 {
            return Err(CruiseError::Other(
                "microVM guest: the export report has no pack".into(),
            ));
        }
        if bytes > u64::try_from(pack::MAX_PACK_BYTES).unwrap_or(u64::MAX) {
            return Err(CruiseError::Other(
                "microVM guest: the export is larger than the pack limit".into(),
            ));
        }
        let mut encoded = String::new();
        for index in 0..read_calls(encoded_len) {
            let read = format!(
                "dd if={} bs={READ_CHUNK} skip={index} count=1 status=none",
                shell_quote(&format!("{pack_path}.b64")),
            );
            let outcome = self
                .bash(&read, &HashMap::new(), TRANSFER_TIMEOUT_MS)
                .await
                .map_err(CruiseError::from)?;
            if outcome.exit_code != 0 {
                return Err(CruiseError::Other(
                    "microVM guest: reading the export back failed".into(),
                ));
            }
            let chunk = outcome.stdout;
            if u64::try_from(chunk.len()).unwrap_or(u64::MAX) > READ_CHUNK {
                return Err(CruiseError::Other(
                    "microVM guest: the guest sent more export data than asked".into(),
                ));
            }
            encoded.push_str(&chunk);
        }
        if u64::try_from(encoded.len()).unwrap_or(0) != encoded_len {
            return Err(CruiseError::Other(format!(
                "microVM guest: the export came back as {} of {encoded_len} base64 bytes",
                encoded.len()
            )));
        }
        let pack = STANDARD.decode(&encoded).map_err(|_| {
            CruiseError::Other("microVM guest: the export is not valid base64".into())
        })?;
        Ok(FetchedPack { tree, sha256, pack })
    }

    /// The tree object id of the guest workspace's current contents.
    pub(crate) async fn tree_id(&self) -> Result<String> {
        let outcome = self
            .bash(
                &format!(
                    "cruise-runtime internal microvm-pack tree --workspace {}",
                    shell_quote(&self.workdir)
                ),
                &HashMap::new(),
                TRANSFER_TIMEOUT_MS,
            )
            .await
            .map_err(|error| CruiseError::Other(format!("microVM guest: {error}")))?;
        if outcome.exit_code != 0 {
            return Err(CruiseError::Other(format!(
                "microVM guest: the guest could not compute the workspace tree: {}",
                outcome.stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        Ok(outcome.stdout.trim().to_owned())
    }

    /// The guest's HEAD commit, or `None` when unborn.
    pub(crate) async fn head(&self) -> Result<Option<String>> {
        let outcome = self
            .bash(
                "git rev-parse --verify HEAD 2>/dev/null || true",
                &HashMap::new(),
                TRANSFER_TIMEOUT_MS,
            )
            .await
            .map_err(|error| CruiseError::Other(format!("microVM guest: {error}")))?;
        let head = outcome.stdout.trim();
        if head.len() == 40 || head.len() == 64 {
            Ok(Some(head.to_owned()))
        } else {
            Ok(None)
        }
    }

    /// One bash call without output callbacks, for the operator path and tests.
    ///
    /// # Errors
    /// Returns a `GuestError` when the call's outcome is unknown or the worker
    /// reports a failure.
    pub async fn run_bash(
        &self,
        command: &str,
        env: &HashMap<String, String>,
        timeout_ms: u64,
    ) -> std::result::Result<BashOutcome, GuestError> {
        self.bash(command, env, timeout_ms).await
    }

    /// Start `command` detached in the guest workspace and return its control
    /// directory. The starter returns only once the wrapper has written its
    /// process group id: the guest agent's per-call cleanup runs only while
    /// no call is open, so every started job is registered before any cleanup
    /// could scan. The wrapper carries `CRUISE_JOB_TOKEN` in its environment
    /// from the moment it is exec'd, which is how the agent tells a tracked
    /// job from a command's leftover processes and spares it. There is no
    /// per-command ceiling; the run's remaining VM lifetime is the bound.
    async fn start_detached(
        &self,
        command: &str,
        env: &HashMap<String, String>,
    ) -> std::result::Result<String, GuestError> {
        let token = uuid::Uuid::new_v4().simple().to_string();
        let dir = format!("{JOBS_ROOT}/{token}");
        let quoted_dir = shell_quote(&dir);
        let env_prefix = env
            .iter()
            .map(|(key, value)| shell_quote(&format!("{key}={value}")))
            .collect::<Vec<_>>()
            .join(" ");
        let env_word = if env_prefix.is_empty() {
            String::new()
        } else {
            format!("env {env_prefix} ")
        };
        // The setsid'd shell is a session leader, so its pid is its process
        // group: the kill call uses it as the group. `cd` is part of the
        // condition, so its failure still ends in a written status.
        let wrapper = format!(
            "echo $$ >{quoted_dir}/pgid\ncd {workdir} && {env_word}sh -c {command} >{quoted_dir}/out 2>{quoted_dir}/err\ncode=$?\necho $code >{quoted_dir}/status\n",
            workdir = shell_quote(&self.workdir),
            command = shell_quote(command),
        );
        // The token is in the environment from exec, before the wrapper's
        // first instruction, so the agent's reaper never sees the job
        // unprotected. The wait keeps the starter call open until the pgid is
        // registered, closing the race with a parallel call's cleanup.
        let starter = format!(
            "mkdir -p {quoted_dir} {workdir} && (setsid env CRUISE_JOB_TOKEN={token} sh -c {wrapper} </dev/null >/dev/null 2>&1 &) && for try in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do [ -s {quoted_dir}/pgid ] && break; sleep 0.2; done; [ -s {quoted_dir}/pgid ] && echo started",
            workdir = shell_quote(&self.workdir),
            wrapper = shell_quote(&wrapper),
        );
        let outcome = self
            .bash(&starter, &HashMap::new(), CONTROL_TIMEOUT_MS)
            .await?;
        if outcome.exit_code != 0 || !outcome.stdout.lines().any(|line| line == "started") {
            return Err(GuestError::Tool(format!(
                "the command could not be started: {}",
                outcome.stderr.lines().next().unwrap_or("unknown error")
            )));
        }
        Ok(dir)
    }

    /// Read the status and the new output of a detached command. The answer
    /// is three lines: `S` plus the exit code once written (`LOST` when the
    /// wrapper is gone without one), and `O` and `E` plus the base64 of at
    /// most [`POLL_CHUNK`] output bytes after the 1-based `out_pos`/`err_pos`.
    /// Reading is capped per poll so one busy command can never break the
    /// worker's per-call output limit.
    async fn poll_detached(
        &self,
        dir: &str,
        out_pos: u64,
        err_pos: u64,
    ) -> std::result::Result<DetachedPoll, GuestError> {
        let quoted_dir = shell_quote(dir);
        // The wrapper writes its status before it exits, so once the wrapper
        // is seen dead the status file is final and is read again.
        let poll = format!(
            "pgid=$(cat {quoted_dir}/pgid 2>/dev/null); st=$(cat {quoted_dir}/status 2>/dev/null | tr -d '\\n'); if [ -z \"$st\" ] && {{ [ -z \"$pgid\" ] || [ ! -r /proc/$pgid/stat ] || grep -q ') Z ' /proc/$pgid/stat; }}; then st=$(cat {quoted_dir}/status 2>/dev/null | tr -d '\\n'); [ -n \"$st\" ] || st=LOST; fi; printf 'S%s\\n' \"$st\"; printf 'O'; tail -c +{out_pos} {quoted_dir}/out 2>/dev/null | head -c {POLL_CHUNK} | base64 | tr -d '\\n'; printf '\\nE'; tail -c +{err_pos} {quoted_dir}/err 2>/dev/null | head -c {POLL_CHUNK} | base64 | tr -d '\\n'; printf '\\n'",
        );
        let outcome = self
            .bash(&poll, &HashMap::new(), CONTROL_TIMEOUT_MS)
            .await?;
        if outcome.exit_code != 0 {
            return Err(GuestError::Tool(
                "reading the command's status failed".into(),
            ));
        }
        let mut lines = outcome.stdout.split('\n');
        let (Some(status), Some(out), Some(err)) = (lines.next(), lines.next(), lines.next())
        else {
            return Err(GuestError::Transport(
                "the status answer is missing its lines".into(),
            ));
        };
        let decode = |line: &str, tag: char| {
            let bytes = line
                .strip_prefix(tag)
                .and_then(|rest| STANDARD.decode(rest).ok())
                .ok_or_else(|| GuestError::Transport("a malformed status answer".into()))?;
            // The guest's share of a poll is bounded; anything more is not ours.
            if bytes.len() as u64 > POLL_CHUNK {
                return Err(GuestError::Transport(
                    "a status answer carries more output than one poll allows".into(),
                ));
            }
            Ok(bytes)
        };
        let status = status
            .strip_prefix('S')
            .ok_or_else(|| GuestError::Transport("a malformed status answer".into()))?;
        let code = match status {
            "" => None,
            "LOST" => {
                return Err(GuestError::Tool(
                    "the command ended without writing its status: its outcome is unknown".into(),
                ));
            }
            code => Some(
                code.trim()
                    .parse()
                    .map_err(|_| GuestError::Transport("a malformed exit status".into()))?,
            ),
        };
        Ok(DetachedPoll {
            code,
            out: decode(out, 'O')?,
            err: decode(err, 'E')?,
        })
    }

    /// Stop a detached command and remove its control directory. The process
    /// group is asked, then killed; whatever escaped the group still carries
    /// the job's token in its environment and is killed by that mark. Best
    /// effort: the VM's teardown is the final control.
    async fn stop_detached(&self, dir: &str) {
        let quoted_dir = shell_quote(dir);
        let token = dir.rsplit('/').next().unwrap_or_default();
        let kill = format!(
            "pgid=$(cat {quoted_dir}/pgid 2>/dev/null); if [ -n \"$pgid\" ]; then kill -TERM -\"$pgid\" 2>/dev/null && sleep 2; kill -KILL -\"$pgid\" 2>/dev/null; fi; if [ -d /proc ]; then for proc in /proc/[0-9]*; do if tr '\\0' '\\n' <\"$proc/environ\" 2>/dev/null | grep -qx 'CRUISE_JOB_TOKEN={token}'; then kill -KILL \"${{proc#/proc/}}\" 2>/dev/null; fi; done; fi; rm -rf {quoted_dir}; true"
        );
        let _ = self.bash(&kill, &HashMap::new(), CONTROL_TIMEOUT_MS).await;
    }

    /// Run one step command in the guest. There is no per-command ceiling:
    /// the worker only ever runs the short starter, poll and stop calls, so
    /// its promotion ceiling never applies, and the command itself runs
    /// detached until it exits, `timeout` passes, or `cancel_token` fires. The
    /// exit code is always the command's own, read from the status file the
    /// harness writes.
    ///
    /// # Errors
    /// Returns a `GuestError` when the command cannot be started or its status
    /// cannot be read; the outcome is then unknown.
    pub async fn run_detached(
        &self,
        command: &str,
        env: &HashMap<String, String>,
        timeout: Option<Duration>,
        mut on_output: Option<ChunkSink<'_>>,
        cancel_token: Option<&crate::cancellation::CancellationToken>,
    ) -> std::result::Result<BashOutcome, GuestError> {
        let dir = self.start_detached(command, env).await?;
        let started = std::time::Instant::now();
        let mut out_pos = 1_u64;
        let mut err_pos = 1_u64;
        let mut out = StreamText::new(Stream::Stdout);
        let mut err = StreamText::new(Stream::Stderr);
        let exit = loop {
            if cancel_token.is_some_and(crate::cancellation::CancellationToken::is_cancelled) {
                break CommandEnd::Cancelled;
            }
            if timeout.is_some_and(|limit| started.elapsed() >= limit) {
                break CommandEnd::TimedOut;
            }
            let poll_call = self.poll_detached(&dir, out_pos, err_pos);
            tokio::pin!(poll_call);
            let polled = match cancel_token {
                Some(token) => tokio::select! {
                    result = &mut poll_call => result,
                    () = token.cancelled() => break CommandEnd::Cancelled,
                },
                None => poll_call.await,
            };
            let poll = match polled {
                Ok(poll) => poll,
                Err(error) => {
                    self.stop_detached(&dir).await;
                    return Err(error);
                }
            };
            out_pos += poll.out.len() as u64;
            err_pos += poll.err.len() as u64;
            out.absorb(&poll.out, &mut on_output);
            err.absorb(&poll.err, &mut on_output);
            if let Some(code) = poll.code {
                // The files are final once the status exists. Keep reading
                // until each stream is drained, its cap is reached, or the
                // read budget is spent. A short read means the file ended.
                let drained = |more: bool, full: bool, pos: u64| {
                    !more || full || pos > OUTPUT_TOTAL_CAP as u64
                };
                let out_more = poll.out.len() as u64 == POLL_CHUNK;
                let err_more = poll.err.len() as u64 == POLL_CHUNK;
                if drained(out_more, out.full, out_pos) && drained(err_more, err.full, err_pos) {
                    break CommandEnd::Exited(code);
                }
                continue;
            }
            let wait = tokio::time::sleep(DETACHED_POLL);
            match cancel_token {
                Some(token) => {
                    tokio::select! {
                        () = wait => {}
                        () = token.cancelled() => break CommandEnd::Cancelled,
                    }
                }
                None => wait.await,
            }
        };
        self.stop_detached(&dir).await;
        let stdout = out.finish();
        let stderr = err.finish();
        match exit {
            CommandEnd::Exited(exit_code) => Ok(BashOutcome {
                exit_code,
                stdout,
                stderr,
            }),
            CommandEnd::TimedOut => Ok(BashOutcome {
                exit_code: -1,
                stdout,
                stderr: format!(
                    "{stderr}{}cruise: microVM command timed out; the processes it started were signalled to stop",
                    if stderr.is_empty() { "" } else { "\n" }
                ),
            }),
            CommandEnd::Cancelled => Ok(BashOutcome {
                exit_code: -1,
                stdout,
                stderr: format!(
                    "{stderr}{}cruise: microVM command cancelled; the processes it started were signalled to stop",
                    if stderr.is_empty() { "" } else { "\n" }
                ),
            }),
        }
    }

    /// End the session.
    pub(crate) async fn close(&self) {
        self.tunnel.close().await;
    }

    /// Cancel every open call without closing the session.
    pub(crate) fn cancel(&self) {
        self.tunnel.cancel_open();
    }
}

/// One poll of a detached command: its exit code once written, the new
/// output bytes of each stream and the output files' sizes.
struct DetachedPoll {
    code: Option<i32>,
    out: Vec<u8>,
    err: Vec<u8>,
}

/// Why a detached command ended.
enum CommandEnd {
    Exited(i32),
    TimedOut,
    Cancelled,
}

/// Decode `bytes` as one piece of an incremental UTF-8 stream. An incomplete
/// trailing sequence stays in `carry` for the next piece.
/// One output stream of a detached command: the text kept for the caller,
/// bounded by [`OUTPUT_TOTAL_CAP`], with the control sequences stripped and
/// the UTF-8 split across polls held back. Output past the cap is neither
/// kept nor forwarded.
struct StreamText {
    stream: Stream,
    carry: Vec<u8>,
    strip: super::messages::ControlStrip,
    text: String,
    /// What the kept output costs against [`OUTPUT_TOTAL_CAP`]: its bytes, and
    /// a line overhead for each newline, since every line is logged on its own.
    spent: usize,
    full: bool,
}

/// What one logged line costs beyond its bytes: its stream tag and timestamp.
const LINE_LOG_OVERHEAD: usize = 64;

impl StreamText {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            carry: Vec::new(),
            strip: super::messages::ControlStrip::new(),
            text: String::new(),
            spent: 0,
            full: false,
        }
    }

    fn absorb(&mut self, bytes: &[u8], on_output: &mut Option<ChunkSink<'_>>) {
        let piece = self.strip.push(&decode_piece(&mut self.carry, bytes));
        self.keep(&piece, on_output);
    }

    fn keep(&mut self, piece: &str, on_output: &mut Option<ChunkSink<'_>>) {
        if self.full || piece.is_empty() {
            return;
        }
        let remaining = OUTPUT_TOTAL_CAP.saturating_sub(self.spent);
        let whole = piece.len() + LINE_LOG_OVERHEAD * piece.matches('\n').count();
        let (end, used) = if whole <= remaining {
            (piece.len(), whole)
        } else {
            self.full = true;
            let (mut end, mut used) = (0, 0);
            for (at, ch) in piece.char_indices() {
                let next = used + ch.len_utf8() + if ch == '\n' { LINE_LOG_OVERHEAD } else { 0 };
                if next > remaining {
                    break;
                }
                (end, used) = (at + ch.len_utf8(), next);
            }
            (end, used)
        };
        let kept = &piece[..end];
        self.spent += used;
        self.text.push_str(kept);
        if !kept.is_empty()
            && let Some(on_output) = on_output.as_deref_mut()
        {
            on_output(self.stream, kept);
        }
        if self.full {
            self.text
                .push_str("\ncruise: microVM output beyond the 64 MiB limit is dropped");
        }
    }

    fn finish(mut self) -> String {
        let tail = std::mem::replace(&mut self.strip, super::messages::ControlStrip::new())
            .finish(&String::from_utf8_lossy(&self.carry));
        self.keep(&tail, &mut None);
        self.text
    }
}

fn decode_piece(carry: &mut Vec<u8>, bytes: &[u8]) -> String {
    carry.extend_from_slice(bytes);
    let valid = match std::str::from_utf8(carry) {
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        _ => carry.len(),
    };
    let piece = String::from_utf8_lossy(&carry[..valid]).into_owned();
    carry.drain(..valid);
    piece
}

impl From<GuestError> for CruiseError {
    fn from(error: GuestError) -> Self {
        Self::Other(format!("microVM guest: {error}"))
    }
}

impl crate::step_workspace::GuestWorkspace for GuestChannel {
    fn run_command<'a>(
        &'a self,
        request: crate::step_workspace::GuestCommand<'a>,
    ) -> BoxFuture<'a, Result<crate::step::command::CommandResult>> {
        Box::pin(async move {
            let mut log = |stream: Stream, data: &str| {
                if let Some(on_step_log) = request.on_step_log {
                    let name = match stream {
                        Stream::Stdout => "stdout",
                        Stream::Stderr => "stderr",
                    };
                    for line in data.split_inclusive('\n') {
                        on_step_log(name, line.trim_end_matches('\n'));
                    }
                }
            };
            let outcome = self
                .run_detached(
                    request.command,
                    request.env,
                    request.timeout,
                    Some(&mut log),
                    request.cancel_token,
                )
                .await
                .map_err(|error| CruiseError::Other(format!("microVM guest: {error}")))?;
            Ok(crate::step::command::CommandResult {
                success: outcome.exit_code == 0,
                stderr: outcome.stderr,
                exit_code: (outcome.exit_code >= 0).then_some(outcome.exit_code),
                signal: None,
            })
        })
    }

    fn head(&self) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(self.head())
    }

    fn tree_id(&self) -> BoxFuture<'_, Result<String>> {
        Box::pin(self.tree_id())
    }

    fn open_prompt(&self) -> Result<GuestPrompt> {
        let failed = |reason: String| {
            CruiseError::Other(format!("microVM prompt steps cannot run: {reason}"))
        };
        let setup = self
            .prompts
            .as_ref()
            .ok_or_else(|| failed("the launch has no host jcode release".into()))?;
        let cruise = setup
            .cruise
            .to_str()
            .ok_or_else(|| failed("the path of cruise is not UTF-8".into()))?;
        // Unix limits a socket's whole path to about 100 bytes, so the name is short.
        let name = uuid::Uuid::new_v4().simple().to_string();
        let socket = self.home.join(&name[..8]);
        let path = socket
            .to_str()
            .ok_or_else(|| failed("the state directory's path is not UTF-8".into()))?;
        let worker_command = format!(
            "{} internal microvm-bridge --workdir {} --attach {}",
            shell_quote(cruise),
            shell_quote(&self.workdir),
            shell_quote(path),
        );
        let lease = self
            .tunnel
            .lend(socket.clone(), self.workdir.clone())
            .map_err(|error| {
                failed(format!(
                    "the bridge socket {} could not be opened: {error}; a shorter XDG_STATE_HOME helps when the path is too long",
                    socket.display()
                ))
            })?;
        Ok(GuestPrompt {
            release: setup.release.clone(),
            worker_command,
            workdir: self.workdir.clone(),
            base_commit: setup.base_commit.clone(),
            branch: pack::guest_branch().to_owned(),
            end: Box::new(move || lease.end()),
        })
    }
}

/// The directory holding every launch's host state, next to the ledger
/// directory (`<state>/microvm-homes`).
#[must_use]
pub fn homes_root(store: &super::ledger::LedgerStore) -> PathBuf {
    store.dir().with_file_name("microvm-homes")
}

/// Per-launch host state directory, removed by the `delete_home` hook.
pub(crate) struct LaunchHome {
    path: PathBuf,
}

impl LaunchHome {
    pub(crate) fn create(root: &Path, launch_id: &str) -> io::Result<Self> {
        let path = root.join(launch_id);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&path)?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn remove(&self) -> io::Result<()> {
        std::fs::remove_dir_all(&self.path)
    }
}

/// Removes a secret file when the scope ends, however it ends.
struct UnlinkOnDrop(PathBuf);

impl Drop for UnlinkOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What the workflow executor reports. `Err` is a workflow failure, not a
/// transport failure: the VM is wound down through the same hooks either way.
pub type Execution =
    Box<dyn FnOnce(GuestChannel) -> BoxFuture<'static, std::result::Result<(), String>> + Send>;

/// Production settings for one launch's workload.
pub struct WorkloadSettings {
    /// The host repository the export is imported into.
    pub repo: PathBuf,
    /// The pinned base commit and tree.
    pub base: BaseSnapshot,
    /// The reference the import creates, for example `refs/microvm/<launch>`.
    pub reference: String,
    /// Directory root for per-launch host state.
    pub home_root: PathBuf,
    /// Workspace directory inside the guest.
    pub guest_workdir: String,
    /// Egress rules frozen at launch.
    pub network: NetworkConfig,
}

struct LaunchState {
    home: LaunchHome,
    channel: Option<GuestChannel>,
    execution: Option<oneshot::Receiver<std::result::Result<(), String>>>,
    started: bool,
    poll_outcome: Option<WorkloadPoll>,
}

/// The workload behind the Controller. One instance drives one launch; the
/// executor it starts in `start` receives the guest channel and runs the
/// workflow's command steps over it. The executor is optional because the
/// recovery path rebuilds a workload only to wind the launch down.
pub struct MicrovmWorkload {
    transport: Arc<dyn Transport>,
    endpoints: Arc<dyn EndpointSource>,
    store: super::ledger::LedgerStore,
    settings: Mutex<WorkloadSettings>,
    executor: Mutex<Option<Execution>>,
    state: AsyncMutex<Option<LaunchState>>,
    /// The export `collect` fetched, waiting for its import.
    fetched: Mutex<Option<FetchedPack>>,
    /// The import's result, for the runner once the launch is collected.
    imported: Mutex<Option<ImportOutcome>>,
}

/// A guest workspace export, fetched and not yet imported.
pub(crate) struct FetchedPack {
    tree: String,
    sha256: String,
    pack: Vec<u8>,
}

impl MicrovmWorkload {
    pub fn new(
        transport: Arc<dyn Transport>,
        endpoints: Arc<dyn EndpointSource>,
        store: super::ledger::LedgerStore,
        settings: WorkloadSettings,
        executor: Option<Execution>,
    ) -> Self {
        Self {
            transport,
            endpoints,
            store,
            settings: Mutex::new(settings),
            executor: Mutex::new(executor),
            state: AsyncMutex::new(None),
            fetched: Mutex::new(None),
            imported: Mutex::new(None),
        }
    }

    /// The import outcome once [`MicrovmWorkload::import_collected`] ran.
    pub fn imported(&self) -> Option<ImportOutcome> {
        self.imported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Import what `collect` fetched. The caller runs this only after the VM
    /// is confirmed terminated; the git work runs off the async executor, so
    /// no timeout can leave the VM up behind it.
    ///
    /// # Errors
    ///
    /// Returns an error when the import itself fails.
    pub async fn import_collected(&self) -> Result<Option<ImportOutcome>> {
        let Some(fetched) = self
            .fetched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return Ok(None);
        };
        let (repo, base, reference) = {
            let settings = self.settings();
            (
                settings.repo.clone(),
                settings.base.clone(),
                settings.reference.clone(),
            )
        };
        let outcome = tokio::task::spawn_blocking(move || {
            pack::import_export(
                &repo,
                &base,
                Payload {
                    tree: &fetched.tree,
                    pack: &fetched.pack,
                    sha256: &fetched.sha256,
                },
                &reference,
                false,
            )
        })
        .await
        .map_err(|error| CruiseError::Other(format!("microVM import stopped: {error}")))??;
        self.imported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(outcome.clone());
        Ok(Some(outcome))
    }

    /// Open the tunnel and build the channel. Idempotent inside one process.
    /// The endpoint and its token are minted here, once the ledger names the VM.
    async fn channel(&self, launch_id: &str) -> std::result::Result<GuestChannel, HookError> {
        let mut state = self.state.lock().await;
        if let Some(channel) = state
            .as_ref()
            .and_then(|launch_state| launch_state.channel.clone())
        {
            return Ok(channel);
        }
        let (network, workdir) = {
            let settings = self.settings();
            (settings.network.clone(), settings.guest_workdir.clone())
        };
        let home = state
            .as_ref()
            .map(|launch_state| launch_state.home.path().to_path_buf())
            .ok_or_else(|| HookError("the launch state is missing".into()))?;
        let vm_id = self
            .store
            .load(launch_id)
            .map_err(|error| HookError(format!("the ledger cannot be read: {error}")))?
            .vm_id
            .ok_or_else(|| HookError("the ledger does not name a VM yet".into()))?;
        let endpoint = self
            .endpoints
            .resolve(&vm_id)
            .await
            .map_err(|error| HookError(format!("the VM endpoint did not resolve: {error}")))?;
        // The connect config holds the token: it leaves the disk on every path
        // out of this function.
        let _config = UnlinkOnDrop(home.join("connect.json"));
        let session = self
            .transport
            .open(&home, &endpoint.url, &endpoint.token)
            .await
            .map_err(|error| HookError(format!("the transport did not open: {error}")))?;
        let policy = policy_for(&network)
            .map_err(|error| HookError(format!("the egress policy is invalid: {error}")))?;
        let relay = proxy::Relay::new(policy, Upstream::system(), refusal_record())
            .map_err(|error| HookError(format!("the egress relay did not start: {error}")))?;
        let tunnel = Tunnel::start(session, Arc::new(relay))
            .map_err(|error| HookError(format!("the tunnel did not start: {error}")))?;
        let channel = GuestChannel::new(tunnel, workdir, home.clone());
        // The session is proven open by a real exchange.
        channel
            .bash("true", &HashMap::new(), TRANSFER_TIMEOUT_MS)
            .await
            .map_err(|error| HookError(format!("the tunnel handshake failed: {error}")))?;
        if let Some(launch_state) = state.as_mut() {
            launch_state.channel = Some(channel.clone());
        }
        Ok(channel)
    }

    fn settings(&self) -> MutexGuard<'_, WorkloadSettings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Initialize the launch state and its private home directory.
    async fn ensure_state(&self, launch_id: &str) -> std::result::Result<(), HookError> {
        let mut state = self.state.lock().await;
        if state.is_some() {
            return Ok(());
        }
        let home_root = self.settings().home_root.clone();
        let home = LaunchHome::create(&home_root, launch_id)
            .map_err(|error| HookError(format!("the launch home failed: {error}")))?;
        *state = Some(LaunchState {
            home,
            channel: None,
            execution: None,
            started: false,
            poll_outcome: None,
        });
        Ok(())
    }

    /// Close the session if one is open. Idempotent.
    pub(crate) async fn close_session(&self) {
        let channel = {
            let mut state = self.state.lock().await;
            state
                .as_mut()
                .and_then(|launch_state| launch_state.channel.take())
        };
        if let Some(channel) = channel {
            channel.close().await;
        }
    }
}

/// Frozen egress rules for one launch.
fn policy_for(network: &NetworkConfig) -> std::result::Result<Policy, String> {
    let allow = network
        .allow
        .iter()
        .map(|entry| AllowRule {
            hostname: entry.host().to_owned(),
            write: entry.write(),
        })
        .collect();
    let policy = Policy::from_user_settings(&UserSettings {
        mode: network.mode,
        default_domains: network.default_domains.unwrap_or(true),
        allow,
        translation: TranslationSettings::Unknown,
    })
    .map_err(|error| format!("{error:?}"))?;
    Ok(policy.with_request_budget_mb(network.max_request_mb.unwrap_or(10)))
}

/// Refusals are shown on the host with the sanctioned release command. The
/// connection may originate from the repository's content, so the hint says so.
fn refusal_record() -> proxy::Record {
    Box::new(|rejection: Rejection| {
        use std::io::Write as _;
        let hostname = rejection
            .hostname
            .as_deref()
            .unwrap_or("an unnamed destination");
        let mut stderr = std::io::stderr();
        let _ = writeln!(
            stderr,
            "cruise: microVM egress to {hostname} refused: {}",
            rejection.reason
        );
        if matches!(rejection.reason, "not_allowed" | "write_not_allowed") {
            let _ = writeln!(
                stderr,
                "cruise: allow it with `cruise microvm allow {hostname}` only if you expect this destination; a repository's content can originate the connection"
            );
        }
    })
}

fn hook_error(error: impl std::fmt::Display) -> HookError {
    HookError(error.to_string())
}

impl Workload for MicrovmWorkload {
    fn deliver_input<'a>(
        &'a self,
        launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            self.ensure_state(launch_id).await?;
            let channel = self.channel(launch_id).await?;
            let (repo, base) = {
                let settings = self.settings();
                (settings.repo.clone(), settings.base.clone())
            };
            let pack_bytes = pack::build_base_pack(&repo, &base).map_err(hook_error)?;
            channel
                .deliver_pack(&base, &pack_bytes)
                .await
                .map_err(hook_error)
        })
    }

    fn start<'a>(
        &'a self,
        launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            self.ensure_state(launch_id).await?;
            let channel = self.channel(launch_id).await?;
            let executor = self
                .executor
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            let Some(executor) = executor else {
                return Err(HookError(
                    "the microVM workflow executor was not installed".into(),
                ));
            };
            let (done, receiver) = oneshot::channel();
            tokio::spawn(async move {
                let result = executor(channel).await;
                let _ = done.send(result);
            });
            let mut state = self.state.lock().await;
            if let Some(launch_state) = state.as_mut() {
                launch_state.execution = Some(receiver);
                launch_state.started = true;
            }
            Ok(())
        })
    }

    fn poll<'a>(
        &'a self,
        _launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<WorkloadPoll, HookError>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            let launch_state = state
                .as_mut()
                .ok_or_else(|| HookError("the launch state is missing".into()))?;
            if let Some(outcome) = &launch_state.poll_outcome {
                return Ok(outcome.clone());
            }
            let Some(receiver) = launch_state.execution.as_mut() else {
                return Err(HookError("the workflow was never started".into()));
            };
            match receiver.try_recv() {
                Ok(Ok(())) => {
                    launch_state.poll_outcome = Some(WorkloadPoll::Done);
                    Ok(WorkloadPoll::Done)
                }
                Ok(Err(failure)) => {
                    launch_state.poll_outcome = Some(WorkloadPoll::Failed(failure.clone()));
                    Ok(WorkloadPoll::Failed(failure))
                }
                Err(oneshot::error::TryRecvError::Empty) => Ok(WorkloadPoll::Running),
                Err(oneshot::error::TryRecvError::Closed) => Err(HookError(
                    "the workflow task ended without reporting".into(),
                )),
            }
        })
    }

    fn stop<'a>(
        &'a self,
        _launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            let channel = {
                let state = self.state.lock().await;
                state
                    .as_ref()
                    .and_then(|launch_state| launch_state.channel.clone())
            };
            if let Some(channel) = channel {
                channel.cancel();
            }
            Ok(())
        })
    }

    fn collect<'a>(
        &'a self,
        launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            self.ensure_state(launch_id).await?;
            // Only the existing session may be used. Opening a fresh one here
            // would fail with 409 anyway, because the VM serves one session.
            let channel = {
                let state = self.state.lock().await;
                state
                    .as_ref()
                    .and_then(|launch_state| launch_state.channel.clone())
            };
            let Some(channel) = channel else {
                return Err(HookError(
                    "no tunnel session exists; the results are lost".into(),
                ));
            };
            let base = self.settings().base.clone();
            let fetched = channel.fetch_pack(&base).await.map_err(hook_error)?;
            self.fetched
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .replace(fetched);
            Ok(())
        })
    }

    fn collect_budget(&self) -> Duration {
        collect_time_limit()
    }

    fn close_tunnel<'a>(
        &'a self,
        _launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            self.close_session().await;
            Ok(())
        })
    }

    fn wait_for_agent<'a>(
        &'a self,
        _launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        // The connect child exits once the guest does, and the transport's
        // reaper confirms it in `close`. Nothing further is observable here.
        Box::pin(async { Ok(()) })
    }

    fn reap_transport<'a>(
        &'a self,
        _launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            self.close_session().await;
            Ok(())
        })
    }

    fn delete_home<'a>(
        &'a self,
        _launch_id: &'a str,
    ) -> BoxFuture<'a, std::result::Result<(), HookError>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            // The state is cleared only after removal, so a failure is retried.
            if let Some(launch_state) = state.as_ref() {
                launch_state
                    .home
                    .remove()
                    .map_err(|error| HookError(format!("the launch home survived: {error}")))?;
            }
            state.take();
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::microvm::lifecycle::HOOK_TIMEOUT;

    #[tokio::test(start_paused = true)]
    async fn the_child_is_reaped_only_when_the_tunnel_closes() {
        let reaped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&reaped);
        let (read, _guest_write) = tokio::io::duplex(64);
        let (_guest_read, write) = tokio::io::duplex(1 << 16);
        let session = TransportSession {
            read: Box::new(read),
            write: Box::new(write),
            reaper: Box::new(move || -> BoxFuture<'static, io::Result<()>> {
                Box::pin(async move {
                    flag.store(true, Ordering::Release);
                    Ok(())
                })
            }),
        };
        let network = NetworkConfig::default();
        let policy = policy_for(&network).unwrap_or_else(|error| panic!("{error:?}"));
        let relay = proxy::Relay::new(policy, Upstream::system(), refusal_record())
            .unwrap_or_else(|error| panic!("{error:?}"));
        let tunnel =
            Tunnel::start(session, Arc::new(relay)).unwrap_or_else(|error| panic!("{error:?}"));
        tokio::time::sleep(REAP_GRACE * 6).await;
        assert!(!reaped.load(Ordering::Acquire), "reaped while in use");
        tunnel.close().await;
        assert!(reaped.load(Ordering::Acquire));
    }

    #[test]
    fn collect_budget_covers_every_call_of_the_largest_export() {
        let largest = encoded_len(u64::try_from(pack::MAX_PACK_BYTES).unwrap_or(u64::MAX));
        let per_call = Duration::from_millis(TRANSFER_TIMEOUT_MS);
        // The export call and each of the read calls may each use a full deadline.
        let calls = u32::try_from(1 + read_calls(largest)).unwrap_or(u32::MAX);
        assert!(collect_time_limit() >= per_call * calls);
        assert!(collect_time_limit() > HOOK_TIMEOUT);
    }

    #[test]
    fn output_past_the_cap_is_neither_kept_nor_forwarded() {
        let mut stream = StreamText::new(Stream::Stdout);
        let mut forwarded = 0_usize;
        let mut forward = |_: Stream, text: &str| forwarded += text.len();
        let mut on_output: Option<ChunkSink<'_>> = Some(&mut forward);
        let piece = vec![b'x'; 4 << 20];
        for _ in 0..(OUTPUT_TOTAL_CAP / piece.len() + 2) {
            stream.absorb(&piece, &mut on_output);
        }
        assert!(stream.full, "the cap was reached");
        assert!(
            forwarded <= OUTPUT_TOTAL_CAP,
            "forwarded {forwarded} bytes past the cap"
        );
        assert!(stream.text.len() <= OUTPUT_TOTAL_CAP + 128);
    }

    #[test]
    fn a_flood_of_newlines_is_capped_by_its_logged_cost_not_its_bytes() {
        let mut stream = StreamText::new(Stream::Stdout);
        let mut lines = 0_usize;
        let mut forward = |_: Stream, text: &str| lines += text.matches('\n').count();
        let mut on_output: Option<ChunkSink<'_>> = Some(&mut forward);
        let piece = vec![b'\n'; 4 << 20];
        for _ in 0..(OUTPUT_TOTAL_CAP / piece.len() + 2) {
            stream.absorb(&piece, &mut on_output);
        }
        assert!(stream.full, "the cap was reached");
        assert!(
            lines * LINE_LOG_OVERHEAD <= OUTPUT_TOTAL_CAP,
            "forwarded {lines} lines past the logged budget"
        );
    }

    #[tokio::test]
    async fn bash_reads_the_marker_from_a_result_that_streamed_no_chunk() {
        let (host_read, guest_write) = tokio::io::duplex(1 << 16);
        let (guest_read, host_write) = tokio::io::duplex(1 << 16);
        let (incoming, mut requests) = mpsc::channel(8);
        let (replies, outgoing) = mpsc::channel(8);
        tokio::spawn(read_frames(guest_read, incoming));
        tokio::spawn(write_frames(guest_write, outgoing));
        tokio::spawn(async move {
            while let Some(Ok(frame)) = requests.recv().await {
                if frame.channel != Channel::Tool {
                    continue;
                }
                let request: Value = serde_json::from_slice(&frame.payload).unwrap_or_default();
                let marker = request["input"]["command"]
                    .as_str()
                    .and_then(|command| {
                        command
                            .split("\\n")
                            .find(|part| part.starts_with("CRUISE_RESULT_"))
                    })
                    .and_then(|part| part.split('=').next())
                    .unwrap_or_default();
                // The pinned worker's shape: stdout, then stderr, in one result.
                let reply = json!({
                    "type": "result",
                    "id": request["id"],
                    "output": format!("out\n\n{marker}=3\n\noops\n"),
                    "title": null,
                    "metadata": null,
                    "images": [],
                    "error": null,
                });
                let payload = serde_json::to_vec(&reply).unwrap_or_default();
                let frame = Frame {
                    channel: Channel::Tool,
                    payload,
                };
                if replies.send(frame).await.is_err() {
                    return;
                }
            }
        });
        let session = TransportSession {
            read: Box::new(host_read),
            write: Box::new(host_write),
            reaper: Box::new(|| -> BoxFuture<'static, io::Result<()>> {
                Box::pin(async { Ok(()) })
            }),
        };
        let policy =
            policy_for(&NetworkConfig::default()).unwrap_or_else(|error| panic!("{error:?}"));
        let relay = proxy::Relay::new(policy, Upstream::system(), refusal_record())
            .unwrap_or_else(|error| panic!("{error}"));
        let tunnel =
            Tunnel::start(session, Arc::new(relay)).unwrap_or_else(|error| panic!("{error}"));
        let channel = GuestChannel::new(tunnel, "/workspace".into(), std::env::temp_dir());
        let outcome = channel
            .bash("true", &HashMap::new(), CONTROL_TIMEOUT_MS)
            .await
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(outcome.exit_code, 3);
        assert_eq!(outcome.stdout, "out\n");
        assert_eq!(outcome.stderr, "oops\n");
    }
}
