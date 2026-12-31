//! Guest end of the experimental tool boundary. It starts the pinned
//! `jcode server exec-worker`, relays its messages, and holds back every tool
//! result until no process started for a tool is left. It runs no model.
//!
//! It also offers the host's egress relay to guest programs as an HTTP proxy on
//! the loopback address.

use super::streams::Streams;
use super::tunnel::{
    Channel, Frame, MAX_RELAY_FRAME, read_frames, read_line, read_lines, write_frames,
};
use crate::backend::jcode::reap;
use serde::Deserialize;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc};
use tokio::task::spawn_blocking;

const QUEUE: usize = 16;
/// Where common programs look for their proxy. Some know only one spelling.
const PROXY_VARIABLES: [&str; 4] = ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY"];
/// Servers that guest programs start for themselves need no proxy.
const NO_PROXY_VARIABLES: [&str; 2] = ["no_proxy", "NO_PROXY"];
/// Where common programs look for trusted certificates. The proxy signs every
/// certificate they get to see, so its authority is the only one they need.
const CERTIFICATE_VARIABLES: [&str; 6] = [
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    "CARGO_HTTP_CAINFO",
];
/// Rebuilds the system's trust store on Debian and Alpine from its own
/// certificates and the ones an administrator added.
const TRUST_STORE_TOOL: &str = "update-ca-certificates";
const ADDED_CERTIFICATE: &str = "/usr/local/share/ca-certificates/cruise-egress.crt";

#[derive(clap::Args, Debug)]
pub struct GuestArgs {
    /// Pinned jcode executable inside the guest.
    #[arg(long)]
    jcode: PathBuf,
    /// Workspace directory inside the guest.
    #[arg(long)]
    workdir: PathBuf,
    /// Unix socket for the host's egress relay: one JSON request and one JSON
    /// reply per line.
    #[arg(long)]
    relay_socket: Option<PathBuf>,
}

/// Serve the bridge on stdin and stdout until it disconnects. Returns the exit
/// code, which is 0 only when every process is confirmed stopped.
pub(crate) fn run(args: &GuestArgs) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            let result = runtime.block_on(serve(args));
            // A read of the real stdin cannot be cancelled, so do not wait for it.
            runtime.shutdown_background();
            result
        });
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cruise: microVM guest agent failed: {error}");
            1
        }
    }
}

async fn serve(args: &GuestArgs) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    adopt_orphans()?;
    let (to_host, outgoing) = mpsc::channel(QUEUE);
    let (incoming, mut from_host) = mpsc::channel(1);
    tokio::spawn(read_frames(tokio::io::stdin(), incoming));
    let certificate = match from_host.recv().await.transpose()? {
        Some(Frame {
            channel: Channel::Authority,
            payload,
        }) => payload,
        Some(_) => return Err(io::Error::other("the bridge sent no certificate")),
        None => return Ok(()),
    };
    let streams = Streams::new(to_host.clone());
    let proxy = Proxy::start(&certificate, streams.clone()).await?;
    let mut worker = start_worker(args, &proxy)?;
    let pid = worker
        .id()
        .ok_or_else(|| io::Error::other("the jcode worker already exited"))?;
    let result = exchange(
        args,
        &mut worker,
        pid,
        from_host,
        to_host,
        outgoing,
        streams,
    )
    .await;
    // Whatever ended the exchange, leave nothing running.
    let stopped = stop_work(pid, false).await;
    result.and(stopped)
}

