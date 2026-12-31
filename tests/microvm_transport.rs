//! Transport between a host `microvm-connect` and an in-VM `microvm-serve`,
//! run through the real `cruise-runtime` binary.
//!
//! The model is stood in for by a shell script that replies like the pinned
//! jcode worker. Everything else runs as shipped: the endpoint, the namespace
//! entry, the guest agent with its isolation checks, and the host relay.

#![cfg(all(unix, feature = "microvm-experimental"))]

use cruise::microvm::connect::probe_identity;
use cruise::microvm::controller::ProbeOutcome;
use serde_json::Value;
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BINARY: &str = env!("CARGO_BIN_EXE_cruise-runtime");
const TOKEN: &str = "transport-test-token";
const NONCE: &str = "transport-test-nonce";
const TOOL_CHANNEL: u8 = 1;
const AUTHORITY_CHANNEL: u8 = 4;
const HEARTBEAT_CHANNEL: u8 = 5;

const RUN_HOOK: &str = "/aws/lambda-microvms/runtime/v1/run";

/// The body the platform sends to the `/run` hook.
fn run_hook_body(nonce: &str) -> String {
    format!(r#"{{"microvmId":"mvm-test","runHookPayload":"{nonce}"}}"#)
}

/// What a model command runs. It is a child of the worker, as the model's
/// commands are, and it reports the facts the isolation test checks.
const PROBE: &str = r#"
uid=$(id -u); echo uid=$uid
echo capeff=$(sed -n 's/^CapEff:[[:space:]]*//p' /proc/self/status)
echo seccomp=$(sed -n 's/^Seccomp:[[:space:]]*//p' /proc/self/status)
echo init=$(tr '\0' ' ' < /proc/1/cmdline)
echo routes=$(wc -l < /proc/net/route)
echo nameserver=$(sed -n 's/^nameserver[[:space:]]*//p' /etc/resolv.conf | head -n 1)
if (exec 3<>/dev/tcp/127.0.0.1/SERVER_PORT) 2>/dev/null; then echo server=reachable; else echo server=refused; fi
# Attacks on PID 1 (the guest agent) and on the worker, which is this command's parent.
if (exec 3</proc/1/mem) 2>/dev/null; then echo pid1_mem=allowed; else echo pid1_mem=denied; fi
if (exec 3</proc/$PPID/mem) 2>/dev/null; then echo worker_mem=allowed; else echo worker_mem=denied; fi
# Controls: a process may always read its own memory, and perl must exist for the
# ptrace probes. The self-read is in perl itself, so no Yama rule can deny it.
if perl -e 'open(my $fh, "<", "/proc/self/mem") or exit 1'; then echo self_mem=allowed; else echo self_mem=denied; fi
if perl -e "exit 0"; then echo perl=yes; else echo perl=no; fi
case $(uname -m) in aarch64) nr=117;; x86_64) nr=101;; esac
attach='exit(syscall($ARGV[0], 16, $ARGV[1], 0, 0) == -1 ? 1 : 0)'
if perl -e "$attach" "$nr" 1; then echo ptrace_pid1=allowed; else echo ptrace_pid1=denied; fi
if perl -e "$attach" "$nr" "$PPID"; then echo ptrace_worker=allowed; else echo ptrace_worker=denied; fi
"#;

/// Stands in for `jcode server exec-worker`. It is a binary, not a script, so
/// that it can be unreadable to the guest user, as the image's jcode is. For
/// each request line it runs the probe in a child and answers with its facts.
const WORKER_SOURCE: &str = r##"
use std::io::BufRead as _;
use std::process::Command;

const PROBE: &str = r#"__PROBE__"#;

fn main() {
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let id = line
            .split("\"id\":")
            .nth(1)
            .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
            .unwrap_or("0");
        let facts = Command::new("/bin/bash")
            .args(["-c", PROBE])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
            .unwrap_or_default();
        let mut fields = String::new();
        for fact in facts.lines() {
            if let Some((key, value)) = fact.split_once('=') {
                fields.push_str(&format!(",\"{key}\":\"{value}\""));
            }
        }
        println!("{{\"type\":\"result\",\"id\":{id}{fields}}}");
    }
}
"##;

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("{error:?}"))
}

/// A directory only this test uses, removed when the test ends. The guest user
/// must be able to read it.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch() -> Scratch {
    let directory = std::env::temp_dir().join(format!("cruise-transport-{}", uuid::Uuid::new_v4()));
    ok(std::fs::create_dir(&directory));
    ok(std::fs::set_permissions(
        &directory,
        std::fs::Permissions::from_mode(0o755),
    ));
    Scratch(directory)
}

fn free_port() -> u16 {
    let listener = ok(TcpListener::bind("127.0.0.1:0"));
    ok(listener.local_addr()).port()
}

/// The endpoint process, stopped when the test ends.
struct Server(Child);

