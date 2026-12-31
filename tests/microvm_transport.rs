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

/// Stands in for `jcode server exec-worker`. For each request line it answers
/// with the facts the isolation test checks, as seen from inside the guest.
const FAKE_JCODE: &str = r#"#!/bin/bash
set -u
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  uid=$(id -u)
  capeff=$(sed -n 's/^CapEff:[[:space:]]*//p' /proc/self/status)
  init=$(tr '\0' ' ' < /proc/1/cmdline)
  routes=$(wc -l < /proc/net/route)
  nameserver=$(sed -n 's/^nameserver[[:space:]]*//p' /etc/resolv.conf | head -n 1)
  if (exec 3<>/dev/tcp/127.0.0.1/SERVER_PORT) 2>/dev/null; then reach=reachable; else reach=refused; fi
  printf '{"type":"result","id":%s,"uid":"%s","capeff":"%s","init":"%s","routes":"%s","nameserver":"%s","server":"%s"}\n' \
    "$id" "$uid" "$capeff" "$init" "$routes" "$nameserver" "$reach"
done
"#;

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
    assert_eq!(http_post(port, "/run", NONCE), 200);
    assert_eq!(
        probe_identity(&endpoint, TOKEN, NONCE).await,
        ProbeOutcome::Match
    );
    assert_eq!(
        probe_identity(&endpoint, TOKEN, "some-other-nonce").await,
        ProbeOutcome::Mismatch
    );
    assert_eq!(http_post(port, "/run", "a-different-launch"), 409);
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
    let jcode = directory.join("fake-jcode");
    ok(std::fs::write(
        &jcode,
        FAKE_JCODE.replace("SERVER_PORT", &port.to_string()),
    ));
    ok(std::fs::set_permissions(
        &jcode,
        std::fs::Permissions::from_mode(0o755),
    ));
    let _server = Server::start(port, &jcode, &workdir);
    assert_eq!(http_post(port, "/run", NONCE), 200);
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

    // A second session in the same VM is refused.
    let mut second = spawn_connect(&config);
    assert!(!wait_for_exit(&mut second).success());

    // Closing the host side ends the session: the guest stops, and the relay
    // exits cleanly once the VM closes with a normal code.
    drop(stdin);
    assert!(wait_for_exit(&mut relay).success());
}
