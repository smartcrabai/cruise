//! Loopback contracts for `internal microvm-bridge` and `internal microvm-guest`.
//!
//! Both real subcommands run as local processes joined by the guest command's
//! stdio. Only `jcode server exec-worker` is replaced, by a scripted worker that
//! never executes tool input. This proves neither VM nor container isolation:
//! `scripts/check_microvm_isolation.sh` covers Docker and the pinned release.
#![cfg(all(unix, feature = "microvm-experimental"))]

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, ErrorKind, Write as _};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use cruise::test_support::write_executable_script;
use serde_json::{Value, json};
use tempfile::TempDir;

const RUNTIME: &str = env!("CARGO_BIN_EXE_cruise-runtime");
const LIMIT: Duration = Duration::from_secs(20);
const HOST_DIR: &str = "host-private-5f0c1e";
const HOST_ENV: &str = "host-env-canary-91b7d2";
const HOST_CREDENTIAL: &str = "host-credential-canary-c83a40";
const HOST_FILE: &str = "host-file-canary-6ad95b";
const HOSTILE: &str = "hostile-guest-data-27e6f8";
const MAX_BASH_MS: u64 = 600_000;
const MIB: usize = 1024 * 1024;
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNQSlsFAAHgATONopnaAAAAAElFTkSuQmCC";

/// Answers the Nth request with `reply-N` after sourcing `hook-N`.
const WORKER: &str = r#"#!/bin/sh
case " $* " in
  *" server exec-worker "*) ;;
  *) echo 'jcode v1.11.7 (632b29e76)'; exit 0 ;;