impl Server {
    fn start(port: u16, jcode: &Path, workdir: &Path) -> Self {
        let child = ok(Command::new(BINARY)
            .args(["internal", "microvm-serve", "--listen"])
            .arg(format!("127.0.0.1:{port}"))
            .arg("--jcode")
            .arg(jcode)
            .arg("--workdir")
            .arg(workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn());
        let server = Self(child);
        let deadline = Instant::now() + Duration::from_secs(15);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(Instant::now() < deadline, "the endpoint never listened");
            thread::sleep(Duration::from_millis(50));
        }
        server
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Sends a bodied POST over plain HTTP and returns the status code.
fn http_post(port: u16, path: &str, body: &str) -> u16 {
    let mut stream = ok(TcpStream::connect(("127.0.0.1", port)));
    ok(write!(
        stream,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    let mut response = String::new();
    ok(stream.read_to_string(&mut response));
    ok(ok(response
        .split_whitespace()
        .nth(1)
        .ok_or("no status line")
        .map(str::parse::<u16>)))
}

fn write_private(path: &Path, text: &str) {
    let mut file = ok(std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path));
    ok(file.write_all(text.as_bytes()));
}

fn connect_config(directory: &Path, port: u16) -> PathBuf {
    let path = directory.join("connect.json");
    let text = format!(r#"{{"url":"ws://127.0.0.1:{port}/tunnel","token":"{TOKEN}"}}"#);
    write_private(&path, &text);
    path
}

fn spawn_connect(config: &Path) -> Child {
    ok(Command::new(BINARY)
        .args(["internal", "microvm-connect", "--config"])
        .arg(config)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn())
}

/// Reads frames from the relay's stdout on a thread, so a test never blocks on it.
fn read_frames(mut stdout: ChildStdout) -> mpsc::Receiver<(u8, Vec<u8>)> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        loop {
            let mut channel = [0];
            let mut length = [0; 4];
            if stdout.read_exact(&mut channel).is_err() || stdout.read_exact(&mut length).is_err() {
                return;
            }
            let mut payload = vec![0; ok(usize::try_from(u32::from_be_bytes(length)))];
            if stdout.read_exact(&mut payload).is_err()
                || sender.send((channel[0], payload)).is_err()
            {
                return;
            }
        }
    });
    receiver
}

fn write_frame(stdin: &mut impl std::io::Write, channel: u8, payload: &[u8]) {
    ok(stdin.write_all(&[channel]));
    ok(stdin.write_all(&ok(u32::try_from(payload.len())).to_be_bytes()));
    ok(stdin.write_all(payload));
    ok(stdin.flush());
}

/// The first tool result with `id`. The guest holds results until its processes stop.
fn wait_for_result(frames: &mpsc::Receiver<(u8, Vec<u8>)>, id: u64) -> Value {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let (channel, payload) =
            ok(frames.recv_timeout(deadline.saturating_duration_since(Instant::now())));
        if channel != TOOL_CHANNEL {
            continue;
        }
        let value: Value = ok(serde_json::from_slice(&payload));
        if value["type"] == "result" && value["id"] == id {
            return value;
        }
    }
}

fn wait_for_exit(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = ok(child.try_wait()) {
            return status;
        }
        assert!(Instant::now() < deadline, "the relay did not exit");
        thread::sleep(Duration::from_millis(50));
    }
}

#[tokio::test]
async fn identity_answers_with_the_run_hook_nonce() {
    let directory = scratch();
    let port = free_port();
    let _server = Server::start(port, &directory.join("jcode"), &directory);
    let endpoint = format!("http://127.0.0.1:{port}");

    assert_eq!(
        probe_identity(&endpoint, TOKEN, NONCE).await,
        ProbeOutcome::Unreachable,
        "a VM without its run hook has no nonce to prove"
    );
    assert_eq!(http_post(port, RUN_HOOK, &run_hook_body(NONCE)), 200);
    assert_eq!(
        probe_identity(&endpoint, TOKEN, NONCE).await,
        ProbeOutcome::Match
    );
    assert_eq!(
        probe_identity(&endpoint, TOKEN, "some-other-nonce").await,
        ProbeOutcome::Mismatch
    );
    assert_eq!(
        http_post(port, RUN_HOOK, &run_hook_body("a-different-launch")),
        409
    );
}

#[test]
fn the_endpoint_refuses_to_run_its_guest_as_root() {
    let directory = scratch();
    let output = ok(Command::new(BINARY)
        .args([
            "internal",
            "microvm-serve",
            "--listen",
            "127.0.0.1:0",
            "--guest-uid",
            "0",
        ])
        .arg("--jcode")
        .arg(directory.join("jcode"))
        .arg("--workdir")
        .arg(&*directory)
        .output());
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("must not be root"));
}

