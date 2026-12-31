//! Guest end of the experimental tool boundary. It starts the pinned
//! `jcode server exec-worker`, relays its messages, and holds back every tool
//! result until the call's leftover processes are stopped. Tracked detached
//! jobs, which carry the job token, are the one exception: they outlive the
//! call until the driver stops them. It runs no model.
//!
//! It also offers the host's egress relay to guest programs as an HTTP proxy on
//! the loopback address.
//!
//! `namespace` starts this agent as PID 1 in fresh PID, network and mount
//! namespaces. The checks in `verify_isolation` refuse to run otherwise; they
//! catch misconfiguration only.

use super::streams::Streams;
use super::tunnel::{
    Channel, Frame, HEARTBEAT_INTERVAL, MISSED_HEARTBEATS, read_frames, read_lines, write_frames,
};
use crate::backend::jcode::reap;
use serde::Deserialize;
use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::net::Ipv4Addr;
#[cfg(target_os = "linux")]
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpStream};
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
#[cfg(target_os = "linux")]
use std::time::Duration;
use tokio::io::{AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tokio::time::{Instant, sleep_until};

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
/// Files that name a network or a resolver a guest must not have.
#[cfg(target_os = "linux")]
const IPV4_ROUTES: &str = "/proc/net/route";
#[cfg(target_os = "linux")]
const IPV6_ROUTES: &str = "/proc/net/ipv6_route";
#[cfg(target_os = "linux")]
const RESOLVER_FILE: &str = "/etc/resolv.conf";
/// Instance metadata services. Reaching one would expose the VM's role.
#[cfg(target_os = "linux")]
const METADATA_TIMEOUT: Duration = Duration::from_secs(1);
/// Sockets of service managers and container runtimes.
#[cfg(target_os = "linux")]
const SERVICE_SOCKETS: [&str; 8] = [
    "/run/systemd/private",
    "/run/dbus/system_bus_socket",
    "/var/run/dbus/system_bus_socket",
    "/run/docker.sock",
    "/var/run/docker.sock",
    "/run/containerd/containerd.sock",
    "/run/podman/podman.sock",
    "/var/run/crio/crio.sock",
];
/// Programs that schedule or supervise work outside the agent's descendants.
#[cfg(target_os = "linux")]
const SERVICE_PROGRAMS: [&str; 8] = [
    "systemd",
    "crond",
    "cron",
    "atd",
    "dockerd",
    "containerd",
    "podman",
    "crio",
];

#[derive(clap::Args, Debug)]
pub struct GuestArgs {
    /// Pinned jcode executable inside the guest.
    #[arg(long)]
    jcode: PathBuf,
    /// Workspace directory inside the guest.
    #[arg(long)]
    workdir: PathBuf,
    /// Skips the checks that refuse to run with a way out of the guest. Only
    /// the repository's loopback tests pass it. Cruise's launcher never does:
    /// the guest command comes from its own launch, not from the model.
    #[arg(long, hide = true)]
    without_isolation_checks: bool,
}

/// Serve the bridge on stdin and stdout until it disconnects. Returns the exit
/// code, which is 0 only when every process is confirmed stopped.
pub(crate) fn run(args: &GuestArgs) -> i32 {
    // Before anything else runs: the worker and every command inherit this.
    if let Err(error) = super::hardening::harden_agent() {
        eprintln!("cruise: microVM guest agent could not harden itself: {error}");
        return 1;
    }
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
    if args.without_isolation_checks {
        let _ = writeln!(
            io::stderr(),
            "cruise: microVM guest isolation checks are disabled by a test flag"
        );
    } else {
        spawn_blocking(verify_isolation)
            .await
            .map_err(io::Error::other)??;
    }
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
    let result = exchange(&mut worker, pid, from_host, to_host, outgoing, streams).await;
    // Whatever ended the exchange, leave nothing running.
    let stopped = stop_work(pid, false).await;
    result.and(stopped)
}

/// Refuses to run unless nothing outside this VM is reachable from it: this
/// process is the only init, and there is no route, resolver, metadata service
/// or service manager. The firewall outside the VM remains the real control;
/// this only catches a guest that was launched with a way out.
#[cfg(target_os = "linux")]
fn verify_isolation() -> io::Result<()> {
    match isolation_breach()? {
        None => Ok(()),
        Some(reason) => Err(io::Error::other(format!("refusing to run: {reason}"))),
    }
}

#[cfg(not(target_os = "linux"))]
fn verify_isolation() -> io::Result<()> {
    Err(io::Error::other(
        "refusing to run: the guest agent runs only on Linux",
    ))
}

#[cfg(target_os = "linux")]
fn isolation_breach() -> io::Result<Option<&'static str>> {
    if std::process::id() != 1 {
        return Ok(Some("this process is not PID 1 of its PID namespace"));
    }
    if ipv4_route_leaves_loopback(&read_optional(IPV4_ROUTES)?)
        || ipv6_route_leaves_loopback(&read_optional(IPV6_ROUTES)?)
    {
        return Ok(Some("a route leaves the loopback interface"));
    }
    if nameserver_leaves_loopback(&read_optional(RESOLVER_FILE)?) {
        return Ok(Some("a name server outside loopback is configured"));
    }
    if metadata_reachable() {
        return Ok(Some("the instance metadata service is reachable"));
    }
    if service_reachable() {
        return Ok(Some(
            "a service manager, scheduler or container runtime is reachable",
        ));
    }
    Ok(None)
}

