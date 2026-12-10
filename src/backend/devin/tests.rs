//! Runner contracts against a scripted ACP agent.
//!
//! The only `devin` these tests launch is a shell stub that re-executes this
//! test binary as [`fake_devin_agent`]. The fake speaks ACP over stdio, records
//! every frame it receives, and — when asked — acts as the MCP client of the
//! Cruise tool bridge passed in `session/new.mcpServers`.
#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::*;
use crate::backend::tool::CruiseTool;
use crate::test_support::fake_acp::{self, LOG_ENV, SCENARIO_ENV};

struct Fixture {
    dir: tempfile::TempDir,
    binary: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("cdv-")
            .tempdir()
            .unwrap_or_else(|error| panic!("{error}"));
        let exe = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
        let binary =
            fake_acp::write_devin_stub(dir.path(), &exe, "backend::devin::tests::fake_devin_agent");
        Self { dir, binary }
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("frames.jsonl")
    }

    fn config(&self, scenario: &Value) -> DevinRunnerConfig {
        let log = self.log();
        DevinRunnerConfig {
            binary: self.binary.clone(),
            model: None,
            cwd: self.dir.path().to_path_buf(),
            env: HashMap::from([
                (SCENARIO_ENV.to_owned(), scenario.to_string()),
                (LOG_ENV.to_owned(), log.to_string_lossy().into_owned()),
            ]),
            permission: PermissionMode::Full,
            tool_policy: ToolPolicy::for_prompt_step(&[], &[], false, PermissionMode::Full),
            tools: Vec::new(),
            mcp_servers: McpServers::new(),
            resume_session_id: None,
            strict_resume: false,
            keep_session: false,
            cancel: None,
        }
    }

    fn frames(&self) -> Vec<Value> {
        fake_acp::frames(&self.log())
    }

    fn methods(&self) -> Vec<String> {
        fake_acp::methods(&self.log())
    }

    fn argv(&self) -> Vec<String> {
        fake_acp::argv(&self.log())
    }
}

#[derive(Debug, Default)]
struct Collected {
    text: String,
    session: Option<String>,
    barrier: bool,
    usage: Vec<crate::usage::UsageRound>,
    terminal: Option<String>,
    done: bool,
    unstarted: bool,
}

fn run(config: DevinRunnerConfig, prompt: &str) -> Collected {
    let rx = stream_agent(config, prompt.to_owned())
        .unwrap_or_else(|_| panic!("worker thread must start"));
    let mut collected = Collected::default();
    while let Ok(chunk) = rx.recv() {
        match chunk {
            StreamChunk::Delta(delta) => collected.text.push_str(&delta),
            StreamChunk::Session(id) => collected.session = Some(id),
            StreamChunk::RetryBarrier => collected.barrier = true,
            StreamChunk::Usage(round) => collected.usage.push(round),
            StreamChunk::Done(text) => {
                collected.done = true;
                collected.terminal = Some(text);
            }
            StreamChunk::Unstarted(message) => {
                collected.unstarted = true;
                collected.terminal = Some(message);
            }
            StreamChunk::Error(message) => collected.terminal = Some(message),
            StreamChunk::Limit(limit) => collected.terminal = Some(limit.to_string()),
            StreamChunk::SessionReady { ready, .. } => {
                let _ = ready.send(true);
            }
        }
    }
    collected
}

fn echo_tool() -> CruiseTool {
    CruiseTool::new(
        "echo",
        "Echo the input",
        json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        Arc::new(|input: Value| Ok(format!("echo:{}", input["text"].as_str().unwrap_or("")))),
    )
}

#[test]
fn end_turn_streams_text_after_gating_and_closes_the_process() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({
        "currentMode": "bypass",
        "chunks": ["Hello ", "world"],
        "close": true,
    }));
    config.model = Some("opus".to_owned());
    let collected = run(config, "do it");
    assert!(collected.done, "{collected:?}");
    assert_eq!(collected.text, "Hello world");
    assert_eq!(collected.session.as_deref(), Some("sess-1"));
    assert!(collected.barrier);
    let methods = fixture.methods();
    assert_eq!(
        methods,
        [
            "initialize",
            "session/new",
            "session/set_mode",
            "session/prompt",
            "session/close"
        ]
    );
    let frames = fixture.frames();
    let set_mode = frames
        .iter()
        .find(|frame| frame["method"] == "session/set_mode")
        .unwrap_or_else(|| panic!("set_mode"));
    assert_eq!(set_mode["params"]["modeId"], "accept-edits");
    let argv = fixture.argv();
    assert_eq!(argv[0], "--config");
    assert_eq!(
        &argv[2..],
        [
            "--respect-workspace-trust",
            "false",
            "acp",
            "--model",
            "opus"
        ]
    );
    // The generated config lives only for the attempt.
    assert!(!Path::new(&argv[1]).exists());
}

