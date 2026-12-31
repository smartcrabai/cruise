//! Host end of the experimental tool boundary, run by jcode as its execution
//! worker. It forwards workspace tool calls to the guest agent and never runs,
//! repeats or redirects one itself.

#[cfg(test)]
#[path = "bridge_tests.rs"]
mod tests;

use super::egress::{Policy, Rejection};
use super::messages::{Reply, Request, WORKSPACE_TOOLS, refusal, strip_controls};
use super::proxy;
use super::records::{Recorder, State};
use super::relay;
use super::streams::Streams;
use super::tunnel::{
    Channel, Frame, MAX_RELAY_FRAME, RelayReader, RelayWriter, read_frames, read_lines,
    write_frames,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::{self, BufReader, BufWriter};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until, timeout};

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
const QUEUE: usize = 16;

#[derive(clap::Args, Debug)]
pub struct BridgeArgs {
    /// Workspace directory inside the guest.
    #[arg(long)]
    workdir: String,
    #[command(flatten)]
    relay: relay::Args,
    /// Host command whose stdin and stdout reach the guest agent.
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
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
    let records = Recorder::from_env()?;
    let proxy = proxy::Relay::new(args.relay.policy()?, upstream, record)?;
    let mut guest = start_guest(&args.command)?;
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
    let (incoming, from_guest) = mpsc::channel(1);
    let reader = tokio::spawn(read_frames(stdout, incoming));

    let result = Bridge {
        workdir: args.workdir,
        records,
        pending: HashMap::new(),
        cancelled: HashSet::new(),
        streams: Streams::new(to_guest.clone()),
        proxy: Arc::new(proxy),
        to_guest,
    }
    .exchange(from_guest)
    .await;

    // Closing both pipes tells the guest agent to stop its work and exit.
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

/// The command crosses the boundary, so it gets none of the host's environment.
fn start_guest(command: &[OsString]) -> io::Result<Child> {
    let (program, arguments) = command
        .split_first()
        .ok_or_else(|| io::Error::other("missing guest command"))?;
    Command::new(program)
        .args(arguments)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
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
        eprintln!("cruise: guest: {}", strip_controls(&text).trim_end());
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
            eprintln!("cruise: microVM egress to {hostname} refused: {reason}");
        }
    })
}

struct Relay {
    requests: mpsc::Sender<Vec<u8>>,
    stopped: oneshot::Receiver<io::Result<()>>,
}

/// The relay blocks on DNS and HTTP, so it runs on its own thread. It shares the
/// policy and the budget of the guest's proxy.
fn start_relay(policy: Arc<Mutex<Policy>>, to_guest: mpsc::Sender<Frame>) -> io::Result<Relay> {
    let (requests, chunks) = mpsc::channel(QUEUE);
    let (finished, stopped) = oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let input = BufReader::new(RelayReader::new(chunks));
        let output = BufWriter::with_capacity(MAX_RELAY_FRAME, RelayWriter(to_guest));
        let _ = finished.send(relay::run(&policy, input, output));
    })?;
    Ok(Relay { requests, stopped })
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
    streams: Streams,
    proxy: Arc<proxy::Relay>,
}

impl Bridge {
    /// Relay messages until jcode closes its side. Every other ending is an
    /// error, which jcode sees as a lost connection.
    async fn exchange(
        mut self,
        mut from_guest: mpsc::Receiver<io::Result<Frame>>,
    ) -> io::Result<()> {
        let mut relay = start_relay(self.proxy.policy(), self.to_guest.clone())?;
        let (requests, mut from_jcode) = mpsc::channel(1);
        tokio::spawn(read_lines(
            tokio::io::BufReader::new(tokio::io::stdin()),
            requests,
        ));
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
                    Some(Frame { channel: Channel::Relay, payload }) => relay
                        .requests
                        .send(payload)
                        .await
                        .map_err(|_| io::Error::other("the egress relay stopped"))?,
                    Some(Frame { channel: Channel::Proxy, payload }) => {
                        self.streams.receive_from_guest(&payload, &self.proxy)?;
                    }
                    Some(Frame { channel: Channel::Authority, .. }) => {
                        return Err(io::Error::other("the guest sent a certificate"));
                    }
                    None => return Err(io::Error::other("the guest connection was lost")),
                },
                ended = &mut relay.stopped => {
                    return Err(match ended {
                        Ok(Err(error)) => error,
                        _ => io::Error::other("the egress relay stopped"),
                    });
                }
                () = expired => {
                    return Err(io::Error::other("the guest did not reply in time"));
                }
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