/// A missing file has nothing configured. Any other read failure refuses to run.
#[cfg(target_os = "linux")]
fn read_optional(path: &str) -> io::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

/// The first column of the IPv4 table is the interface, after a header line.
#[cfg(target_os = "linux")]
fn ipv4_route_leaves_loopback(table: &str) -> bool {
    table
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .any(|interface| interface != "lo")
}

/// The last column of the IPv6 table is the interface.
#[cfg(target_os = "linux")]
fn ipv6_route_leaves_loopback(table: &str) -> bool {
    table
        .lines()
        .filter_map(|line| line.split_whitespace().last())
        .any(|interface| interface != "lo")
}

/// Any name server that is not a loopback address, including one that does
/// not parse, counts as a way out.
#[cfg(target_os = "linux")]
fn nameserver_leaves_loopback(resolver: &str) -> bool {
    resolver
        .lines()
        .filter_map(|line| line.trim().strip_prefix("nameserver"))
        .any(|address| !matches!(address.trim().parse::<IpAddr>(), Ok(ip) if ip.is_loopback()))
}

#[cfg(target_os = "linux")]
fn metadata_reachable() -> bool {
    [
        SocketAddr::from(([169, 254, 169, 254], 80)),
        SocketAddr::from((Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254), 80)),
    ]
    .iter()
    .any(|address| TcpStream::connect_timeout(address, METADATA_TIMEOUT).is_ok())
}

/// Sockets that exist, or a listed program that runs, count as reachable. A
/// process list that cannot be read counts too.
#[cfg(target_os = "linux")]
fn service_reachable() -> bool {
    if SERVICE_SOCKETS.iter().any(|path| Path::new(path).exists()) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    entries.filter_map(Result::ok).any(|entry| {
        let numeric = entry
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|byte| byte.is_ascii_digit());
        numeric
            && std::fs::read_to_string(entry.path().join("comm"))
                .is_ok_and(|comm| SERVICE_PROGRAMS.contains(&comm.trim()))
    })
}

#[cfg(all(test, target_os = "linux"))]
mod isolation_tests {
    use super::*;

    const IPV4_HEADER: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";
    const IPV6_LOOPBACK: &str = "00000000000000000000000000000001 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 80200001 lo\n";