#[test]
fn auth_required_fails_before_any_prompt() {
    let fixture = Fixture::new();
    let collected = run(fixture.config(&json!({"authRequired": true})), "do it");
    assert!(!collected.done);
    assert!(!collected.barrier, "no prompt may be sent");
    let message = collected.terminal.unwrap_or_default();
    assert!(message.contains("devin auth login"), "{message}");
    assert!(!fixture.methods().contains(&"session/prompt".to_owned()));
}

#[test]
fn missing_prompting_mode_is_an_explicit_capability_error() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"modes": ["bypass"]}));
    config.permission = PermissionMode::ReadOnly;
    let collected = run(config, "look");
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("Devin capability missing: session mode `ask`"),
        "{message}"
    );
    assert!(!collected.barrier);
    assert!(!fixture.methods().contains(&"session/prompt".to_owned()));
}

#[test]
fn unsupported_protocol_version_stops_before_a_session() {
    let fixture = Fixture::new();
    let collected = run(fixture.config(&json!({"protocolVersion": 2})), "x");
    let message = collected.terminal.unwrap_or_default();
    assert!(message.contains("protocol version 2"), "{message}");
    assert_eq!(fixture.methods(), ["initialize"]);
}

#[test]
fn missing_binary_is_unstarted_so_mixed_chains_may_fall_back() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({}));
    config.binary = fixture.dir.path().join("missing-devin");
    let collected = run(config, "x");
    assert!(collected.unstarted, "{collected:?}");
}

#[test]
fn permission_requests_follow_the_policy_and_never_allow_always() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({
            "permissions": [
                {"toolCallId": "1", "kind": "read", "title": "Read README.md"},
                {"toolCallId": "2", "kind": "execute", "rawInput": {"command": "git push origin main"}},
                {"toolCallId": "3", "kind": "execute", "rawInput": {"command": "cargo test"}},
                {"toolCallId": "4", "kind": "switch_mode"}
            ],
            "chunks": ["ok"]
        })),
        "x",
    );
    assert!(collected.done, "{collected:?}");
    let answers: Vec<Value> = fixture
        .frames()
        .into_iter()
        .filter(|frame| frame["permissionAnswer"].is_object())
        .map(|frame| frame["permissionAnswer"]["optionId"].clone())
        .collect();
    assert_eq!(
        answers,
        [
            json!("allow"),
            json!("reject"),
            json!("allow"),
            json!("reject")
        ]
    );
}

#[test]
fn a_mode_escape_cancels_the_turn_as_a_policy_violation() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({"modeEscape": true, "chunks": ["partial"]})),
        "x",
    );
    assert!(!collected.done);
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("switched the session to mode `bypass`"),
        "{message}"
    );
    assert!(fixture.methods().contains(&"session/cancel".to_owned()));
}

#[test]
fn cancellation_sends_session_cancel_and_settles() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"hang": true}));
    let token = CancellationToken::new();
    config.cancel = Some(token.clone());
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        token.cancel();
    });
    let collected = run(config, "x");
    canceller.join().unwrap_or_else(|_| panic!("canceller"));
    assert!(!collected.done);
    assert!(fixture.methods().contains(&"session/cancel".to_owned()));
}

#[test]
fn an_agent_ignoring_cancellation_is_killed_after_the_settle_window() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"hang": true, "ignoreCancel": true}));
    let token = CancellationToken::new();
    config.cancel = Some(token.clone());
    token.cancel();
    let started = Instant::now();
    let collected = run(config, "x");
    assert!(!collected.done);
    assert!(started.elapsed() < CANCEL_SETTLE_TIMEOUT + Duration::from_secs(10));
}

#[test]
fn agent_exit_mid_turn_is_a_failure_after_the_barrier() {
    let fixture = Fixture::new();
    let collected = run(fixture.config(&json!({"exitMidPrompt": true})), "x");
    assert!(!collected.done);
    assert!(collected.barrier);
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("exited before finishing the turn"),
        "{message}"
    );
}

#[test]
fn rate_limits_become_limit_chunks() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({"promptError": {"code": -32603, "message": "429 Too Many Requests: rate limit exceeded"}})),
        "x",
    );
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("Provider 'devin' hit API rate/usage limit"),
        "{message}"
    );
}

#[test]
fn unexpected_model_is_rejected_before_prompting() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"sessionModel": "swe-1.5"}));
    config.model = Some("opus".to_owned());
    let collected = run(config, "x");
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("requested Devin model 'opus' is not available"),
        "{message}"
    );
    assert!(!collected.barrier);
}

#[test]
fn usage_and_cost_are_reported_per_turn() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({
            "chunks": ["ok"],
            "usage": {"inputTokens": 10, "outputTokens": 5, "totalTokens": 15, "cachedReadTokens": 2},
            "costUsd": 0.25
        })),
        "x",
    );
    assert!(collected.done);
    assert_eq!(collected.usage.len(), 1);
    let counts = &collected.usage[0].counts;
    assert_eq!(counts.input_tokens, Some(10));
    assert_eq!(counts.output_tokens, Some(5));
    assert_eq!(counts.cache_read_input_tokens, Some(2));
    assert_eq!(counts.cost_usd, Some(0.25));
}

