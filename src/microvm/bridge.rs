//! Host end of the experimental tool boundary, run by jcode as its execution
//! worker. It forwards workspace tool calls to the guest agent and never runs,
//! repeats or redirects one itself.
//!
//! It either starts the guest command that reaches the agent and relays the
//! guest's network traffic too, or attaches to a launch whose driver already
//! owns the tunnel (`attach`). An attached bridge carries tool messages only.

#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;

use super::egress::{GO_CHECKSUM_DB, Rejection};
use super::messages::{Reply, Request, WORKSPACE_TOOLS, refusal, strip_controls};
use super::proxy::{self, GO_CHECKSUM_DB_HELP};
use super::records::{Recorder, State};
use super::relay;
use super::streams::Streams;
use super::tunnel::{Channel, Frame, HEARTBEAT_INTERVAL, read_frames, read_lines, write_frames};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::time::{Instant, interval, sleep_until, timeout};

/// Longer than any Bash call plus the check that its processes stopped. The
/// pinned jcode gives up on a call after the same time.
const CALL_DEADLINE: Duration = Duration::from_secs(630);
/// The pinned jcode gives up on a probe after 15 seconds.
const PROBE_DEADLINE: Duration = Duration::from_secs(10);
/// Time for the guest command to end once its input is closed. The guest agent
/// uses it to stop its processes.
const EXIT_GRACE: Duration = Duration::from_secs(10);
const WRITE_DEADLINE: Duration = Duration::from_secs(60);
/// Streamed output of one call.
const MAX_STREAMED: usize = 64 * 1024 * 1024;
/// Guest diagnostics shown on the host.
const MAX_DIAGNOSTICS: u64 = 64 * 1024;
/// Refused proxy requests shown on the host. A guest can cause any number.
const MAX_SHOWN_REFUSALS: usize = 1000;
/// The guest command is a JSON array of strings. Nothing larger is read.
const MAX_COMMAND_FILE: u64 = 64 * 1024;
const COMMAND_FILE_REFUSED: &str =
    "the guest command file must be a regular file owned by this user with mode 0600";
const QUEUE: usize = 16;

#[derive(clap::Args, Debug)]
pub struct BridgeArgs {
    /// Workspace directory inside the guest.
    #[arg(long)]
    workdir: String,
    #[command(flatten)]
    relay: relay::Args,
    /// JSON object `{"argv": [...], "env": {...}}` naming the host command whose
    /// stdin and stdout reach the guest agent. Secrets belong in `env` only:
    /// `argv` is visible to other local users in the process table. The bridge
    /// only reads the file: the launcher owns it and removes it when the attempt
    /// ends, so every launch of the same worker command can read it again.
    #[arg(long, required_unless_present = "attach")]
    command_file: Option<PathBuf>,
    /// Socket of the launch driver whose tunnel this bridge uses instead of a
    /// guest command. The driver's own egress rules apply.
    #[arg(
        long,
        conflicts_with_all = [
            "command_file", "mode", "no_default_domains", "allow", "allow_write",
            "nat64_prefix", "no_network_specific_translation",
        ],
    )]
    attach: Option<PathBuf>,
}

/// The guest command as the launcher writes it. Its `env` reaches the transport
/// child; its `argv` must hold no secret.
#[derive(serde::Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct GuestCommand {
    argv: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

/// Serve jcode on stdin and stdout until it disconnects. Returns the exit code.
pub(crate) fn run(args: BridgeArgs) -> i32 {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("cruise: microVM bridge could not start: {error}");
            return 1;
        }
    };
    let result = runtime.block_on(serve(args, proxy::Upstream::system(), show_refusals()));
    // A read of the real stdin cannot be cancelled, so do not wait for it.
    runtime.shutdown_background();
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cruise: microVM bridge failed: {error}");
            1
        }
    }
}