/// Make this process the parent of every orphaned descendant. A command that
/// detaches from its shell and its session then still counts as its work.
#[cfg(target_os = "linux")]
fn adopt_orphans() -> io::Result<()> {
    // SAFETY: this option takes one integer argument.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// What a guest program needs to use the proxy.
struct Proxy {
    url: String,
    directory: PathBuf,
}

impl Proxy {
    async fn start(certificate: &[u8], streams: Streams) -> io::Result<Self> {
        // A guest address outside loopback could offer the proxy to others.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let name = format!("cruise-egress-{}", uuid::Uuid::new_v4().simple());
        let proxy = Self {
            url: format!("http://{}", listener.local_addr()?),
            directory: std::env::temp_dir().join(name),
        };
        std::fs::create_dir(&proxy.directory)?;
        std::fs::write(proxy.certificate(), certificate)?;
        extend_trust_store(certificate).await.map_err(|error| {
            io::Error::other(format!(
                "could not extend the system's trust store: {error}"
            ))
        })?;
        tokio::spawn(streams.listen(listener));
        Ok(proxy)
    }

    fn certificate(&self) -> PathBuf {
        self.directory.join("ca.pem")
    }

    fn environment(&self) -> impl Iterator<Item = (&'static str, OsString)> {
        let certificate = self.certificate();
        PROXY_VARIABLES
            .map(|name| (name, self.url.clone().into()))
            .into_iter()
            .chain(NO_PROXY_VARIABLES.map(|name| (name, "localhost,127.0.0.1,::1".into())))
            .chain(CERTIFICATE_VARIABLES.map(|name| (name, certificate.clone().into())))
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

/// Let programs that ignore the variables above trust the proxy too. Only root
/// can do that, and a guest without the tool has no store to extend.
async fn extend_trust_store(certificate: &[u8]) -> io::Result<()> {
    let installed = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| directory.join(TRUST_STORE_TOOL).is_file())
    });
    // SAFETY: geteuid has no preconditions.
    if !installed || unsafe { libc::geteuid() } != 0 {
        return Ok(());
    }
    std::fs::write(ADDED_CERTIFICATE, certificate)?;
    // This process's own stdin and stdout carry the tunnel.
    let result = Command::new(TRUST_STORE_TOOL)
        .stdin(Stdio::null())
        .output()
        .await?;
    if result.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "{TRUST_STORE_TOOL}: {}: {}",
        result.status,
        String::from_utf8_lossy(&result.stderr)
    )))
}

fn start_worker(args: &GuestArgs, proxy: &Proxy) -> io::Result<Child> {
    Command::new(&args.jcode)
        .args(["--no-update", "--no-selfdev", "server", "exec-worker"])
        .arg("--workdir")
        .arg(&args.workdir)
        .current_dir(&args.workdir)
        .envs(proxy.environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| io::Error::other(format!("could not start the jcode worker: {error}")))
}

/// Kill everything the worker started, and with `spare_worker` unset the worker
/// too. An error means that something may still run.
async fn stop_work(worker: u32, spare_worker: bool) -> io::Result<()> {
    spawn_blocking(move || {
        let stopped = reap::stop_descendants(worker, spare_worker);
        #[cfg(target_os = "linux")]
        reap_orphans(worker);
        stopped
    })
    .await
    .map_err(io::Error::other)?
    .map_err(io::Error::other)
}

/// Collect dead orphans, which have no other parent. The worker is left to the
/// runtime that started it.
#[cfg(target_os = "linux")]
fn reap_orphans(worker: u32) {
    loop {
        // SAFETY: a zeroed siginfo_t is a valid output buffer for waitid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        // SAFETY: waitid only writes the buffer above.
        if unsafe { libc::waitid(libc::P_ALL, 0, &raw mut info, options) } != 0 {
            return;
        }
        // SAFETY: waitid filled the buffer, or left the zeroed pid.
        let pid = unsafe { info.si_pid() };
        if pid == 0 || u32::try_from(pid) == Ok(worker) {
            return;
        }
        // SAFETY: this is an exited child of this process.
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
    }
}

/// The fields that decide what a message means here. The bridge validates it.
#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type")]
    kind: String,
    id: u64,
}

