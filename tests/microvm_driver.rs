//! The `MicroVM` launch path end to end, with a fake controller and a fake
//! transport.
//!
//! The launch runs through `run_launch`, the lifecycle, the workload hooks and
//! the real `cruise-runtime internal microvm-pack` binary. The transport carries
//! the tunnel's frame protocol to a fake guest, which runs each `bash` and
//! `write` call with `sh` on this host, in the guest workspace path. So the
//! base pack is really transferred, unpacked and checked in the guest, the
//! command really runs, and its workspace really comes back as an imported
//! ref. What is not proven: a real VM, the real exec-worker, and the network.

#![cfg(all(unix, feature = "microvm-experimental"))]

/// Fixture steps must fail loudly with context; `expect` is denied by the lint policy.
trait Must<T> {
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

use cruise::microvm::config::{NetworkConfig, ResolvedMicrovm};
use cruise::microvm::controller::{FakeController, FakeWorld};
use cruise::microvm::driver::{EndpointSource, Execution, Transport, TransportSession, VmEndpoint};
use cruise::microvm::ledger::{LaunchState, LedgerStore};
use cruise::microvm::lifecycle::{Settled, SystemClock};
use cruise::microvm::pack::{self, ImportOutcome};
use cruise::microvm::run::{self, LaunchPlan};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const RUNTIME: &str = env!("CARGO_BIN_EXE_cruise-runtime");
const TOOL_CHANNEL: u8 = 1;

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

/// A guest that answers `bash` and `write` tool calls as the exec-worker does:
/// streamed output chunks, then one result. It runs commands on this host, so
/// it is a test double for the guest, not for its isolation.
async fn fake_guest<R, W>(mut input: R, mut output: W, bin_dir: PathBuf)
where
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
        if channel != TOOL_CHANNEL {
            continue;
        }
        let request: Value = serde_json::from_slice(&payload).must("tool request");
        let id = request["id"].as_u64().must("request id");
        let input_value = &request["input"];
        match request["name"].as_str() {
            Some("bash") => {
                let command = input_value["command"].as_str().must("command");
                let path = format!("{}:/usr/bin:/bin", bin_dir.to_string_lossy());
                let run = tokio::process::Command::new("sh")
                    .arg("-c")
                    .arg(command)
                    .env("PATH", path)
                    .current_dir("/")
                    .output()
                    .await
                    .must("sh runs");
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
                let path = input_value["file_path"].as_str().must("file_path");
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

/// Opens an in-memory tunnel and starts a fake guest on the far end.
struct DuplexTransport {
    bin_dir: PathBuf,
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
            tokio::spawn(fake_guest(guest_read, guest_write, self.bin_dir.clone()));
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

struct FixedEndpoint;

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

fn git(repo: &Path, args: &[&str]) -> String {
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

fn repo_with_one_commit(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).must("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("README.md"), "base\n").must("write base");
    git(&repo, &["add", "README.md"]);
    git(&repo, &["commit", "-q", "-m", "base"]);
    repo
}

fn resolved() -> ResolvedMicrovm {
    ResolvedMicrovm {
        profile: None,
        region: "us-east-1".into(),
        image_arn: "arn:aws:lambda:us-east-1:000000000000:microvm-image:test".into(),
        image_version: None,
        image: "arn:aws:lambda:us-east-1:000000000000:microvm-image:test".into(),
        egress_connector_arn: "arn:aws:lambda:us-east-1:000000000000:network-connector:none".into(),
        network: NetworkConfig::default(),
        max_duration_secs: 3600,
        max_concurrent: 2,
        monthly_budget_usd: None,
    }
}

fn bin_dir() -> PathBuf {
    Path::new(RUNTIME)
        .parent()
        .must("runtime has a directory")
        .to_path_buf()
}

#[tokio::test]
async fn a_command_step_runs_in_the_guest_and_its_workspace_comes_back_as_a_ref() {
    let temp = tempfile::TempDir::new().must("temp dir");
    let repo = repo_with_one_commit(temp.path());
    let base = pack::pin_base(&repo).must("base is pinned");
    let store = LedgerStore::open(&temp.path().join("state")).must("ledger opens");
    let world = FakeWorld::new();
    let controller = FakeController::new(world.clone());
    let guest_workdir = temp.path().join("guest");
    let reference = "refs/microvm/e2e";
    let plan = LaunchPlan {
        session: "session-e2e".into(),
        repo: repo.clone(),
        base: base.clone(),
        reference: reference.into(),
        guest_workdir: guest_workdir.to_string_lossy().into_owned(),
    };
    let executor: Execution = Box::new(|channel| {
        Box::pin(async move {
            let outcome = channel
                .run_bash(
                    "cat README.md && printf 'built\\n' > build.txt",
                    &HashMap::new(),
                    60_000,
                )
                .await
                .map_err(|error| error.to_string())?;
            if outcome.exit_code != 0 {
                return Err(format!("the command exited {}", outcome.exit_code));
            }
            if !outcome.stdout.contains("base") {
                return Err("the command did not see the base commit".into());
            }
            Ok(())
        })
    });

    let finished = run::run_launch(
        &store,
        &controller,
        run::Ports {
            endpoints: Arc::new(FixedEndpoint),
            transport: Arc::new(DuplexTransport { bin_dir: bin_dir() }),
        },
        &resolved(),
        &plan,
        Some(executor),
        &SystemClock,
    )
    .await
    .must("launch settles");

    let recorded: Vec<_> = store
        .list()
        .must("ledger lists")
        .into_iter()
        .map(|ledger| (ledger.state, ledger.failure))
        .collect();
    assert_eq!(
        finished.settled,
        Settled::Closed(LaunchState::Terminated),
        "ledger records: {recorded:?}"
    );
    let Some(ImportOutcome::Imported {
        reference: imported_ref,
        commit,
    }) = finished.imported
    else {
        panic!("the workspace was not imported: {:?}", finished.imported);
    };
    assert_eq!(imported_ref, reference);
    assert_eq!(git(&repo, &["rev-parse", reference]), commit);
    assert_eq!(
        git(&repo, &["rev-parse", &format!("{reference}^")]),
        base.commit
    );
    assert_eq!(
        git(&repo, &["show", &format!("{reference}:build.txt")]),
        "built"
    );
    assert_eq!(
        git(&repo, &["show", &format!("{reference}:README.md")]),
        "base"
    );
    assert_eq!(
        world.running_count(&resolved().image),
        0,
        "the VM was terminated"
    );
    let ledgers = store.list().must("ledger lists");
    assert_eq!(ledgers.len(), 1);
    assert_eq!(ledgers[0].state, LaunchState::Terminated);
}