async fn serve(
    args: BridgeArgs,
    upstream: proxy::Upstream,
    record: proxy::Record,
) -> io::Result<()> {
    if let Some(socket) = &args.attach {
        return serve_attached(socket, args.workdir).await;
    }
    let command_file = args
        .command_file
        .as_deref()
        .ok_or_else(|| io::Error::other("the guest command file is missing"))?;
    let command = take_guest_command(command_file)?;
    let records = Recorder::from_env()?;
    let proxy = proxy::Relay::new(args.relay.policy()?, upstream, record)?;
    let mut guest = start_guest(&command)?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (guest.stdin.take(), guest.stdout.take(), guest.stderr.take())
    else {
        return Err(io::Error::other("the guest command has no stdio"));
    };
    let diagnostics = tokio::spawn(show_diagnostics(stderr));

    let (to_guest, outgoing) = mpsc::channel(QUEUE);
    let writer = tokio::spawn(write_frames(stdin, outgoing));
    // The guest agent starts its worker with this certificate. The queue is
    // still empty, so this does not wait for the guest.
    let certificate = Frame {
        channel: Channel::Authority,
        payload: proxy.ca_certificate_pem().into(),
    };
    let _ = to_guest.send(certificate).await;
    let heartbeat = tokio::spawn(send_heartbeats(to_guest.clone()));
    let (incoming, from_guest) = mpsc::channel(1);
    let reader = tokio::spawn(read_frames(stdout, incoming));

    let result = Bridge {
        workdir: args.workdir,
        records,
        pending: HashMap::new(),
        cancelled: HashSet::new(),
        relay: Some((Streams::new(to_guest.clone()), Arc::new(proxy))),
        to_guest,
    }
    .exchange(from_guest)
    .await;

    // Closing both pipes tells the guest agent to stop its work and exit.
    heartbeat.abort();
    writer.abort();
    reader.abort();
    let stopped = stop_guest(&mut guest).await;
    // What is left in the pipe is dropped here, as before.
    let _ = timeout(EXIT_GRACE, diagnostics).await;
    result?;
    if stopped?.success() {
        Ok(())
    } else {
        Err(io::Error::other(
            "the guest agent did not confirm that its processes stopped",
        ))
    }
}

/// Serve jcode over the tunnel of a launch that is already running. Leaving
/// tells the driver to cancel whatever is still open.
async fn serve_attached(socket: &Path, workdir: String) -> io::Result<()> {
    let records = Recorder::from_env()?;
    let (read, write) = UnixStream::connect(socket).await?.into_split();
    let (to_guest, outgoing) = mpsc::channel(QUEUE);
    tokio::spawn(write_frames(write, outgoing));
    let (incoming, from_guest) = mpsc::channel(1);
    tokio::spawn(read_frames(read, incoming));
    Bridge {
        workdir,
        records,
        pending: HashMap::new(),
        cancelled: HashSet::new(),
        relay: None,
        to_guest,
    }
    .exchange(from_guest)
    .await
}

/// Reads the guest command. Only this user may own the file, and no error
/// repeats its contents.
fn take_guest_command(path: &Path) -> io::Result<GuestCommand> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| io::Error::other(COMMAND_FILE_REFUSED))?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let owner = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o777 != 0o600 {
        return Err(io::Error::other(COMMAND_FILE_REFUSED));
    }
    let mut text = Vec::new();
    (&mut file)
        .take(MAX_COMMAND_FILE + 1)
        .read_to_end(&mut text)?;
    drop(file);
    if text.len() as u64 > MAX_COMMAND_FILE {
        return Err(io::Error::other("the guest command file is too large"));
    }
    let command: GuestCommand = serde_json::from_slice(&text)
        .map_err(|_| io::Error::other("the guest command file is not a valid command object"))?;
    if command.argv.is_empty() {
        return Err(io::Error::other("the guest command file names no program"));
    }
    Ok(command)
}

/// The host's liveness signal. The guest agent stops its work when it misses
/// too many of these, so a vanished host cannot leave processes running.
async fn send_heartbeats(to_guest: mpsc::Sender<Frame>) {
    let mut ticks = interval(HEARTBEAT_INTERVAL);
    loop {
        ticks.tick().await;
        let beat = Frame {
            channel: Channel::Heartbeat,
            payload: Vec::new(),
        };
        if to_guest.send(beat).await.is_err() {
            return;
        }
    }
}