#[test]
fn cruise_tools_are_served_over_the_bridge_after_a_probe() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({
        "mcpClient": true,
        "toolCalls": [{"name": "echo", "arguments": {"text": "hi"}}],
        "permissions": [{"toolCallId": "t", "kind": "other", "name": "mcp__cruise__echo"}],
        "chunks": ["done"]
    }));
    config.tools = vec![echo_tool()];
    let collected = run(config, "x");
    assert!(collected.done, "{collected:?}");
    let frames = fixture.frames();
    let results: Vec<&Value> = frames
        .iter()
        .filter_map(|frame| frame.get("toolResult"))
        .collect();
    assert_eq!(results.len(), 1, "{frames:?}");
    assert_eq!(results[0]["content"][0]["text"], "echo:hi");
    let new = frames
        .iter()
        .find(|frame| frame["method"] == "session/new")
        .unwrap_or_else(|| panic!("session/new"));
    let server = &new["params"]["mcpServers"][0];
    assert_eq!(server["name"], "cruise");
    assert_eq!(server["args"], json!(["internal", "acp-tools"]));
    let answers: Vec<&Value> = frames
        .iter()
        .filter_map(|frame| frame.get("permissionAnswer"))
        .collect();
    assert_eq!(answers[0]["optionId"], "allow");
}

#[test]
fn an_agent_that_ignores_mcp_servers_fails_the_tool_gate() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"chunks": ["x"]}));
    config.tools = vec![echo_tool()];
    let started = Instant::now();
    let collected = run(config, "x");
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("Devin capability missing: Cruise tools"),
        "{message}"
    );
    assert!(!collected.barrier);
    assert!(started.elapsed() >= BRIDGE_PROBE_TIMEOUT);
}

#[test]
fn a_kept_session_serves_the_next_turn_in_the_same_process() {
    let fixture = Fixture::new();
    let scenario = json!({"chunks": ["turn"]});
    let mut first = fixture.config(&scenario);
    first.keep_session = true;
    let collected = run(first, "first");
    assert!(collected.done);
    let id = collected.session.unwrap_or_default();
    let mut second = fixture.config(&scenario);
    second.keep_session = true;
    second.resume_session_id = Some(id.clone());
    let collected = run(second, "second");
    assert!(collected.done, "{collected:?}");
    release_session(&id);
    let methods = fixture.methods();
    assert_eq!(methods.iter().filter(|m| *m == "initialize").count(), 1);
    assert_eq!(methods.iter().filter(|m| *m == "session/prompt").count(), 2);
}

#[test]
fn a_session_not_held_here_resumes_when_advertised_else_starts_fresh() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"resume": true, "chunks": ["r"]}));
    config.resume_session_id = Some("saved-1".to_owned());
    assert!(run(config, "x").done);
    assert!(fixture.methods().contains(&"session/resume".to_owned()));

    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"load": true, "chunks": ["l"]}));
    config.resume_session_id = Some("saved-2".to_owned());
    let collected = run(config, "x");
    assert!(collected.done);
    assert_eq!(
        collected.text, "l",
        "replayed history must not become turn output"
    );
    assert!(fixture.methods().contains(&"session/load".to_owned()));

    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"chunks": ["n"]}));
    config.resume_session_id = Some("saved-3".to_owned());
    assert!(run(config, "x").done);
    assert!(fixture.methods().contains(&"session/new".to_owned()));
}

#[test]
fn strict_resume_without_capability_fails_before_prompting() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"chunks": ["n"]}));
    config.resume_session_id = Some("saved".to_owned());
    config.strict_resume = true;
    let collected = run(config, "x");
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("Devin capability missing: session resume"),
        "{message}"
    );
    assert_eq!(fixture.methods(), ["initialize"]);
}

#[test]
fn effort_suffixes_are_rejected_for_devin_models() {
    assert!(validate_model("opus").is_ok());
    assert!(validate_model("claude-opus-4-6").is_ok());
    assert!(validate_model("opus:high").is_err());
}

/// Connect to the tool bridge in-thread: in unit tests the bridge command is
/// this test binary, not Cruise, so the MCP server runs here instead.
fn in_thread_bridge(server: &Value) -> (Box<dyn Write + Send>, Box<dyn BufRead + Send>) {
    let env = |name: &str| {
        server["env"]
            .as_array()
            .and_then(|env| env.iter().find(|entry| entry["name"] == name))
            .and_then(|entry| entry["value"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let (addr, token) = (env(bridge::ADDR_ENV), env(bridge::TOKEN_ENV));
    let (server_in, writer) = std::io::pipe().unwrap_or_else(|error| panic!("{error}"));
    let (reader, server_out) = std::io::pipe().unwrap_or_else(|error| panic!("{error}"));
    std::thread::spawn(move || {
        let _ = bridge::serve_mcp(BufReader::new(server_in), server_out, &addr, &token);
    });
    (Box::new(writer), Box::new(BufReader::new(reader)))
}

#[test]
#[ignore = "scripted ACP agent; runs only when re-executed by the devin stub"]
fn fake_devin_agent() {
    fake_acp::serve(&in_thread_bridge);
}