esac
dir=${0%/*}
/usr/bin/env > "$dir/worker-env"
printf '%s\n' "$*" > "$dir/worker-args"
echo start >> "$dir/starts"
PATH=/usr/bin:/bin
n=0
while IFS= read -r frame; do
  n=$((n + 1))
  printf '%s\n' "$frame" >> "$dir/requests"
  id=$(printf '%s\n' "$frame" | sed -n 's/^.*"id": *\([0-9][0-9]*\).*$/\1/p')
  if [ -f "$dir/hook-$n" ]; then . "$dir/hook-$n"; fi
  if [ -f "$dir/reply-$n" ]; then sed "s/@ID@/$id/g" "$dir/reply-$n"; fi
done
"#;

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
}

/// The launcher writes the guest command this way: only this user may read it.
fn write_command_file(path: &std::path::Path, command: &[OsString]) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let arguments: Vec<String> = command
        .iter()
        .map(|part| ok(part.to_str().ok_or("a non-UTF-8 argument")).to_owned())
        .collect();
    let mut file = ok(fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path));
    let command = json!({ "argv": arguments, "env": {} });
    ok(file.write_all(&ok(serde_json::to_vec(&command))));
}

struct Fixture {
    root: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let this = Self {
            root: ok(tempfile::tempdir()),
        };
        ok(fs::create_dir(this.host("")));
        ok(fs::create_dir_all(this.workdir()));
        ok(fs::write(this.host("secret.txt"), HOST_FILE));
        write_executable_script(&this.guest("jcode"), WORKER);
        // The first exchange is always the positive control in `ready`.
        this.reply(1, &[result(json!({"output": "control"}))]);
        this
    }

    fn host(&self, name: &str) -> PathBuf {
        self.root.path().join(HOST_DIR).join(name)
    }

    fn guest(&self, name: &str) -> PathBuf {
        self.root.path().join("guest").join(name)
    }

    fn workdir(&self) -> PathBuf {
        self.guest("workspace")
    }

    fn reply(&self, request: usize, frames: &[Value]) {
        let lines: Vec<String> = frames.iter().map(Value::to_string).collect();
        self.raw_reply(request, &lines.join("\n"));
    }

    fn raw_reply(&self, request: usize, lines: &str) {
        // The script substitutes the request's own ID, whatever the bridge chose.
        let lines = lines.replace("\"@ID@\"", "@ID@") + "\n";
        ok(fs::write(self.guest(&format!("reply-{request}")), lines));
    }

    fn requests(&self) -> Vec<Value> {
        match fs::read_to_string(self.guest("requests")) {
            Ok(lines) => lines
                .lines()
                .map(|line| ok(serde_json::from_str(line)))
                .collect(),
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read worker requests: {error}"),
        }
    }

    fn wait_for_requests(&self, count: usize) -> Vec<Value> {
        let deadline = Instant::now() + LIMIT;
        loop {
            let complete = fs::read(self.guest("requests")).is_ok_and(|log| log.ends_with(b"\n"));
            if complete {
                let requests = self.requests();
                if requests.len() >= count {
                    return requests;
                }
            }
            assert!(
                Instant::now() < deadline,
                "worker never received request {count}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The guest agent runs on this host, which has a route out and no PID 1.
    /// Only this test flag lets it start; the launcher never passes it.
    fn agent(&self) -> Vec<OsString> {
        vec![
            RUNTIME.into(),
            "internal".into(),
            "microvm-guest".into(),
            "--jcode".into(),
            self.guest("jcode").into(),
            "--workdir".into(),
            self.workdir().into(),
            "--without-isolation-checks".into(),
        ]
    }

    fn bridge(&self, guest_command: &[OsString]) -> Bridge {
        self.bridge_with(&[], guest_command)
    }

    fn bridge_with(&self, options: &[&str], guest_command: &[OsString]) -> Bridge {
        static FILES: AtomicUsize = AtomicUsize::new(0);
        let stderr = self.host("bridge-stderr");
        let command_file = self.root.path().join(format!(
            "guest-command-{}.json",
            FILES.fetch_add(1, Ordering::Relaxed)
        ));
        write_command_file(&command_file, guest_command);
        let mut child = ok(Command::new(RUNTIME)
            .args(["internal", "microvm-bridge", "--workdir"])
            .arg(self.workdir())
            .args(options)
            .arg("--command-file")
            .arg(&command_file)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", self.host(""))
            .env("JCODE_HOME", self.host(""))
            .env("MICROVM_TEST_HOST_CANARY", HOST_ENV)
            .env("ANTHROPIC_API_KEY", HOST_CREDENTIAL)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(ok(File::create(&stderr)))
            .spawn());
        let stdout = child
            .stdout
            .take()
            .unwrap_or_else(|| panic!("bridge stdout"));
        let (sender, frames) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if sender.send(ok(line)).is_err() {
                    return;
                }
            }
        });
        Bridge {
            stdin: child.stdin.take(),
            child,
            frames,
            stderr,
        }
    }

    /// A bridge that has already completed one ordinary tool call. Without it a
    /// bridge that never starts would satisfy every rejection below.
    fn ready(&self) -> Bridge {
        let mut bridge = self.bridge(&self.agent());
        bridge.send(&self.call(1, "read", json!({"file_path": "control.txt"})));
        let reply = bridge.result(1);
        assert_eq!(reply["output"], "control", "{reply}");
        bridge
    }

    /// The host always proposes its own directory, as jcode does by default.
    fn call(&self, id: u64, name: &str, input: Value) -> Value {
        let mut call = json!({
            "type": "call", "id": id, "name": name,
            "session_id": "session", "message_id": "message",
            "tool_call_id": format!("tool-call-{id}"),
            "working_dir": self.host(""),
        });
        call["input"] = input;
        call
    }
}

fn result(fields: Value) -> Value {
    let Value::Object(mut frame) = fields else {
        panic!("result fields must be an object");
    };
    frame.insert("type".into(), "result".into());
    frame.insert("id".into(), "@ID@".into());
    Value::Object(frame)
}

fn is_error(frame: &Value) -> bool {
    frame["error"]
        .as_str()
        .is_some_and(|error| !error.is_empty())
        || frame["outcome"]["exit_code"]
            .as_i64()
            .is_some_and(|code| code != 0)
}

struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<String>,
    stderr: PathBuf,
}

impl Bridge {
    fn stderr(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn send(&mut self, frame: &Value) {
        let stdin = self
            .stdin
            .as_mut()
            .unwrap_or_else(|| panic!("bridge stdin is closed"));
        if let Err(error) = writeln!(stdin, "{frame}").and_then(|()| stdin.flush()) {
            panic!("bridge stopped reading: {error}\n{}", self.stderr());
        }
    }

    /// The next frame, or `None` once the bridge closed its output.
    fn next(&self, limit: Duration) -> Option<Value> {
        match self.frames.recv_timeout(limit) {
            Ok(line) => Some(
                serde_json::from_str(&line)
                    .unwrap_or_else(|error| panic!("bridge wrote a non-JSON line: {error}")),
            ),
            Err(RecvTimeoutError::Disconnected) => None,
            Err(RecvTimeoutError::Timeout) => {
                panic!("bridge did not answer or close in {limit:?}")
            }
        }
    }

    /// The final frame for `id`, skipping any streamed output before it.
    fn outcome(&self, id: u64) -> Option<Value> {
        loop {
            let frame = self.next(LIMIT)?;
            if frame["type"] != "output_chunk" {
                assert_eq!(frame["id"], id, "{frame}");
                return Some(frame);
            }
        }
    }

    fn result(&self, id: u64) -> Value {
        let frame = self
            .outcome(id)
            .unwrap_or_else(|| panic!("bridge closed before answering {id}\n{}", self.stderr()));
        assert_eq!(frame["type"], "result", "{frame}");
        assert!(!is_error(&frame), "{frame}");
        frame
    }

    fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = ok(self.child.try_wait()) {
                return status;
            }
            assert!(Instant::now() < deadline, "bridge did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The bridge must fail the connection while the host side is still open,
    /// without passing the refused data on or reporting the call as a success.
    fn assert_cut(&mut self, case: &str) {
        while let Some(frame) = self.next(LIMIT) {
            assert!(
                !frame.to_string().contains(HOSTILE),
                "{case}: refused data reached the host"
            );
            assert!(
                frame["type"] == "output_chunk" || is_error(&frame),
                "{case}: the call was reported as a success"
            );
        }
        assert!(
            !self.exit().success(),
            "{case}: the bridge reported success"
        );
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        // Closing stdin first lets the guest side stop on its own.
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn every_workspace_tool_reaches_the_guest_in_the_guest_directory() {
    let fixture = Fixture::new();
    let calls = [
        ("read", json!({"file_path": "a.txt"})),
        ("write", json!({"file_path": "a.txt", "content": "text"})),
        (
            "edit",
            json!({"file_path": "a.txt", "edits": [{"old_string": "a", "new_string": "b"}]}),
        ),
        ("apply_patch", json!({"patch_text": "*** Begin Patch"})),
        ("agentgrep", json!({"query": "needle"})),
    ];
    let mut bridge = fixture.ready();
    for (index, (name, input)) in calls.iter().enumerate() {
        fixture.reply(
            index + 2,
            &[result(json!({"output": format!("guest {name}")}))],
        );
        let id = 40 + index as u64;
        bridge.send(&fixture.call(id, name, input.clone()));
        assert_eq!(bridge.result(id)["output"], format!("guest {name}"));
    }
    // Bash success also depends on confirming that guest processes stopped.
    bridge.send(&fixture.call(90, "bash", json!({"command": "true"})));

    let requests = fixture.wait_for_requests(calls.len() + 2);
    let seen: Vec<_> = requests[1..]
        .iter()
        .map(|call| call["name"].as_str())
        .collect();
    let expected = ["read", "write", "edit", "apply_patch", "agentgrep", "bash"];
    assert_eq!(seen, expected.map(Some));
    for (request, (_, input)) in requests[1..].iter().zip(&calls) {
        assert_eq!(&request["input"], input);
    }
    for request in &requests {
        assert_eq!(
            request["working_dir"],
            json!(fixture.workdir()),
            "{request}"
        );
    }
}

#[test]
fn cancel_reaches_the_guest_for_the_call_it_belongs_to() {
    let fixture = Fixture::new();
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "agentgrep", json!({"query": "slow"})));
    fixture.wait_for_requests(2);
    bridge.send(&json!({"type": "cancel", "id": 2}));
    let requests = fixture.wait_for_requests(3);
    assert_eq!(requests[2]["type"], "cancel");
    assert_eq!(requests[2]["id"], requests[1]["id"]);
}

#[test]
fn host_messages_outside_the_contract_get_an_error_and_never_reach_the_guest() {
    let mut attached = Fixture::new().call(7, "read", json!({"file_path": "a.txt"}));
    attached["attachments"] = json!([{"path": "/etc/hosts"}]);
    let messages = [
        (
            "inference",
            json!({"type": "infer", "id": 7, "binding": "b", "messages": [], "tools": [], "system": ""}),
        ),
        (
            "inference receipt",
            json!({"type": "infer_receipt", "id": 7, "request_id": "r", "content": "", "is_error": false}),
        ),
        (
            "hook",
            json!({"type": "run_hook", "id": 7, "command": "true", "stdin_json": "{}", "working_dir": null, "timeout_ms": 1000}),
        ),
        (
            "tool outside the list",
            Fixture::new().call(7, "webfetch", json!({"url": "https://example.invalid"})),
        ),
        (
            "unknown message",
            json!({"type": "future_message", "id": 7}),
        ),
        ("host file attachment", attached),
    ];
    for (case, message) in messages {
        let fixture = Fixture::new();
        let mut bridge = fixture.ready();
        bridge.send(&message);
        let reply = bridge
            .next(LIMIT)
            .unwrap_or_else(|| panic!("{case}: closed without an error reply"));
        assert_eq!(reply["id"], 7, "{case}: {reply}");
        assert!(is_error(&reply), "{case}: {reply}");
        bridge.stdin.take();
        bridge.exit();
        assert_eq!(fixture.requests().len(), 1, "{case} reached the guest");
    }
}

#[test]
fn host_environment_credentials_and_paths_never_enter_the_guest() {
    let fixture = Fixture::new();
    fixture.reply(
        2,
        &[json!({"type": "env_info", "id": "@ID@", "info": {
            "os": "linux", "arch": "aarch64", "hostname": "guest",
            "working_dir": fixture.workdir(), "git_branch": "main",
        }})],
    );
    // Record every byte the bridge sends before the guest agent sees it.
    let mut command: Vec<OsString> = vec![
        "/bin/sh".into(),
        "-c".into(),
        "tap=$1; shift; /usr/bin/tee \"$tap\" | \"$@\"".into(),
        "sh".into(),
        fixture.guest("tunnel-in").into(),
    ];
    command.extend(fixture.agent());
    let mut bridge = fixture.bridge(&command);
    bridge.send(&fixture.call(1, "read", json!({"file_path": "control.txt"})));
    bridge.result(1);
    bridge.send(&json!({"type": "probe_env", "id": 2, "working_dir": fixture.host("")}));
    let info = bridge
        .outcome(2)
        .unwrap_or_else(|| panic!("no environment reply\n{}", bridge.stderr()));
    assert_eq!(info["type"], "env_info", "{info}");
    assert_eq!(info["info"]["os"], "linux");

    for name in ["worker-env", "worker-args", "requests", "tunnel-in"] {
        let bytes = ok(fs::read(fixture.guest(name)));
        assert!(!bytes.is_empty(), "{name} was not observed");
        let text = String::from_utf8_lossy(&bytes);
        for canary in [HOST_ENV, HOST_CREDENTIAL, HOST_FILE, HOST_DIR] {
            assert!(!text.contains(canary), "{canary} found in {name}");
        }
    }
}

#[test]
fn bash_runs_in_the_foreground_for_at_most_ten_minutes() {
    for (input, expected) in [
        (json!({"command": "true", "timeout": 3_600_000}), None),
        (
            json!({"command": "true", "timeout": 500, "run_in_background": true}),
            Some(500),
        ),
    ] {
        let fixture = Fixture::new();
        let mut bridge = fixture.ready();
        bridge.send(&fixture.call(2, "bash", input));
        let forwarded = &fixture.wait_for_requests(2)[1]["input"];
        let timeout = forwarded["timeout"]
            .as_u64()
            .unwrap_or_else(|| panic!("no effective timeout: {forwarded}"));
        assert!((1..=MAX_BASH_MS).contains(&timeout), "{forwarded}");
        assert!(expected.is_none_or(|expected| expected == timeout));
        assert_eq!(forwarded["run_in_background"], false, "{forwarded}");
    }
}

#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the guest agent confirms stopped processes on Linux"
)]
fn bash_succeeds_once_no_guest_work_is_left() {
    let fixture = Fixture::new();
    fixture.reply(2, &[result(json!({"output": "finished"}))]);
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "bash", json!({"command": "true"})));
    assert_eq!(bridge.result(2)["output"], "finished");
}

/// The agent cannot tell the processes of open calls apart, so a finished call is
/// answered only once a sibling's call is over too. A step's status poll has 60
/// seconds, and a model's Bash up to ten minutes. This is why admission refuses a
/// prompt in a parallel block. When it no longer holds, that refusal can go.
#[test]
fn a_finished_call_waits_for_a_siblings_open_bash() {
    let fixture = Fixture::new();
    ok(fs::write(
        fixture.guest("hook-2"),
        "(until [ -f \"$dir/release\" ]; do sleep 0.05; done\n\
         printf '{\"type\":\"result\",\"id\":%s,\"output\":\"sibling\"}\\n' \"$id\") &\n",
    ));
    fixture.reply(3, &[result(json!({"output": "polled"}))]);
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "bash", json!({"command": "a long build"})));
    fixture.wait_for_requests(2);
    bridge.send(&fixture.call(3, "bash", json!({"command": "poll"})));
    fixture.wait_for_requests(3);
    assert_eq!(
        bridge.frames.recv_timeout(Duration::from_secs(2)),
        Err(RecvTimeoutError::Timeout),
        "the poll was answered beside an open call"
    );
    ok(fs::write(fixture.guest("release"), ""));
    assert_eq!(bridge.result(3)["output"], "polled");
    assert_eq!(bridge.result(2)["output"], "sibling");
}

/// A worker reply says nothing about processes that outlived it. The guest agent
/// must stop them before it passes the success on.
#[test]
fn bash_succeeds_only_after_its_detached_descendant_is_stopped() {
    let fixture = Fixture::new();
    ok(fs::write(
        fixture.guest("survivor.sh"),
        "echo $$ > \"$1/survivor-pid\"\nsleep 10\necho late > \"$1/late-effect\"\nsleep 30\n",
    ));
    ok(fs::write(
        fixture.guest("hook-2"),
        "detach=nohup\n\
         if command -v setsid >/dev/null; then detach=setsid; fi\n\
         ($detach sh \"$dir/survivor.sh\" \"$dir\" </dev/null >/dev/null 2>&1 &)\n\
         until [ -s \"$dir/survivor-pid\" ]; do sleep 0.05; done\n",
    ));
    fixture.reply(2, &[result(json!({"output": "finished"}))]);
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "bash", json!({"command": "detach"})));
    let succeeded = bridge.outcome(2).is_some_and(|frame| !is_error(&frame));
    let pid = ok(fs::read_to_string(fixture.guest("survivor-pid")));
    let state = ok(Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output());
    let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
    let running = !state.is_empty() && !state.starts_with('Z');
    if running {
        // Never leave the fixture's own process behind, whatever the verdict.
        let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    }
    assert!(succeeded, "Bash failed\n{}", bridge.stderr());
    assert!(!running, "the descendant was still running ({state})");
    assert!(
        !fixture.guest("late-effect").exists(),
        "the descendant ran on before Bash was answered"
    );
}

/// Linux reports a process as a zombie once its main thread exited, even while
/// its other threads still run.
#[cfg(target_os = "linux")]
#[test]
fn bash_succeeds_only_after_threads_without_their_main_thread_are_stopped() {
    let fixture = Fixture::new();
    ok(fs::write(
        fixture.guest("leaderless.py"),
        r#"import ctypes, os, sys, threading, time

def run_on():
    while open(f"/proc/{os.getpid()}/stat").read().rsplit(")", 1)[1].split()[0] != "Z":
        time.sleep(0.01)
    with open(sys.argv[1] + "/leaderless-pid", "w") as file:
        file.write(str(os.getpid()))
    time.sleep(3)
    open(sys.argv[1] + "/late-effect", "w").close()
    time.sleep(30)

threading.Thread(target=run_on).start()
# The raw system call ends only the main thread.
ctypes.CDLL(None).syscall({"x86_64": 60, "aarch64": 93}[os.uname().machine], 0)
"#,
    ));
    ok(fs::write(
        fixture.guest("hook-2"),
        "python3 \"$dir/leaderless.py\" \"$dir\" </dev/null >/dev/null 2>&1 &\n\
         until [ -s \"$dir/leaderless-pid\" ]; do sleep 0.05; done\n",
    ));
    fixture.reply(2, &[result(json!({"output": "finished"}))]);
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "bash", json!({"command": "threads"})));
    let succeeded = bridge.outcome(2).is_some_and(|frame| !is_error(&frame));
    let pid = ok(fs::read_to_string(fixture.guest("leaderless-pid")));
    // A dead main thread stays listed until its parent collects the process.
    let threads = fs::read_dir(format!("/proc/{pid}/task")).map_or(0, Iterator::count);
    std::thread::sleep(Duration::from_secs(4));
    let late = fixture.guest("late-effect").exists();
    if threads > 1 {
        // Never leave the fixture's own process behind, whatever the verdict.
        let _ = Command::new("kill").args(["-KILL", &pid]).status();
    }
    assert!(succeeded, "Bash failed\n{}", bridge.stderr());
    assert!(threads <= 1, "{threads} threads were left");
    assert!(!late, "a thread ran on after Bash succeeded");
}

#[test]
fn a_lost_reply_fails_without_a_replay_or_a_host_run() {
    let fixture = Fixture::new();
    ok(fs::write(fixture.guest("hook-2"), "exit 0\n"));
    let host_effect = fixture.host("effect");
    let mut bridge = fixture.ready();
    let command = format!("touch '{}'", host_effect.display());
    bridge.send(&fixture.call(2, "bash", json!({"command": command})));
    bridge.assert_cut("lost reply");
    assert_eq!(fixture.requests().len(), 2, "the call was sent again");
    let starts = ok(fs::read_to_string(fixture.guest("starts")));
    assert_eq!(starts.lines().count(), 1, "the worker was started again");
    assert!(!host_effect.exists(), "the call ran on the host");
}

#[test]
fn an_unavailable_worker_fails_without_a_host_run() {
    drop(Fixture::new().ready());
    let fixture = Fixture::new();
    ok(fs::remove_file(fixture.guest("jcode")));
    let host_effect = fixture.host("effect");
    let mut bridge = fixture.bridge(&fixture.agent());
    let command = format!("touch '{}'", host_effect.display());
    let call = fixture.call(1, "bash", json!({"command": command}));
    // The bridge may already have failed, so a closed pipe is acceptable here.
    if let Some(stdin) = bridge.stdin.as_mut() {
        let _ = writeln!(stdin, "{call}");
    }
    bridge.assert_cut("unavailable worker");
    assert!(!host_effect.exists(), "the call ran on the host");
}

#[test]
fn guest_frames_outside_the_contract_cut_the_connection() {
    let frames = [
        (
            "unknown ID",
            json!({"type": "result", "id": 999_999, "output": HOSTILE}).to_string(),
        ),
        (
            "inference callback",
            json!({"type": "infer_callback", "id": "@ID@", "request_id": HOSTILE, "tool_name": "bash", "input": {}})
                .to_string(),
        ),
        (
            "hook result",
            json!({"type": "hook_result", "id": "@ID@", "outcome": {"exit_code": 0, "stdout": HOSTILE, "stderr": "", "timed_out": false}})
                .to_string(),
        ),
        (
            "environment reply to a tool call",
            json!({"type": "env_info", "id": "@ID@", "info": {"os": HOSTILE, "arch": "", "hostname": null, "working_dir": null, "git_branch": null}})
                .to_string(),
        ),
        (
            "output chunk for an unknown ID",
            json!({"type": "output_chunk", "id": 999_999, "stream": "stdout", "data": HOSTILE})
                .to_string(),
        ),
        (
            "unknown type",
            json!({"type": "future_frame", "id": "@ID@", "data": HOSTILE}).to_string(),
        ),
        (
            "unsupported result data",
            result(json!({"output": "", "files": [{"name": "a", "data": HOSTILE}]})).to_string(),
        ),
        ("malformed JSON", format!("{{\"type\":\"result\",{HOSTILE}")),
    ];
    for (case, frame) in frames {
        let fixture = Fixture::new();
        fixture.raw_reply(2, &frame);
        let mut bridge = fixture.ready();
        bridge.send(&fixture.call(2, "read", json!({"file_path": "a.txt"})));
        bridge.assert_cut(case);
    }
}

#[test]
fn a_tool_result_cannot_answer_an_environment_probe() {
    let fixture = Fixture::new();
    fixture.reply(2, &[result(json!({"output": HOSTILE}))]);
    let mut bridge = fixture.ready();
    bridge.send(&json!({"type": "probe_env", "id": 2, "working_dir": null}));
    bridge.assert_cut("result for a probe");
}

#[test]
fn a_call_accepts_only_one_result() {
    let fixture = Fixture::new();
    fixture.reply(
        2,
        &[
            result(json!({"output": "first"})),
            result(json!({"output": HOSTILE})),
        ],
    );
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "read", json!({"file_path": "a.txt"})));
    assert_eq!(bridge.result(2)["output"], "first");
    bridge.assert_cut("second result");
}

#[test]
fn a_malformed_tunnel_cuts_the_connection_without_waiting_for_its_claimed_length() {
    drop(Fixture::new().ready());
    let fixture = Fixture::new();
    // All-ones bytes claim an absurd length in any length-prefixed framing. The
    // stream then stays open, so waiting for the claimed payload would hang.
    let script = "i=0; while [ $i -lt 64 ]; do printf '\\377'; i=$((i + 1)); done; exec sleep 60";
    let mut bridge = fixture.bridge(&["/bin/sh", "-c", script].map(OsString::from));
    bridge.assert_cut("malformed tunnel");
}

#[test]
fn a_silent_guest_cannot_hold_an_environment_probe_open() {
    drop(Fixture::new().ready());
    let fixture = Fixture::new();
    let mut bridge = fixture.bridge(&["/bin/sleep", "120"].map(OsString::from));
    bridge.send(&json!({"type": "probe_env", "id": 1, "working_dir": null}));
    // jcode itself abandons this probe after 15 seconds.
    let reply = bridge.next(Duration::from_secs(30));
    assert!(reply.is_none_or(|frame| is_error(&frame)));
}

#[test]
fn an_allowed_image_reaches_the_host_unchanged() {
    let fixture = Fixture::new();
    let image = json!({"media_type": "image/png", "data": PNG});
    fixture.reply(2, &[result(json!({"output": "image", "images": [image]}))]);
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "read", json!({"file_path": "pixel.png"})));
    let reply = bridge.result(2);
    assert_eq!(reply["images"].as_array().map(Vec::len), Some(1));
    assert_eq!(reply["images"][0]["media_type"], "image/png");
    assert_eq!(reply["images"][0]["data"], PNG);
}

/// Each count and size case breaks only the limit it names and still fits in one
/// tunnel frame.
#[test]
fn images_outside_the_type_count_and_size_limits_cut_the_connection() {
    let png = |bytes: usize| {
        let mut data = ok(STANDARD.decode(PNG));
        data.resize(bytes.max(data.len()), 0);
        json!({"media_type": "image/png", "data": STANDARD.encode(data)})
    };
    let cases = [
        (
            "SVG",
            vec![json!({"media_type": "image/svg+xml", "data": PNG})],
        ),
        (
            "HTML",
            vec![json!({"media_type": "text/html", "data": PNG})],
        ),
        (
            "invalid base64",
            vec![json!({"media_type": "image/png", "data": "not base64!"})],
        ),
        ("image count", vec![png(0); 4096]),
        ("single image size", vec![png(32 * MIB)]),
        ("total image size", vec![png(17 * MIB); 2]),
    ];
    for (case, images) in cases {
        let fixture = Fixture::new();
        fixture.reply(2, &[result(json!({"output": "image", "images": images}))]);
        let mut bridge = fixture.ready();
        bridge.send(&fixture.call(2, "read", json!({"file_path": "pixel.png"})));
        bridge.assert_cut(case);
    }
}

/// Terminal text with CSI, OSC and single-byte C1 sequences around plain text.
const STYLED: &str = "before\u{1b}[31m\u{1b}]0;owned\u{7}\u{9b}2Jafter";

fn assert_plain(value: &Value) {
    match value {
        Value::String(text) => assert!(
            !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r')),
            "terminal control sequence survived: {text:?}"
        ),
        Value::Array(items) => items.iter().for_each(assert_plain),
        Value::Object(fields) => fields.values().for_each(assert_plain),
        _ => {}
    }
}

#[test]
fn guest_text_loses_terminal_control_sequences_and_keeps_its_content() {
    let fixture = Fixture::new();
    fixture.reply(
        2,
        &[
            json!({"type": "output_chunk", "id": "@ID@", "stream": "stdout", "data": STYLED}),
            result(json!({"output": format!("{STYLED}\nnext\tcell"), "title": STYLED})),
        ],
    );
    fixture.reply(
        3,
        &[json!({"type": "env_info", "id": "@ID@", "info": {
            "os": STYLED, "arch": STYLED, "hostname": STYLED,
            "working_dir": STYLED, "git_branch": STYLED,
        }})],
    );
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "read", json!({"file_path": "a.txt"})));
    let reply = loop {
        let frame = bridge
            .next(LIMIT)
            .unwrap_or_else(|| panic!("no result\n{}", bridge.stderr()));
        assert_plain(&frame);
        if frame["type"] == "result" {
            break frame;
        }
    };
    let output = reply["output"].as_str().unwrap_or_default();
    assert!(output.starts_with("before"), "{output:?}");
    assert!(output.ends_with("after\nnext\tcell"), "{output:?}");

    bridge.send(&json!({"type": "probe_env", "id": 3, "working_dir": null}));
    let info = bridge
        .outcome(3)
        .unwrap_or_else(|| panic!("no environment reply\n{}", bridge.stderr()));
    assert_eq!(info["type"], "env_info", "{info}");
    assert_plain(&info);
}

/// Truncating and cutting the connection both bound what the host receives.
#[test]
fn oversized_guest_text_never_reaches_the_host_in_full() {
    let long = |bytes| "A".repeat(bytes);
    let info = json!({"os": "linux", "arch": "aarch64", "hostname": long(MIB), "working_dir": null, "git_branch": null});
    let cases = [
        (
            "output",
            32 * MIB,
            result(json!({"output": long(32 * MIB)})),
        ),
        (
            "title",
            MIB,
            result(json!({"output": "", "title": long(MIB)})),
        ),
        (
            "hostname",
            MIB,
            json!({"type": "env_info", "id": "@ID@", "info": info}),
        ),
    ];
    for (case, sent, frame) in cases {
        let fixture = Fixture::new();
        let request = if frame["type"] == "env_info" {
            json!({"type": "probe_env", "id": 2, "working_dir": null})
        } else {
            fixture.call(2, "read", json!({"file_path": "a.txt"}))
        };
        fixture.reply(2, &[frame]);
        let mut bridge = fixture.ready();
        bridge.send(&request);
        let received = bridge.outcome(2).map_or(0, |frame| frame.to_string().len());
        assert!(received < sent, "{case} passed in full: {received} bytes");
    }
}

/// The lowercase response head to one proxy request on its own connection.
fn response_head(proxy: std::net::SocketAddr, request: &str) -> String {
    use std::io::Read as _;

    let mut client = ok(std::net::TcpStream::connect(proxy));
    ok(client.set_read_timeout(Some(LIMIT)));
    ok(client.write_all(request.as_bytes()));
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        ok(client.read_exact(&mut byte));
        head.push(byte[0]);
    }
    String::from_utf8_lossy(&head).to_ascii_lowercase()
}

/// Tools find the proxy and its certificate through the environment that the
/// guest agent gives the worker. The refusals here come before DNS, so this
/// needs no network. `microvm_proxy.rs` covers what the relay lets through.
#[test]
fn guest_programs_get_a_loopback_proxy_that_is_decided_on_the_host() {
    use std::net::{Ipv6Addr, SocketAddr, TcpStream, UdpSocket};

    let fixture = Fixture::new();
    // Record every byte the bridge sends to the guest agent.
    let mut command: Vec<OsString> = vec![
        "/bin/sh".into(),
        "-c".into(),
        "tap=$1; shift; /usr/bin/tee \"$tap\" | \"$@\"".into(),
        "sh".into(),
        fixture.guest("tunnel-in").into(),
    ];
    command.extend(fixture.agent());
    let options = ["--no-default-domains", "--allow", "allowed.example"];
    let mut bridge = fixture.bridge_with(&options, &command);
    bridge.send(&fixture.call(1, "read", json!({"file_path": "control.txt"})));
    bridge.result(1);

    let environment = ok(fs::read_to_string(fixture.guest("worker-env")));
    let variables: Vec<_> = environment
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    let proxy = |name: &str| -> SocketAddr {
        let url = variables
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| panic!("the worker has no {name}"))
            .1;
        let address = url.strip_prefix("http://").unwrap_or(url);
        ok(address.trim_end_matches('/').parse())
    };
    let address = proxy("http_proxy");
    assert_eq!(address, proxy("https_proxy"));
    assert_eq!(address.ip().to_string(), "127.0.0.1");

    // A wildcard listener would also answer on the guest's other addresses.
    let mut others = vec![SocketAddr::from((Ipv6Addr::LOCALHOST, address.port()))];
    if cfg!(target_os = "linux") {
        others.push(SocketAddr::from(([127, 0, 0, 2], address.port())));
    }
    // Connecting a UDP socket only selects a route. It sends nothing.
    let routed = UdpSocket::bind(("0.0.0.0", 0)).and_then(|socket| {
        socket.connect(("192.0.2.1", 9))?;
        socket.local_addr()
    });
    others.extend(routed.map(|local| SocketAddr::new(local.ip(), address.port())));
    for other in others {
        assert!(
            TcpStream::connect_timeout(&other, Duration::from_secs(2)).is_err(),
            "the proxy also listens on {other}"
        );
    }

    let certificates: Vec<String> = variables
        .iter()
        .filter(|(_, value)| value.starts_with('/'))
        .filter_map(|(_, value)| fs::read_to_string(value).ok())
        .filter(|text| text.contains("-----BEGIN CERTIFICATE-----"))
        .collect();
    assert!(!certificates.is_empty(), "the worker has no CA certificate");
    let received = ok(fs::read(fixture.guest("tunnel-in")));
    for text in certificates
        .iter()
        .map(String::as_str)
        .chain([&*String::from_utf8_lossy(&received)])
    {
        assert!(!text.contains("PRIVATE KEY"), "the guest got a private key");
    }

    // Package managers open several connections, and some of them stay idle.
    let _idle = ok(TcpStream::connect(address));
    for (request, reason) in [
        (
            "GET http://unknown.example/ HTTP/1.1\r\nHost: unknown.example\r\n\r\n",
            "not_allowed",
        ),
        (
            "CONNECT unknown.example:443 HTTP/1.1\r\nHost: unknown.example:443\r\n\r\n",
            "not_allowed",
        ),
        (
            "CONNECT 127.0.0.1:443 HTTP/1.1\r\nHost: 127.0.0.1:443\r\n\r\n",
            "private_address",
        ),
        (
            "POST http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n\
             Content-Length: 2\r\n\r\nno",
            "write_not_allowed",
        ),
    ] {
        let head = response_head(address, request);
        assert!(head.starts_with("http/1.1 403 "), "{request}: {head}");
        assert!(
            head.contains(&format!("\r\nx-deny-reason: {reason}\r\n")),
            "{request}: {head}"
        );
    }

    // The relay and the tools share one stream, and both still work.
    fixture.reply(2, &[result(json!({"output": "still served"}))]);
    bridge.send(&fixture.call(2, "read", json!({"file_path": "a.txt"})));
    assert_eq!(bridge.result(2)["output"], "still served");
}

#[test]
fn guest_metadata_never_makes_the_bridge_open_a_host_file() {
    let fixture = Fixture::new();
    // Opening a FIFO without a writer blocks, so an open cannot go unnoticed.
    let fifo = fixture.host("fifo");
    assert!(ok(Command::new("mkfifo").arg(&fifo).status()).success());
    fixture.reply(
        2,
        &[result(json!({
            "output": "edited",
            "title": fifo,
            "metadata": {"file_path": fifo, "path": fifo, "diff": "-a\n+b\n", "images": [{"path": fifo}]},
        }))],
    );
    fixture.reply(
        3,
        &[result(json!({
            "output": "edited",
            "metadata": {"file_path": fixture.host("secret.txt")},
        }))],
    );
    let mut bridge = fixture.ready();
    for id in [2, 3] {
        bridge.send(&fixture.call(id, "edit", json!({"file_path": "a.txt", "edits": []})));
        let reply = bridge.result(id);
        assert_eq!(reply["output"], "edited");
        assert!(!reply.to_string().contains(HOST_FILE), "{reply}");
    }
}

/// A cancelled Bash's command may already be running and never answers. The
/// worker drops the call, so only the guest agent can stop what it started.
#[test]
fn cancelling_a_bash_stops_the_command_it_started() {
    let fixture = Fixture::new();
    ok(fs::write(
        fixture.guest("cancel-me.sh"),
        "echo $$ > \"$1/cancel-me-pid\"\nsleep 60\n",
    ));
    ok(fs::write(
        fixture.guest("hook-2"),
        "sh \"$dir/cancel-me.sh\" \"$dir\" </dev/null >/dev/null 2>&1 &\n\
         until [ -s \"$dir/cancel-me-pid\" ]; do sleep 0.05; done\n",
    ));
    let mut bridge = fixture.ready();
    bridge.send(&fixture.call(2, "bash", json!({"command": "sleep 60"})));
    fixture.wait_for_requests(2);
    bridge.send(&json!({"type": "cancel", "id": 2}));
    fixture.wait_for_requests(3);
    let pid = ok(fs::read_to_string(fixture.guest("cancel-me-pid")));
    let deadline = Instant::now() + LIMIT;
    let stopped = loop {
        let state = ok(Command::new("ps")
            .args(["-o", "stat=", "-p", pid.trim()])
            .output());
        let state = String::from_utf8_lossy(&state.stdout).trim().to_owned();
        if state.is_empty() || state.starts_with('Z') {
            break true;
        }
        if Instant::now() >= deadline {
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        stopped,
        "the cancelled command was still running\n{}",
        bridge.stderr()
    );
}

/// The guest's own error reaches the bridge's stderr while the bridge still runs.
#[test]
fn guest_diagnostics_reach_the_bridge_before_it_exits() {
    let fixture = Fixture::new();
    let mut command: OsString = "echo boom >&2; exit 1; echo should-not-print".into();
    for part in fixture.agent() {
        command.push(" ");
        command.push(part);
    }
    let bridge = fixture.bridge(&["sh".into(), "-c".into(), command].map(OsString::from));
    let deadline = Instant::now() + LIMIT;
    loop {
        let stderr = bridge.stderr();
        if stderr.contains("cruise: guest: boom") {
            assert!(!stderr.contains("should-not-print"));
            break;
        }
        assert!(
            !stderr.contains("should-not-print"),
            "the truncated tail lost the first error"
        );
        assert!(
            Instant::now() < deadline,
            "guest diagnostics lost: {stderr}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn sigterm_is_a_normal_close_that_waits_for_the_guest_to_confirm_its_stop() {
    let fixture = Fixture::new();
    let mut bridge = fixture.ready();
    // jcode ends a turn by signalling the process group that holds the bridge.
    let signalled = Command::new("kill")
        .args(["-TERM", &bridge.child.id().to_string()])
        .status();
    assert!(ok(signalled).success());
    let status = bridge.exit();
    assert!(
        status.success(),
        "SIGTERM ended the bridge without the guest's confirmation: {status:?}\n{}",
        bridge.stderr()
    );
}

/// A worker that really executes: request N runs the shell script `cmd-N`.
/// The guest agent's reaping can then be tested against real processes.
const EXECUTING_WORKER: &str = r#"#!/bin/sh
case " $* " in
  *" server exec-worker "*) ;;
  *) echo 'jcode v1.11.7 (632b29e76)'; exit 0 ;;
esac
dir=${0%/*}
n=0
while IFS= read -r frame; do
  n=$((n + 1))
  id=$(printf '%s\n' "$frame" | sed -n 's/^.*"id": *\([0-9][0-9]*\).*$/\1/p')
  if [ -f "$dir/cmd-$n" ]; then
    sh "$dir/cmd-$n" >"$dir/out-$n" 2>"$dir/err-$n"
  fi
  printf '{"type":"result","id":%s,"output":"","error":null}\n' "$id"
done
"#;

/// The guest agent's per-call cleanup spares the driver's tracked detached
/// jobs and kills anything else a call detached. Runs the real agent against
/// real processes: the first call detaches a job with the token in its
/// environment and a stray without one; by the time its result is released
/// the cleanup has run, and the second call records what survived. The
/// agent's own teardown must then kill the tracked job too.
///
/// Only Linux reaps exactly: elsewhere orphans outside the worker's group are
/// not found, and the job scan reads `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn a_tracked_detached_job_survives_cleanup_and_the_agent_teardown_kills_it() {
    let fixture = Fixture::new();
    write_executable_script(&fixture.guest("jcode"), EXECUTING_WORKER);
    let jobdir = fixture.workdir().join("jobdir");
    let dir = jobdir.display();
    ok(fs::write(
        fixture.guest("cmd-1"),
        format!(
            "mkdir -p {dir}
setsid env CRUISE_JOB_TOKEN=regression-token sh -c 'echo $$ > {dir}/jobpgid; exec sleep 30' </dev/null >/dev/null 2>&1 &
setsid sh -c 'echo $$ > {dir}/straypgid; exec sleep 30' </dev/null >/dev/null 2>&1 &
for try in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do [ -s {dir}/jobpgid ] && [ -s {dir}/straypgid ] && break; sleep 0.2; done
"
        ),
    ));
    ok(fs::write(
        fixture.guest("cmd-2"),
        format!(
            "if kill -0 $(cat {dir}/jobpgid) 2>/dev/null; then echo alive > {dir}/jobstatus; else echo dead > {dir}/jobstatus; fi
if kill -0 $(cat {dir}/straypgid) 2>/dev/null; then echo alive > {dir}/straystatus; else echo dead > {dir}/straystatus; fi
"
        ),
    ));
    let mut bridge = fixture.bridge(&fixture.agent());
    bridge.send(&fixture.call(1, "bash", json!({"command": "start"})));
    bridge.result(1);
    bridge.send(&fixture.call(2, "bash", json!({"command": "check"})));
    bridge.result(2);
    assert_eq!(
        ok(fs::read_to_string(jobdir.join("jobstatus"))).trim(),
        "alive",
        "the tracked job must survive the per-call cleanup"
    );
    assert_eq!(
        ok(fs::read_to_string(jobdir.join("straystatus"))).trim(),
        "dead",
        "the untracked stray must not survive it"
    );
    // The agent's own teardown spares nothing: the tracked job dies with it.
    drop(bridge.stdin.take());
    bridge.exit();
    let jobpgid = ok(fs::read_to_string(jobdir.join("jobpgid")));
    // The agent process winds down after the bridge closes: the kill lands
    // within its stop timeout, not necessarily before the bridge exits.
    let deadline = Instant::now() + LIMIT;
    while process_is_live(jobpgid.trim()) {
        assert!(
            Instant::now() < deadline,
            "the agent teardown must kill the tracked job"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A zombie is dead: its pid persists only because the container's PID 1
/// never reaps it.
#[cfg(target_os = "linux")]
fn process_is_live(pid: &str) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    stat.split_whitespace().nth(2) != Some("Z")
}
