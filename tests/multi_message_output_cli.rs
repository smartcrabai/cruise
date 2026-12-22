#![cfg(unix)]

//! The text of a whole turn reaches artifacts and later prompts.
//!
//! Runs the built-in TDD `consolidate` step, unchanged, through the real CLI and
//! the jcode SDK wire protocol. The only jcode on PATH is this test executable,
//! which replays scripted turns made of several assistant messages.
use std::fs::{self, OpenOptions};
use std::io::{BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cruise::builtin_workflows::BUILTIN_WORKFLOWS;
use cruise::test_support::{init_git_repo, write_executable_script};
use jcode_sdk::api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ServerFrame, read_frame, write_frame,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const FLAG: &str = "CRUISE_TEST_MULTI_MESSAGE";
const FINDINGS: &str = "## Findings\n\n### REV-1 | major | src/queue.rs:88\n- claim: a full queue drops the newest job\n";
const NARRATION: &str = "I re-checked every finding against the current files.";
/// The observed closing message: it confirms the report and contains none of it.
const CLOSING: &str = "The worklist report was delivered and recorded as complete. The apply step can now work through the listed items in order without any further input.";
const WORKLIST: &str = "# Consolidated Findings

## Worklist

### W1 | critical | src/queue.rs:88
- contributing findings: REV-1, PLAN-2
- repro: `cargo test --lib queue::tests::full_queue_keeps_newest`
- exact minimal change: return `QueueFull` from `push` instead of overwriting the tail slot.
- verification owed: `cargo test --lib queue`

### W2 | major | src/session/store.rs:214
- contributing findings: REV-3
- repro: `cargo test --test session_store`
- exact minimal change: fsync the directory after the atomic rename.
- verification owed: `cargo test --test session_store`

### W3 | major | src/cli.rs:47
- contributing findings: WIRE-1
- repro: `cargo run -- list --limit 5`
- exact minimal change: pass the parsed `--limit` value to `list::run`.
- verification owed: `cargo test --test list_cli`

### W4 | minor | src/retry.rs:19
- contributing findings: SIMP-2
- repro: none
- exact minimal change: replace the hand-written clamp with `Duration::min`.
- verification owed: `cargo test --lib retry`

### W5 | minor | docs/usage.md:31
- contributing findings: DOC-1
- repro: none
- exact minimal change: document the `--limit` default of 20.
- verification owed: none

## Dropped

- `SIMP-1` - reason: below bar - the helper has two callers

## Unavailable sources

- none";
const EMPTY: &str = "# Consolidated Findings\n\n## Worklist\n\nEMPTY WORKLIST\n\n## Dropped\n\n- none\n\n## Unavailable sources\n\n- none\n";

struct Run {
    ok: bool,
    output: String,
    /// Every prompt the backend received, in order.
    prompts: Vec<String>,
    /// The file the command produced: for `exec`, `analysis/worklist.md` as the
    /// step after `apply` saw it.
    saved: Option<String>,
}

fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

/// A one-reviewer `analyze`, the built-in `consolidate`, then a reader.
fn workflow() -> String {
    let tdd = BUILTIN_WORKFLOWS
        .iter()
        .find(|builtin| builtin.name == "tdd")
        .unwrap_or_else(|| panic!("missing builtin tdd"));
    let tdd: serde_yaml::Value =
        serde_yaml::from_str(tdd.yaml).unwrap_or_else(|error| panic!("{error}"));
    let mut workflow: serde_yaml::Value = serde_yaml::from_str(
        r#"
sdk: jcode
model: openai/main-model
max_retries: 1
steps:
  analyze:
    parallel:
      review:
        prompt: review
  consolidate: null
  apply:
    prompt: "APPLY\n{file:analysis/worklist.md}"
  save:
    command: 'cp "$(dirname "{plan}")/artifacts/analysis/worklist.md" saved-worklist.md'
"#,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    workflow["steps"]["consolidate"] =
        tdd["groups"]["verify-review"]["steps"]["consolidate"].clone();
    serde_yaml::to_string(&workflow).unwrap_or_else(|error| panic!("{error}"))
}

/// Run the workflow with one list of assistant messages per turn.
fn run(turns: &[&[&str]]) -> Run {
    run_cli(
        turns,
        &["exec", "--rate-limit-retries", "0"],
        "saved-worklist.md",
    )
}

/// Run `cruise <args> --config workflow.yaml task` and read `saved` afterwards.
fn run_cli(turns: &[&[&str]], args: &[&str], saved: &str) -> Run {
    // A short root also keeps SDK socket aliases below Unix path limits.
    let root = tempfile::Builder::new()
        .prefix("cm-")
        .tempdir()
        .unwrap_or_else(|error| panic!("{error}"));
    let path = |name: &str| root.path().join(name);
    let repo = path("repo");
    for dir in [&repo, &path("bin")] {
        fs::create_dir_all(dir).unwrap_or_else(|error| panic!("{error}"));
    }
    init_git_repo(&repo);
    write_executable_script(
        &path("bin/jcode"),
        &format!(
            "#!/bin/sh\n[ \"$2\" = api-bridge ] && [ \"$3\" = --api-socket ] || exit 91\nexport {FLAG}=1\nexport CRUISE_TEST_SOCKET=\"$4\"\nexec {} --ignored --exact fixture_jcode_runtime --nocapture >> {} 2>&1\n",
            quote(&std::env::current_exe().unwrap_or_else(|error| panic!("{error}"))),
            quote(&path("runtime-log"))
        ),
    );
    fs::write(path("turns"), json!(turns).to_string()).unwrap_or_else(|error| panic!("{error}"));
    fs::write(repo.join("workflow.yaml"), workflow()).unwrap_or_else(|error| panic!("{error}"));
    let (ok, output) = exec(&root, &repo, args);
    let read = |file: PathBuf| fs::read_to_string(file).ok();
    Run {
        ok,
        output: format!("{output}{}", read(path("runtime-log")).unwrap_or_default()),
        prompts: read(path("prompts"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}")))
            .collect(),
        saved: read(repo.join(saved)),
    }
}

fn exec(root: &TempDir, repo: &Path, args: &[&str]) -> (bool, String) {
    let path = |name: &str| root.path().join(name);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cruise"));
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if ["CRUISE_", "JCODE_", "ANTHROPIC_", "OPENAI_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            cmd.env_remove(key);
        }
    }
    let mut paths = vec![path("bin")];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let open = |name: &str| fs::File::create(path(name)).unwrap_or_else(|error| panic!("{error}"));
    let mut child = cmd
        .current_dir(repo)
        .env(
            "PATH",
            std::env::join_paths(paths).unwrap_or_else(|error| panic!("{error}")),
        )
        .env("HOME", path("home"))
        .env("USERPROFILE", path("home"))
        .env("XDG_CONFIG_HOME", path("config"))
        .env("XDG_DATA_HOME", path("data"))
        .env("XDG_STATE_HOME", path("state"))
        .env("JCODE_HOME", path("jcode"))
        .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
        .env("CRUISE_UI_LANGUAGE", "en")
        .env("GIT_CONFIG_COUNT", "0")
        .env("CRUISE_TEST_TURNS", path("turns"))
        .env("CRUISE_TEST_PROMPTS", path("prompts"))
        .args(args)
        .args(["--config", "workflow.yaml", "task"])
        .stdin(Stdio::null())
        .stdout(open("stdout"))
        .stderr(open("stderr"))
        .spawn()
        .unwrap_or_else(|error| panic!("{error}"));
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap_or_else(|error| panic!("{error}")) {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "CLI timed out: {}",
                fs::read_to_string(path("stderr")).unwrap_or_default()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let read = |name: &str| fs::read_to_string(path(name)).unwrap_or_default();
    (
        status.success(),
        format!("{}{}", read("stdout"), read("stderr")),
    )
}

#[test]
fn a_worklist_before_a_closing_message_reaches_the_artifact_and_apply() {
    let run = run(&[&[FINDINGS], &[NARRATION, WORKLIST, CLOSING], &["applied"]]);
    assert!(run.ok, "{}", run.output);
    assert_eq!(
        run.saved.as_deref(),
        Some(format!("{NARRATION}\n\n{WORKLIST}\n\n{CLOSING}").as_str())
    );
    let [_, consolidate, apply] = run.prompts.as_slice() else {
        panic!("{:?}\n{}", run.prompts, run.output);
    };
    assert!(consolidate.contains("REV-1 | major"), "{consolidate}");
    for item in ["W1 | critical", "W2 |", "W3 |", "W4 |", "W5 | minor"] {
        assert!(apply.contains(&format!("### {item}")), "{item}: {apply}");
    }
}

#[test]
fn an_empty_worklist_passes_and_a_single_message_is_saved_unchanged() {
    for report in [EMPTY, WORKLIST] {
        let run = run(&[&[FINDINGS], &[report], &["done"]]);
        assert!(run.ok, "{}", run.output);
        assert_eq!(run.prompts.len(), 3, "{}", run.output);
        assert_eq!(run.saved.as_deref(), Some(report));
    }
}

#[test]
fn a_report_without_a_worklist_is_retried_with_the_original_findings() {
    let run = run(&[&[FINDINGS], &[CLOSING], &[WORKLIST, CLOSING], &["applied"]]);
    assert!(run.ok, "{}", run.output);
    let [_, first, retry, apply] = run.prompts.as_slice() else {
        panic!("{:?}\n{}", run.prompts, run.output);
    };
    assert!(!first.contains("Quality gate failed"), "{first}");
    assert!(
        retry.contains("Quality gate failed")
            && retry.contains("neither a `## Worklist` section nor a line that starts with"),
        "{retry}"
    );
    // `{prev.output}` must still be the joined findings, not the rejected text:
    // a retry without them would find nothing and report an empty worklist.
    assert!(retry.contains("REV-1 | major"), "{retry}");
    assert!(!retry.contains(CLOSING), "{retry}");
    assert!(apply.contains("### W5 | minor"), "{apply}");
}

#[test]
fn a_report_that_never_has_a_worklist_fails_before_apply() {
    let run = run(&[&[FINDINGS], &[CLOSING], &[CLOSING], &["must not run"]]);
    assert!(!run.ok, "{}", run.output);
    assert_eq!(run.prompts.len(), 3, "{:?}", run.prompts);
    assert!(
        !run.prompts.iter().any(|prompt| prompt.contains("APPLY")),
        "{:?}",
        run.prompts
    );
    assert!(
        run.output.contains("report-check worklist"),
        "{}",
        run.output
    );
    assert_eq!(run.saved, None);
}

/// `workflow generate` parses the reply as raw YAML: only the final message of
/// a narrated turn is the reply, for the first attempt and for repairs.
#[test]
fn workflow_generation_reads_the_final_message_of_a_narrated_turn() {
    const LOOK: &str = "Let me look at the repository first.";
    const YAML: &str = "command: [cat]\nsteps:\n  build:\n    command: echo hi\n";
    let args = ["workflow", "generate", "--name", "ci"];
    for (turns, prompts) in [
        (&[&[LOOK, YAML][..]][..], 1),
        (&[&[LOOK, "steps: ["][..], &["Fixing it.", YAML][..]][..], 2),
    ] {
        let run = run_cli(turns, &args, ".cruise/ci.yaml");
        assert!(run.ok, "{}", run.output);
        assert_eq!(run.saved.as_deref(), Some(YAML));
        assert_eq!(run.prompts.len(), prompts, "{}", run.output);
        // The repair prompt quotes the rejected YAML, not the narration.
        assert!(
            !run.prompts.iter().any(|prompt| prompt.contains(LOOK)),
            "{:?}",
            run.prompts
        );
    }
}

fn event(value: Value) -> ApiEvent {
    serde_json::from_value(value).unwrap_or_else(|error| panic!("{error}"))
}

/// Record the prompt and return this turn's scripted messages.
fn next_turn(prompt: &str) -> Vec<String> {
    let file = |name: &str| {
        PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("missing {name}")))
    };
    let prompts = file("CRUISE_TEST_PROMPTS");
    let turn = fs::read_to_string(&prompts)
        .unwrap_or_default()
        .lines()
        .count();
    let mut record = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&prompts)
        .unwrap_or_else(|error| panic!("{error}"));
    writeln!(record, "{}", json!(prompt)).unwrap_or_else(|error| panic!("{error}"));
    let turns: Vec<Vec<String>> = serde_json::from_str(
        &fs::read_to_string(file("CRUISE_TEST_TURNS")).unwrap_or_else(|error| panic!("{error}")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    turns
        .get(turn)
        .unwrap_or_else(|| panic!("unscripted turn {turn}"))
        .clone()
}

#[test]
#[ignore = "subprocess-only fake jcode runtime"]
fn fixture_jcode_runtime() {
    if std::env::var(FLAG).as_deref() != Ok("1") {
        return;
    }
    let listener = UnixListener::bind(
        std::env::var_os("CRUISE_TEST_SOCKET").unwrap_or_else(|| panic!("missing socket")),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    listener
        .set_nonblocking(true)
        .unwrap_or_else(|error| panic!("{error}"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let Ok((mut socket, _)) = listener.accept() else {
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        socket
            .set_nonblocking(false)
            .and_then(|()| socket.set_read_timeout(Some(Duration::from_secs(5))))
            .unwrap_or_else(|error| panic!("{error}"));
        let mut reader =
            BufReader::new(socket.try_clone().unwrap_or_else(|error| panic!("{error}")));
        while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
            let (reply_to, events) = respond(&frame);
            for event in events {
                write_frame(
                    &mut socket,
                    &ServerFrame {
                        v: API_VERSION_MAJOR,
                        reply_to,
                        event,
                    },
                )
                .unwrap_or_else(|error| panic!("{error}"));
            }
        }
    }
}

fn respond(frame: &ClientFrame) -> (Option<u64>, Vec<ApiEvent>) {
    let reply = match &frame.request {
        ApiRequest::Ping => ApiEvent::Pong,
        ApiRequest::Hello { .. } => event(
            json!({"ev":"hello_ok","version":API_VERSION_MAJOR,"server":"fake-jcode/0.99.0","capabilities":["sessions","session_tools","runtime_commands"]}),
        ),
        ApiRequest::CreateSession { .. } => event(
            json!({"ev":"attached","session":{"session_id":"fixture","status":"idle","saved":false,"user_connected":false,"archived":false}}),
        ),
        ApiRequest::GetRuntimeInfo { session_id } => {
            event(json!({"ev":"runtime_info","session_id":session_id,"routes":[]}))
        }
        ApiRequest::SendMessage {
            session_id,
            content,
            ..
        } => {
            let mut events = vec![json!({"ev":"message_accepted","session_id":session_id})];
            for (index, message) in next_turn(content).iter().enumerate() {
                let id = format!("text-{index}");
                // Two deltas per message: a delta is not a message boundary.
                let (head, tail) = message.split_at(message.len() / 2);
                for text in [head, tail] {
                    events.push(json!({"ev":"text_delta","session_id":session_id,"text":text,"message_id":id}));
                }
                events.push(json!({"ev":"text_done","session_id":session_id,"message_id":id}));
            }
            events.push(json!({"ev":"turn_done","session_id":session_id}));
            return (None, events.into_iter().map(event).collect());
        }
        _ => ApiEvent::Ok,
    };
    (Some(frame.id), vec![reply])
}
