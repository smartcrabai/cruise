//! Fakes shared by the `MicroVM` integration tests: a guest that answers tool
//! calls on this host, a duplex transport that carries its frames, and a fixed
//! endpoint. The guest is a test double for the guest, not for its isolation.
#![allow(dead_code, reason = "each test binary uses a subset")]

use cruise::microvm::driver::{EndpointSource, Transport, TransportSession, VmEndpoint};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The channel byte of tool frames.
const TOOL_CHANNEL: u8 = 1;

/// Fixture steps must fail loudly with context; `expect` is denied by the lint policy.
pub trait Must<T> {
    fn must(self, context: &str) -> T;
}

impl<T, E: std::fmt::Debug> Must<T> for Result<T, E> {
    fn must(self, context: &str) -> T {
        self.unwrap_or_else(|error| panic!("{context}: {error:?}"))
    }
}

impl<T> Must<T> for Option<T> {
    fn must(self, context: &str) -> T {
        self.unwrap_or_else(|| panic!("{context}: missing"))
    }
}

/// Frames the fake guest sends and receives: one channel byte, a big-endian
/// length, and the payload.
async fn send_frame(output: &mut (impl AsyncWrite + Unpin), channel: u8, payload: &[u8]) {
    output.write_u8(channel).await.must("write channel");
    output
        .write_u32(u32::try_from(payload.len()).must("payload length"))
        .await
        .must("write length");
    output.write_all(payload).await.must("write payload");
    output.flush().await.must("flush");
}

async fn send_reply(output: &mut (impl AsyncWrite + Unpin), reply: Value) {
    send_frame(
        output,
        TOOL_CHANNEL,
        &serde_json::to_vec(&reply).must("reply"),
    )
    .await;
}

/// A marker no other call of this host shares.
fn next_call_marker() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// Kill whatever one bash call left running. Processes carrying
/// `CRUISE_JOB_TOKEN` are the driver's tracked detached jobs and are spared,
/// mirroring the guest agent. The scan of `/proc` is exact on Linux, the only
/// guest platform; elsewhere only the shell's own exit ends the call.
#[cfg(target_os = "linux")]
fn reap_call(marker: &str) {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return;
    };
    let call = format!("CRUISE_FAKE_CALL={marker}");
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        let Ok(environ) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        let variables: Vec<&[u8]> = environ.split(|byte| *byte == 0).collect();
        let is_call = variables.contains(&call.as_bytes());
        let is_job = variables
            .iter()
            .any(|variable| variable.starts_with(b"CRUISE_JOB_TOKEN="));
        if is_call && !is_job {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }
}

/// Reaping beyond the call's own shell exists only on a Linux guest.
#[cfg(not(target_os = "linux"))]
fn reap_call(_marker: &str) {}