    #[test]
    fn only_loopback_routes_pass() {
        let loopback =
            format!("{IPV4_HEADER}lo\t00000000\t00000000\t0001\t0\t0\t0\t00000000\t0\t0\t0\n");
        assert!(!ipv4_route_leaves_loopback(&loopback));
        assert!(!ipv4_route_leaves_loopback(IPV4_HEADER));
        let default =
            format!("{IPV4_HEADER}eth0\t00000000\t0100000A\t0003\t0\t0\t0\t00000000\t0\t0\t0\n");
        assert!(ipv4_route_leaves_loopback(&default));
        assert!(!ipv6_route_leaves_loopback(IPV6_LOOPBACK));
        let link_local = format!(
            "{IPV6_LOOPBACK}fe800000000000000000000000000000 64 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 80200001 eth0\n"
        );
        assert!(ipv6_route_leaves_loopback(&link_local));
    }

    #[test]
    fn only_loopback_name_servers_pass() {
        assert!(!nameserver_leaves_loopback(
            "nameserver 127.0.0.11\noptions ndots:0\n"
        ));
        assert!(!nameserver_leaves_loopback("nameserver ::1\n"));
        assert!(nameserver_leaves_loopback(
            "search example\nnameserver 10.0.0.2\n"
        ));
        assert!(nameserver_leaves_loopback("nameserver fe80::1%eth0\n"));
        assert!(nameserver_leaves_loopback("nameserver\n"));
    }

    #[test]
    fn service_programs_are_recognized_by_name() {
        assert!(SERVICE_PROGRAMS.contains(&"crond"));
        assert!(!SERVICE_PROGRAMS.contains(&"sleep"));
    }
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
        // The per-call cleanup spares the tracked jobs; the final teardown
        // spares nothing, so nothing outlives the agent.
        let spared = if spare_worker {
            spared_job_pids()
        } else {
            std::collections::HashSet::new()
        };
        let stopped = reap::stop_descendants(worker, spare_worker, &spared);
        #[cfg(target_os = "linux")]
        reap_orphans(worker);
        stopped
    })
    .await
    .map_err(io::Error::other)?
    .map_err(io::Error::other)
}

/// The processes of the driver's tracked detached jobs. Each carries
/// `CRUISE_JOB_TOKEN` in its environment from the moment it is exec'd, and so
/// does everything it starts. They are spared by the per-call cleanup that
/// kills a call's own leftovers, and only the driver's stop call or the
/// agent's final teardown (which spares nothing) kills them.
#[cfg(target_os = "linux")]
fn spared_job_pids() -> std::collections::HashSet<u32> {
    let mut spared = std::collections::HashSet::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return spared;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let marked = std::fs::read(entry.path().join("environ")).is_ok_and(|environ| {
            environ
                .split(|byte| *byte == 0)
                .any(|variable| variable.starts_with(b"CRUISE_JOB_TOKEN="))
        });
        if marked {
            spared.insert(pid);
        }
    }
    spared
}

/// Tracked detached jobs exist only on a Linux guest.
#[cfg(not(target_os = "linux"))]
fn spared_job_pids() -> std::collections::HashSet<u32> {
    std::collections::HashSet::new()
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
    // Requests the worker may still be working on.
    let mut open = HashSet::new();
    // The worker drops a cancelled call, but cannot stop processes the command
    // detached. Its result never comes, so nothing else would stop them.
    let mut dirty = false;
    // Results that wait until all of that work is over. Calls of one batch run
    // side by side, and their processes cannot be told apart.
    let mut results = Vec::new();
    // Any frame from the host counts as a sign of life. Without any for too
    // long, the host is gone, so nothing here may keep running.
    let mut last_host_frame = Instant::now();
    loop {
        let silent = sleep_until(last_host_frame + HEARTBEAT_INTERVAL * MISSED_HEARTBEATS);
        tokio::select! {
            frame = from_host.recv() => {
                last_host_frame = Instant::now();
                match frame.transpose()? {
                Some(Frame { channel: Channel::Heartbeat, .. }) => {}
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
                }
            }
            () = silent => {
                return Err(io::Error::other("the bridge stopped sending heartbeats"));
            }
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
