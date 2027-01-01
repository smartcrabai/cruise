//! The in-VM endpoint: `/identity`, the `/run` lifecycle hook and one tunnel
//! session. It runs as the image's entrypoint.
//!
//! Authentication is not done here. The platform checks the auth token at the
//! ingress endpoint before a request reaches this process (DESIGN §3.2), so this
//! endpoint assumes it can be reached only through that ingress and is not
//! exposed to anything else.
//!
//! A session is one WebSocket on `/tunnel`. Its binary messages are the guest
//! agent's stdin and stdout, in both directions, and carry no framing of their
//! own. The guest agent runs in its own namespaces, see [`super::namespace`].
//! One VM serves one session in its lifetime: a second one gets 409.

use super::namespace::GuestLaunch;
use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{DefaultBodyLimit, State, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use std::io;
use std::net::SocketAddr;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;

/// Time for the guest to stop after its input is closed, before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(10);
/// Bytes read from the guest per WebSocket message.
pub(super) const CHUNK: usize = 64 * 1024;
/// The run hook's payload is at most 16,384 bytes.
const MAX_RUN_PAYLOAD: usize = 16 * 1024;
/// Where the platform POSTs the `/run` lifecycle hook.
const RUN_HOOK_PATH: &str = "/aws/lambda-microvms/runtime/v1/run";
/// Where the platform POSTs the `/ready` image hook during the build. AWS
/// requires it enabled when any lifecycle hook is, and takes the VM's snapshot
/// once it succeeds, so it must only answer once the endpoint can serve.
const READY_HOOK_PATH: &str = "/aws/lambda-microvms/runtime/v1/ready";

/// The body of the `/run` hook. Other fields, such as `microvmId`, are ignored.
#[derive(serde::Deserialize)]
struct RunHook {
    #[serde(rename = "runHookPayload")]
    run_hook_payload: String,
}

#[derive(clap::Args, Debug)]
pub struct ServeArgs {
    /// Address the endpoint listens on. The platform's ingress reaches the VM on this port.
    #[arg(long, default_value = "0.0.0.0:8080")]
    listen: SocketAddr,
    #[command(flatten)]
    launch: GuestLaunch,
}

/// Shared by the handlers for the life of the endpoint.
struct Endpoint {
    nonce: Mutex<Option<String>>,
    session_started: AtomicBool,
    launch: GuestLaunch,
}

/// Serves until the process is killed. Returns the exit code.
#[must_use]
pub fn run(args: &ServeArgs) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| runtime.block_on(serve(args)));
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cruise: microVM endpoint failed: {error}");
            1
        }
    }
}

async fn serve(args: &ServeArgs) -> io::Result<()> {
    args.launch.validate()?;
    let listener = TcpListener::bind(args.listen).await?;
    let state = Arc::new(Endpoint {
        nonce: Mutex::new(None),
        session_started: AtomicBool::new(false),
        launch: args.launch.clone(),
    });
    axum::serve(listener, router(state)).await
}

fn router(state: Arc<Endpoint>) -> Router {
    Router::new()
        .route("/identity", get(identity))
        .route(RUN_HOOK_PATH, post(run_hook))
        .route(READY_HOOK_PATH, post(ready_hook))
        .route("/tunnel", get(tunnel))
        .layer(DefaultBodyLimit::max(MAX_RUN_PAYLOAD))
        .with_state(state)
}