/// The command crosses the boundary, so it gets none of the host's environment,
/// only the file's `env`.
fn start_guest(command: &GuestCommand) -> io::Result<Child> {
    let (program, arguments) = command
        .argv
        .split_first()
        .ok_or_else(|| io::Error::other("missing guest command"))?;
    Command::new(program)
        .args(arguments)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(&command.env)
        .current_dir("/")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| io::Error::other(format!("could not start the guest command: {error}")))
}

async fn stop_guest(guest: &mut Child) -> io::Result<ExitStatus> {
    if let Ok(status) = timeout(EXIT_GRACE, guest.wait()).await {
        return status;
    }
    if let Some(group) = guest.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: the unreaped child still owns this process group ID.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
    guest.wait().await
}

/// Guest text must not control the host's terminal.
async fn show_diagnostics(mut stderr: impl AsyncRead + Unpin) {
    let mut text = Vec::new();
    let mut bounded = (&mut stderr).take(MAX_DIAGNOSTICS);
    if bounded.read_to_end(&mut text).await.is_ok() && !text.is_empty() {
        let text = String::from_utf8_lossy(&text);
        // Diagnostics are best effort: jcode may not keep this stderr open, and
        // a failed write must not end the bridge and the turn with it.
        let _ = writeln!(
            io::stderr(),
            "cruise: guest: {}",
            strip_controls(&text).trim_end()
        );
    }
    // Keep the pipe open and empty, or the guest side could block or fail.
    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
}

/// Reasons are fixed texts and hostnames are checked, so both are safe to show.
fn show_refusals() -> proxy::Record {
    let shown = AtomicUsize::new(0);
    Box::new(move |Rejection { reason, hostname }| {
        if shown.fetch_add(1, Ordering::Relaxed) < MAX_SHOWN_REFUSALS {
            let hostname = hostname.as_deref().unwrap_or("an unnamed destination");
            let mut stderr = io::stderr();
            let _ = writeln!(
                stderr,
                "cruise: microVM egress to {hostname} refused: {reason}"
            );
            if reason == GO_CHECKSUM_DB {
                let _ = write!(stderr, "{GO_CHECKSUM_DB_HELP}");
            }
        }
    })
}

struct Pending {
    deadline: Instant,
    /// `None` for an environment probe.
    tool_call_id: Option<String>,
    streamed: usize,
}

struct Bridge {
    workdir: String,
    records: Recorder,
    pending: HashMap<u64, Pending>,
    /// A reply can already be on its way when its call is cancelled.
    cancelled: HashSet<u64>,
    to_guest: mpsc::Sender<Frame>,
    /// The guest's network traffic. `None` when the launch's driver relays it.
    relay: Option<(Streams, Arc<proxy::Relay>)>,
}