/// A guest that answers `bash` and `write` tool calls as the exec-worker does:
/// streamed output chunks, then one result. It runs commands on this host, so
/// it is a test double for the guest, not for its isolation.
async fn fake_guest<R, W>(
    mut input: R,
    mut output: W,
    bin_dir: PathBuf,
    root: Option<PathBuf>,
    frames: Frames,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let Ok(channel) = input.read_u8().await else {
            return;
        };
        let length = input.read_u32().await.must("frame length");
        let mut payload = vec![0; usize::try_from(length).must("length fits")];
        input.read_exact(&mut payload).await.must("frame payload");
        frames
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(String::from_utf8_lossy(&payload).into_owned());
        if channel != TOOL_CHANNEL {
            continue;
        }
        let request: Value = serde_json::from_slice(&payload).must("tool request");
        let id = request["id"].as_u64().must("request id");
        if request["type"] == "probe_env" {
            let info = json!({"os": "linux", "arch": "aarch64", "working_dir": "/workspace"});
            send_reply(
                &mut output,
                json!({"type": "env_info", "id": id, "info": info}),
            )
            .await;
            continue;
        }
        if request["type"] == "cancel" {
            // Like the worker, which drops a cancelled call without an answer.
            continue;
        }
        let input_value = &request["input"];
        match request["name"].as_str() {
            Some("bash") => {
                let command = guest_paths(
                    input_value["command"].as_str().must("command"),
                    root.as_deref(),
                );
                let path = format!("{}:/usr/bin:/bin", bin_dir.to_string_lossy());
                // One process group and one environment marker per call, so
                // the reaping below finds the call's leftovers the way the
                // guest agent finds the worker's.
                let marker = next_call_marker();
                let run = tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .env("PATH", path)
                    .env("CRUISE_FAKE_CALL", &marker)
                    .current_dir("/")
                    .process_group(0)
                    .output()
                    .await
                    .must("sh runs");
                // The guest agent holds every tool result until no process
                // started for the call is left. Everything the call detached
                // dies here, except the driver's tracked detached jobs: like
                // the agent, the fake spares whatever carries a job token.
                reap_call(&marker);
                let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
                if !stdout.is_empty() {
                    send_reply(
                        &mut output,
                        json!({"type": "output_chunk", "id": id, "stream": "stdout", "data": stdout}),
                    )
                    .await;
                }
                if !stderr.is_empty() {
                    send_reply(
                        &mut output,
                        json!({"type": "output_chunk", "id": id, "stream": "stderr", "data": stderr}),
                    )
                    .await;
                }
                send_reply(
                    &mut output,
                    json!({"type": "result", "id": id, "output": stdout, "error": null}),
                )
                .await;
            }
            Some("write") => {
                let path = guest_path(
                    input_value["file_path"].as_str().must("file_path"),
                    root.as_deref(),
                );
                let content = input_value["content"].as_str().must("content");
                let error = match std::fs::write(path, content) {
                    Ok(()) => Value::Null,
                    Err(error) => json!(error.to_string()),
                };
                send_reply(
                    &mut output,
                    json!({"type": "result", "id": id, "output": "", "error": error}),
                )
                .await;
            }
            _ => {
                send_reply(
                    &mut output,
                    json!({"type": "result", "id": id, "output": "", "error": "unsupported tool"}),
                )
                .await;
            }
        }
    }
}

/// The payload of every frame the host sent, in order, before any path mapping.
pub type Frames = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// Opens an in-memory tunnel and starts a fake guest on the far end.
pub struct DuplexTransport {
    pub bin_dir: PathBuf,
    /// Host directory standing in for the guest's filesystem. The guest's
    /// `/workspace` is mapped onto it, so a session's guest paths never reach
    /// the host's own repository. `None` keeps paths literal.
    pub root: Option<PathBuf>,
    pub frames: Frames,
}

/// Map the guest's `/workspace` prefix onto the host `root`, when there is one.
fn guest_path(path: &str, root: Option<&Path>) -> String {
    match root {
        Some(root) => match path.strip_prefix("/workspace") {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                format!("{}{rest}", root.display())
            }
            _ => path.to_owned(),
        },
        None => path.to_owned(),
    }
}

/// Map every `/workspace` path in a shell command onto the host `root`.
fn guest_paths(command: &str, root: Option<&Path>) -> String {
    match root {
        Some(root) => command.replace("/workspace", &root.display().to_string()),
        None => command.to_owned(),
    }
}

impl Transport for DuplexTransport {
    fn open<'a>(
        &'a self,
        _home: &'a Path,
        _endpoint: &'a str,
        _token: &'a str,
    ) -> BoxFuture<'a, io::Result<TransportSession>> {
        Box::pin(async move {
            let (host, guest) = tokio::io::duplex(1 << 20);
            let (host_read, host_write) = tokio::io::split(host);
            let (guest_read, guest_write) = tokio::io::split(guest);
            tokio::spawn(fake_guest(
                guest_read,
                guest_write,
                self.bin_dir.clone(),
                self.root.clone(),
                self.frames.clone(),
            ));
            Ok(TransportSession {
                read: Box::new(host_read),
                write: Box::new(host_write),
                reaper: Box::new(|| -> BoxFuture<'static, io::Result<()>> {
                    Box::pin(async { Ok(()) })
                }),
            })
        })
    }
}

pub struct FixedEndpoint;

impl EndpointSource for FixedEndpoint {
    fn resolve<'a>(&'a self, _vm_id: &'a str) -> BoxFuture<'a, Result<VmEndpoint, String>> {
        Box::pin(async {
            Ok(VmEndpoint {
                url: "wss://endpoint.invalid/tunnel".into(),
                token: "token-not-used".into(),
            })
        })
    }
}

pub fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .must("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}