/// Answers the identity probe with the launch nonce, or 503 before the run hook
/// has delivered one.
async fn identity(State(state): State<Arc<Endpoint>>) -> Response {
    let nonce = state
        .nonce
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    match nonce {
        Some(nonce) => nonce.into_response(),
        None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

async fn run_hook(State(state): State<Arc<Endpoint>>, body: Bytes) -> StatusCode {
    accept_run_hook(&state.nonce, &body)
}

/// The endpoint initializes before it serves, so reaching this handler is the
/// whole readiness condition. There is no bootstrap to wait for.
async fn ready_hook() -> StatusCode {
    StatusCode::OK
}

/// Stores the launch nonce that the `/run` lifecycle hook delivers as
/// `runHookPayload`.
///
/// Whether a resumed VM gets the same body again is unverified on AWS. A repeat
/// with the same nonce is accepted; a different one is refused, because the
/// nonce identifies the launch.
fn accept_run_hook(slot: &Mutex<Option<String>>, body: &[u8]) -> StatusCode {
    let Ok(RunHook {
        run_hook_payload: nonce,
    }) = serde_json::from_slice(body)
    else {
        return StatusCode::BAD_REQUEST;
    };
    if nonce.is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    let mut stored = slot.lock().unwrap_or_else(PoisonError::into_inner);
    match stored.as_deref() {
        None => {
            *stored = Some(nonce.clone());
            StatusCode::OK
        }
        Some(current) if current == nonce => StatusCode::OK,
        Some(_) => StatusCode::CONFLICT,
    }
}

async fn tunnel(
    State(state): State<Arc<Endpoint>>,
    headers: axum::http::HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if state.session_started.swap(true, Ordering::AcqRel) {
        return StatusCode::CONFLICT.into_response();
    }
    let mut response = upgrade.on_upgrade(move |socket| async move {
        if let Err(error) = session(socket, &state.launch).await {
            eprintln!("cruise: microVM session failed: {error}");
        }
    });
    // Strict clients (tungstenite among them) reject a handshake that answers
    // offered subprotocols with silence. Echoing the first offer is correct
    // either way: the ingress proxy consumes its own subprotocols before they
    // reach here, so in production nothing is ever echoed.
    let offered = headers
        .get(axum::http::header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok())
        .and_then(|offered| offered.split(',').next().map(str::trim))
        .filter(|first| !first.is_empty())
        .map(str::to_owned);
    if let Some(first) = offered {
        if let Ok(value) = axum::http::HeaderValue::from_str(&first) {
            response
                .headers_mut()
                .insert(axum::http::header::SEC_WEBSOCKET_PROTOCOL, value);
        }
    }
    response
}

/// Runs the guest agent for one session and relays its stdio over the socket.
/// The guest's exit status becomes the close code the host sees.
async fn session(socket: WebSocket, launch: &GuestLaunch) -> io::Result<()> {
    let mut guest = spawn_guest(launch)?;
    let (Some(stdin), Some(stdout), Some(stderr)) =
        (guest.stdin.take(), guest.stdout.take(), guest.stderr.take())
    else {
        return Err(io::Error::other("the guest has no stdio"));
    };
    let guest_stderr = tokio::spawn(read_stderr(stderr));
    let (mut sink, stream) = socket.split();
    let mut inbound = tokio::spawn(pump_inbound(stream, stdin));
    let relayed = tokio::select! {
        outcome = pump_outbound(stdout, &mut sink) => outcome,
        // The host ended the session. Closing the guest's stdin, which
        // pump_inbound does on return, tells the agent to stop its work.
        _ = &mut inbound => Ok(()),
    };
    inbound.abort();
    // Whatever ended the session, nothing may keep running.
    let status = stop_guest(&mut guest).await?;
    let (code, reason) = if relayed.is_ok() && status.success() {
        (1000, "guest finished".to_owned())
    } else {
        // The host cannot see the VM's logs; without the guest's own error the
        // close is undiagnosable. Close reasons are at most 123 bytes.
        let detail = guest_stderr.await.unwrap_or_default();
        (
            1011,
            format!("guest failed: {}", &detail[..detail.len().min(100)]),
        )
    };
    // When the host closed first, the socket refuses this send, and the close
    // reply it already queued is what `close` then flushes.
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
    let _ = timeout(EXIT_GRACE, sink.close()).await;
    relayed
}

fn spawn_guest(launch: &GuestLaunch) -> io::Result<Child> {
    let inherited = super::namespace::INHERITED_VARIABLES
        .iter()
        .filter_map(|name| std::env::var_os(name).map(|value| (*name, value)));
    Command::new(std::env::current_exe()?)
        .args(["internal", "microvm-namespace"])
        .args(launch.arguments())
        .env_clear()
        .envs(inherited)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Piped, not inherited: when the guest fails, its own words are the
        // only explanation the host can ever see, and the close reason is the
        // only channel back.
        .stderr(Stdio::piped())
        // The guest's whole process group is killed if it does not stop in time.
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
}

/// The guest's stderr, bounded and flattened to one line. Only the start is
/// kept: the first error is the cause, and the close reason cannot carry more.
async fn read_stderr(mut stderr: ChildStderr) -> String {
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 256];
    while buf.len() < 256 {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    for b in &mut buf {
        if *b == b'\n' || *b == b'\r' {
            *b = b' ';
        }
    }
    String::from_utf8_lossy(&buf).trim().to_owned()
}

/// Waits for the guest to exit. If it does not within [`EXIT_GRACE`], its
/// namespace is killed.
async fn stop_guest(guest: &mut Child) -> io::Result<ExitStatus> {
    if let Ok(status) = timeout(EXIT_GRACE, guest.wait()).await {
        return status;
    }
    kill_namespace(guest)?;
    guest.wait().await
}

/// Kills the guest's PID 1 by pid, then the launcher's process group. PID 1 is
/// the launcher's only child, and it may have left the group with `setsid`, so
/// the group alone would miss it. Killing PID 1 takes its whole PID namespace.
/// The group is killed even when the children cannot be read, and then the
/// error is returned.
fn kill_namespace(launcher: &Child) -> io::Result<()> {
    let Some(pid) = launcher.id() else {
        return Ok(());
    };
    let children = child_pids(pid);
    for child in children.as_deref().unwrap_or_default() {
        // SAFETY: kill takes integers. The child is a pid this launcher owns.
        unsafe { libc::kill(*child, libc::SIGKILL) };
    }
    let group = i32::try_from(pid).map_err(io::Error::other)?;
    // SAFETY: kill takes integers. A negative pid signals the process group,
    // which this launcher leads.
    unsafe { libc::kill(-group, libc::SIGKILL) };
    children.map(|_| ())
}

/// The pids of a process's children, from the kernel's own list.
fn child_pids(pid: u32) -> io::Result<Vec<libc::pid_t>> {
    std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?
        .split_whitespace()
        .map(|field| field.parse().map_err(io::Error::other))
        .collect()
}

/// Writes the host's binary messages to the guest's stdin. Returns when the
/// host closes the tunnel, which closes the guest's stdin.
async fn pump_inbound(mut stream: SplitStream<WebSocket>, mut stdin: ChildStdin) -> io::Result<()> {
    while let Some(message) = stream.next().await {
        match message.map_err(io::Error::other)? {
            Message::Binary(bytes) => stdin.write_all(&bytes).await?,
            Message::Close(_) => break,
            Message::Text(_) => {
                return Err(io::Error::other("the tunnel accepts only binary messages"));
            }
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
    Ok(())
}

/// Sends the guest's stdout as binary messages until the guest closes it.
async fn pump_outbound(
    mut stdout: ChildStdout,
    sink: &mut SplitSink<WebSocket, Message>,
) -> io::Result<()> {
    let mut buffer = vec![0; CHUNK];
    loop {
        let read = stdout.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        sink.send(Message::Binary(Bytes::copy_from_slice(&buffer[..read])))
            .await
            .map_err(io::Error::other)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant as StdInstant;

    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|error| panic!("{error:?}"))
    }

    /// The state letter of a process from `/proc/<pid>/stat`, if it exists.
    fn state(pid: libc::pid_t) -> Option<char> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        text.rsplit_once(") ")?.1.chars().next()
    }

    /// A process that left its group with `setsid`, as a PID 1 may, must still
    /// be killed through its launcher.
    #[tokio::test]
    async fn a_child_that_left_the_launcher_group_is_killed_with_it() {
        // The `:` keeps the shell from replacing itself with `setsid`.
        let mut launcher = ok(Command::new("sh")
            .args(["-c", "setsid sleep 1000; :"])
            .process_group(0)
            .kill_on_drop(true)
            .spawn());
        let deadline = StdInstant::now() + Duration::from_secs(10);
        let launcher_pid = ok(launcher.id().ok_or("the launcher has no pid"));
        let sleeper = loop {
            if let Some(&pid) = ok(child_pids(launcher_pid)).first() {
                break pid;
            }
            assert!(StdInstant::now() < deadline, "the child never started");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        ok(kill_namespace(&launcher));
        ok(launcher.wait().await);
        // Once the sleeper is reparented it is reaped, or left as a zombie 'Z'.
        while state(sleeper).is_some_and(|letter| letter != 'Z') {
            assert!(StdInstant::now() < deadline, "the setsid child survived");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn slot() -> Mutex<Option<String>> {
        Mutex::new(None)
    }

    #[test]
    fn the_first_hook_sets_the_nonce_and_a_repeat_must_match_it() {
        let slot = slot();
        assert_eq!(
            accept_run_hook(
                &slot,
                br#"{"microvmId":"mvm-1","runHookPayload":"nonce-a"}"#
            ),
            StatusCode::OK
        );
        assert_eq!(
            accept_run_hook(
                &slot,
                br#"{"microvmId":"mvm-1","runHookPayload":"nonce-a"}"#
            ),
            StatusCode::OK
        );
        assert_eq!(
            accept_run_hook(&slot, br#"{"runHookPayload":"nonce-b"}"#),
            StatusCode::CONFLICT
        );
        assert_eq!(
            slot.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_deref(),
            Some("nonce-a")
        );
    }

    #[test]
    fn an_empty_or_non_utf8_hook_is_refused_and_stores_nothing() {
        let slot = slot();
        assert_eq!(
            accept_run_hook(&slot, br#"{"runHookPayload":""}"#),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            accept_run_hook(&slot, &[0xff, 0xfe]),
            StatusCode::BAD_REQUEST
        );
        assert!(
            slot.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        );
    }
}