async fn exchange(
    args: &GuestArgs,
    worker: &mut Child,
    pid: u32,
    mut from_host: mpsc::Receiver<io::Result<Frame>>,
    to_host: mpsc::Sender<Frame>,
    outgoing: mpsc::Receiver<Frame>,
    streams: Streams,
) -> io::Result<()> {
    let (Some(mut worker_stdin), Some(worker_stdout)) = (worker.stdin.take(), worker.stdout.take())
    else {
        return Err(io::Error::other("the jcode worker has no stdio"));
    };
    let mut writer = tokio::spawn(write_frames(tokio::io::stdout(), outgoing));

    let (to_worker, mut requests) = mpsc::channel::<Vec<u8>>(QUEUE);
    tokio::spawn(async move {
        while let Some(mut line) = requests.recv().await {
            line.push(b'\n');
            // A dead worker also closes its output, which ends the exchange.
            if worker_stdin.write_all(&line).await.is_err() {
                return;
            }
        }
    });
    let (replies, mut from_worker) = mpsc::channel(1);
    tokio::spawn(read_lines(BufReader::new(worker_stdout), replies));
    let relay = args
        .relay_socket
        .as_deref()
        .map(|path| start_relay(path, to_host.clone()))
        .transpose()?;

    // Requests the worker may still be working on.
    let mut open = HashSet::new();
    // The worker drops a cancelled call, but cannot stop processes the command
    // detached. Its result never comes, so nothing else would stop them.
    let mut dirty = false;
    // Results that wait until all of that work is over. Calls of one batch run
    // side by side, and their processes cannot be told apart.
    let mut results = Vec::new();
    loop {
        tokio::select! {
            frame = from_host.recv() => match frame.transpose()? {
                Some(Frame { channel: Channel::Tool, payload }) => {
                    let head: Head = serde_json::from_slice(&payload)
                        .map_err(|_| io::Error::other("the bridge sent an invalid message"))?;
                    if head.kind == "cancel" {
                        // The worker drops a cancelled call without a reply.
                        dirty |= open.remove(&head.id);
                    } else {
                        open.insert(head.id);
                    }
                    to_worker
                        .send(payload)
                        .await
                        .map_err(|_| io::Error::other("the jcode worker stopped"))?;
                }
                Some(Frame { channel: Channel::Relay, payload }) => {
                    if let Some(relay) = &relay {
                        relay
                            .send(payload)
                            .await
                            .map_err(|_| io::Error::other("the relay socket stopped"))?;
                    }
                }
                Some(Frame { channel: Channel::Proxy, payload }) => {
                    streams.receive_from_host(&payload)?;
                }
                Some(Frame { channel: Channel::Authority, .. }) => {
                    return Err(io::Error::other("the bridge sent a second certificate"));
                }
                None => {
                    writer.abort();
                    return Ok(());
                }
            },
            line = from_worker.recv() => {
                let line = line
                    .transpose()?
                    .ok_or_else(|| io::Error::other("the jcode worker stopped"))?;
                let known = serde_json::from_slice::<Head>(&line).ok().filter(|head| {
                    matches!(head.kind.as_str(), "result" | "env_info") && open.remove(&head.id)
                });
                if known.is_some_and(|head| head.kind == "result") {
                    results.push(line);
                } else {
                    // The bridge refuses whatever does not belong here.
                    send(&to_host, line).await?;
                }
            }
            result = &mut writer => {
                result.map_err(io::Error::other)??;
                return Err(io::Error::other("the bridge connection was lost"));
            }
        }
        if open.is_empty() && (dirty || !results.is_empty()) {
            dirty = false;
            stop_work(pid, true).await?;
            for line in results.drain(..) {
                send(&to_host, line).await?;
            }
        }
    }
}

async fn send(to_host: &mpsc::Sender<Frame>, payload: Vec<u8>) -> io::Result<()> {
    to_host
        .send(Frame {
            channel: Channel::Tool,
            payload,
        })
        .await
        .map_err(|_| io::Error::other("the bridge connection was lost"))
}

/// Offer the relay channel to guest programs. Returns where its replies go.
fn start_relay(path: &Path, to_host: mpsc::Sender<Frame>) -> io::Result<mpsc::Sender<Vec<u8>>> {
    let listener = UnixListener::bind(path)?;
    let (replies, chunks) = mpsc::channel(QUEUE);
    let chunks = Arc::new(Mutex::new(chunks));
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(serve_relay_client(client, to_host.clone(), chunks.clone()));
        }
    });
    Ok(replies)
}

async fn serve_relay_client(
    client: UnixStream,
    to_host: mpsc::Sender<Frame>,
    replies: Arc<Mutex<mpsc::Receiver<Vec<u8>>>>,
) {
    let (input, mut output) = client.into_split();
    let mut input = BufReader::new(input);
    // The relay counts the newline and stops for everyone on a longer request.
    while let Ok(Some(mut request)) = read_line(&mut input, super::relay::MAX_FRAME - 1).await {
        request.push(b'\n');
        // The relay answers in order, so one exchange at a time. Its reply is
        // read to the end before anything is written to a client that may stall.
        let mut replies = replies.lock().await;
        for chunk in request.chunks(MAX_RELAY_FRAME) {
            let frame = Frame {
                channel: Channel::Relay,
                payload: chunk.to_vec(),
            };
            if to_host.send(frame).await.is_err() {
                return;
            }
        }
        let mut reply = Vec::new();
        while !reply.ends_with(b"\n") {
            let Some(chunk) = replies.recv().await else {
                return;
            };
            reply.extend(chunk);
        }
        drop(replies);
        if output.write_all(&reply).await.is_err() {
            return;
        }
    }
}