impl Bridge {
    /// Relay messages until jcode closes its side. Every other ending is an
    /// error, which jcode sees as a lost connection.
    async fn exchange(
        mut self,
        mut from_guest: mpsc::Receiver<io::Result<Frame>>,
    ) -> io::Result<()> {
        let (requests, mut from_jcode) = mpsc::channel(1);
        tokio::spawn(read_lines(
            tokio::io::BufReader::new(tokio::io::stdin()),
            requests,
        ));
        // jcode ends a turn with SIGTERM to its process group, which includes
        // this bridge. That is a normal close: the guest must still stop its work.
        let mut terminated = signal(SignalKind::terminate())?;
        loop {
            let deadline = self.pending.values().map(|pending| pending.deadline).min();
            let expired = async {
                match deadline {
                    Some(deadline) => sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                request = from_jcode.recv() => match request {
                    Some(line) => self.on_request(&line?).await?,
                    None => return Ok(()),
                },
                frame = from_guest.recv() => match frame.transpose()? {
                    Some(Frame { channel: Channel::Tool, payload }) => {
                        self.on_reply(&payload).await?;
                    }
                    Some(Frame { channel: Channel::Proxy, payload }) => {
                        let (streams, proxy) = self
                            .relay
                            .as_ref()
                            .ok_or_else(|| io::Error::other("the driver sent network traffic"))?;
                        streams.receive_from_guest(&payload, proxy)?;
                    }
                    Some(Frame { channel: Channel::Authority, .. }) => {
                        return Err(io::Error::other("the guest sent a certificate"));
                    }
                    Some(Frame { channel: Channel::Heartbeat, .. }) => {
                        return Err(io::Error::other("the guest sent a heartbeat"));
                    }
                    None => return Err(io::Error::other("the guest connection was lost")),
                },
                () = expired => {
                    return Err(io::Error::other("the guest did not reply in time"));
                }
                _ = terminated.recv() => return Ok(()),
            }
        }
    }

    async fn on_request(&mut self, line: &[u8]) -> io::Result<()> {
        let raw: Value = serde_json::from_slice(line)
            .map_err(|_| io::Error::other("jcode sent an invalid message"))?;
        let id = raw["id"]
            .as_u64()
            .ok_or_else(|| io::Error::other("jcode sent a message without an ID"))?;
        let confined = serde_json::from_value::<Request>(raw.clone())
            .map_err(|_| "this message is not supported in the microVM")
            .and_then(|mut request| request.confine(&self.workdir).map(|()| request));
        let request = match confined {
            Ok(request) => request,
            Err(reason) => {
                let workspace_tool = raw["name"]
                    .as_str()
                    .is_some_and(|name| WORKSPACE_TOOLS.contains(&name));
                if workspace_tool && let Some(call) = raw["tool_call_id"].as_str() {
                    self.records.record(call, State::Refused)?;
                }
                return answer(&refusal(&raw, id, reason)).await;
            }
        };
        let (deadline, tool_call_id) = match &request {
            Request::Cancel { .. } => {
                // Its record stays open: nothing confirms that its work ended.
                if self.pending.remove(&id).is_none() {
                    return Ok(());
                }
                self.cancelled.insert(id);
                return self.forward(&request).await;
            }
            Request::Call { tool_call_id, .. } => (CALL_DEADLINE, Some(tool_call_id.clone())),
            Request::ProbeEnv { .. } => (PROBE_DEADLINE, None),
        };
        if self.pending.contains_key(&id) || self.cancelled.contains(&id) {
            return Err(io::Error::other("jcode reused a message ID"));
        }
        if let Some(call) = &tool_call_id {
            self.records.record(call, State::Forwarded)?;
        }
        self.pending.insert(
            id,
            Pending {
                deadline: Instant::now() + deadline,
                tool_call_id,
                streamed: 0,
            },
        );
        self.forward(&request).await
    }

    async fn forward(&self, request: &Request) -> io::Result<()> {
        let frame = Frame {
            channel: Channel::Tool,
            payload: serde_json::to_vec(request)?,
        };
        timeout(WRITE_DEADLINE, self.to_guest.send(frame))
            .await
            .map_err(|_| io::Error::other("the guest stopped reading"))?
            .map_err(|_| io::Error::other("the guest connection was lost"))
    }

    async fn on_reply(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut reply = Reply::parse(payload).map_err(io::Error::other)?;
        let (id, probe, last) = match &reply {
            Reply::OutputChunk { id, .. } => (*id, false, false),
            Reply::Result { id, .. } => (*id, false, true),
            Reply::EnvInfo { id, .. } => (*id, true, true),
        };
        if self.cancelled.contains(&id) {
            if last {
                self.cancelled.remove(&id);
            }
            return Ok(());
        }
        let pending = self
            .pending
            .get_mut(&id)
            .filter(|pending| pending.tool_call_id.is_none() == probe)
            .ok_or_else(|| io::Error::other("the guest answered a call that is not open"))?;
        if let Reply::OutputChunk { data, .. } = &reply {
            pending.streamed += data.len();
            if pending.streamed > MAX_STREAMED {
                return Err(io::Error::other("the guest streamed too much output"));
            }
        }
        reply.sanitize().map_err(io::Error::other)?;
        if last
            && let Some(call) = self
                .pending
                .remove(&id)
                .and_then(|pending| pending.tool_call_id)
        {
            // The guest agent answers only after its processes stopped. Record
            // it first, so the record exists once jcode reports the tool.
            self.records.record(&call, State::Finished)?;
        }
        answer(&reply).await
    }
}

async fn answer(message: &impl serde::Serialize) -> io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    timeout(WRITE_DEADLINE, async {
        let mut stdout = tokio::io::stdout();
        stdout.write_all(&line).await?;
        stdout.flush().await
    })
    .await
    .map_err(|_| io::Error::other("jcode stopped reading"))?
}