#[test]
fn the_relay_refuses_a_config_that_others_can_read() {
    let directory = scratch();
    let path = directory.join("connect.json");
    ok(std::fs::write(
        &path,
        format!(r#"{{"url":"ws://127.0.0.1:1/tunnel","token":"{TOKEN}"}}"#),
    ));
    ok(std::fs::set_permissions(
        &path,
        std::fs::Permissions::from_mode(0o644),
    ));
    let output = ok(Command::new(BINARY)
        .args(["internal", "microvm-connect", "--config"])
        .arg(&path)
        .stdin(Stdio::null())
        .output());
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("mode 0600"), "{stderr}");
    assert!(!stderr.contains(TOKEN), "the token reached stderr");
}

/// Needs `CAP_SYS_ADMIN` and `CAP_NET_ADMIN`, plus a `cruise` user with uid 10001,
/// as in the image. Run it in a privileged Linux container with `--ignored`.
#[test]
#[ignore = "needs namespace privileges and the cruise user (uid 10001); run in a privileged Linux container"]
fn a_guest_session_runs_in_its_namespaces_over_the_tunnel() {
    let directory = scratch();
    let workdir = directory.join("workspace");
    ok(std::fs::create_dir(&workdir));
    ok(std::fs::set_permissions(
        &workdir,
        std::fs::Permissions::from_mode(0o755),
    ));
    let port = free_port();
    // The worker is built here and then made unreadable to the guest user, as
    // the image's jcode is (root-owned, mode 0711).
    let source = directory.join("worker.rs");
    let probe = PROBE.replace("SERVER_PORT", &port.to_string());
    ok(std::fs::write(
        &source,
        WORKER_SOURCE.replace("__PROBE__", &probe),
    ));
    let jcode = directory.join("fake-jcode");
    let built = ok(Command::new("rustc")
        .args(["--edition", "2024", "-O"])
        .arg(&source)
        .arg("-o")
        .arg(&jcode)
        .status());
    assert!(built.success(), "the stand-in worker did not build");
    ok(std::fs::set_permissions(
        &jcode,
        std::fs::Permissions::from_mode(0o711),
    ));
    let _server = Server::start(port, &jcode, &workdir);
    assert_eq!(http_post(port, RUN_HOOK, &run_hook_body(NONCE)), 200);
    let config = connect_config(&directory, port);

    let mut relay = spawn_connect(&config);
    let mut stdin = ok(relay.stdin.take().ok_or("no stdin"));
    let frames = read_frames(ok(relay.stdout.take().ok_or("no stdout")));
    write_frame(&mut stdin, AUTHORITY_CHANNEL, b"transport-test-authority");
    write_frame(&mut stdin, HEARTBEAT_CHANNEL, b"");
    write_frame(
        &mut stdin,
        TOOL_CHANNEL,
        br#"{"type":"bash","id":1,"command":"check"}"#,
    );

    let result = wait_for_result(&frames, 1);
    assert_eq!(result["uid"], "10001", "{result}");
    assert_eq!(result["capeff"], "0000000000000000", "{result}");
    assert!(
        result["init"]
            .as_str()
            .is_some_and(|init| init.contains("microvm-guest")),
        "the worker is not under the guest agent as PID 1: {result}"
    );
    assert_eq!(result["routes"], "1", "a route leaves loopback: {result}");
    assert_eq!(result["nameserver"], "127.0.0.1", "{result}");
    assert_eq!(
        result["server"], "refused",
        "a model-run command reached the endpoint's listener: {result}"
    );
    // The model's command is a child of the worker, so the seccomp filter is inherited.
    assert_eq!(result["seccomp"], "2", "{result}");
    assert_eq!(
        result["self_mem"], "allowed",
        "the control failed: {result}"
    );
    assert_eq!(
        result["perl"], "yes",
        "the ptrace probe cannot run: {result}"
    );
    // PID 1 and the worker must not be attachable from a model command, neither
    // by reading their memory nor by ptrace.
    for fact in ["pid1_mem", "worker_mem", "ptrace_pid1", "ptrace_worker"] {
        assert_eq!(result[fact], "denied", "{fact} was allowed: {result}");
    }

    // A second session in the same VM is refused.
    let mut second = spawn_connect(&config);
    assert!(!wait_for_exit(&mut second).success());

    // Closing the host side ends the session: the guest stops, and the relay
    // exits cleanly once the VM closes with a normal code.
    drop(stdin);
    assert!(wait_for_exit(&mut relay).success());
    // PID 1 is killed with the session, so no guest agent is left running.
    let deadline = Instant::now() + Duration::from_secs(15);
    while guest_agents_running() {
        assert!(
            Instant::now() < deadline,
            "a guest agent outlived the session"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

/// Whether any process still runs the guest agent.
fn guest_agents_running() -> bool {
    std::fs::read_dir("/proc").is_ok_and(|entries| {
        entries.filter_map(Result::ok).any(|entry| {
            std::fs::read(entry.path().join("cmdline"))
                .is_ok_and(|cmdline| String::from_utf8_lossy(&cmdline).contains("microvm-guest"))
        })
    })
}
