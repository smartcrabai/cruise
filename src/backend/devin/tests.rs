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
            trust_workspace: false,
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

    fn permission_answers(&self) -> Vec<Value> {
        self.frames()
            .into_iter()
            .filter_map(|frame| {
                frame
                    .get("permissionAnswer")
                    .map(|answer| answer["optionId"].clone())
            })
            .collect()
    }

    fn methods(&self) -> Vec<String> {
        fake_acp::methods(&self.log())
    }

    fn argv(&self) -> Vec<String> {
        fake_acp::argv(&self.log())
    }
}

#[derive(Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "terminal-chunk kind flags of one stream"
)]
struct Collected {
    text: String,
    session: Option<String>,
    barrier: bool,
    usage: Vec<crate::usage::UsageRound>,
    terminal: Option<String>,
    done: bool,
    unstarted: bool,
    /// The terminal chunk was [`StreamChunk::PromptLimit`], not `Limit`.
    prompt_limited: bool,
    devin_refusal: Option<DevinRefusal>,
    final_message: Option<String>,
}

fn run(config: DevinRunnerConfig, prompt: &str) -> Collected {
    let rx = stream_agent(config, prompt.to_owned(), None)
        .unwrap_or_else(|_| panic!("worker thread must start"));
    let mut collected = Collected::default();
    while let Ok(chunk) = rx.recv() {
        match chunk {
            StreamChunk::Delta(delta) => collected.text.push_str(&delta),
            StreamChunk::Session(id) => collected.session = Some(id),
            StreamChunk::RetryBarrier => collected.barrier = true,
            StreamChunk::Usage(round) => collected.usage.push(round),
            StreamChunk::FinalMessage(text) => collected.final_message = Some(text),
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
            StreamChunk::DevinLimit(limit, refusal) => {
                collected.devin_refusal = Some(refusal);
                collected.terminal = Some(limit.to_string());
            }
            StreamChunk::PromptLimit(limit) => {
                collected.prompt_limited = true;
                collected.terminal = Some(limit.to_string());
            }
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
        "configOptions": fake_acp::observed_config_options("swe-2-1-medium", "max", "standard"),
    }));
    config.model = Some("swe-2-1-max".to_owned());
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
            "swe-2-1-max"
        ]
    );
    // The generated config lives only for the attempt.
    assert!(!Path::new(&argv[1]).exists());
}

#[test]
fn messages_of_one_turn_are_joined_by_a_blank_line() {
    let chunk = |id: Option<&str>, text: &str| {
        let mut update = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        });
        if let Some(id) = id {
            update["messageId"] = json!(id);
        }
        update
    };
    let tool_call = json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-1",
        "title": "Read",
        "kind": "read",
        "status": "completed",
    });
    let expected = "Checked.\n\n## Worklist\n\n### W1 | major | src/a.rs:1\n\nReport delivered.";
    for (name, chunks) in [
        (
            "tool call boundary",
            vec![
                chunk(None, "Checked."),
                tool_call.clone(),
                chunk(None, "## Worklist\n\n### W1 "),
                chunk(None, "| major | src/a.rs:1\n"),
                tool_call,
                chunk(None, "Report delivered."),
            ],
        ),
        (
            "message id boundary",
            vec![
                chunk(Some("m1"), "Checked."),
                chunk(Some("m2"), "## Worklist\n\n### W1 "),
                chunk(Some("m2"), "| major | src/a.rs:1\n"),
                chunk(Some("m3"), "Report delivered."),
            ],
        ),
    ] {
        let fixture = Fixture::new();
        let collected = run(fixture.config(&json!({ "chunks": chunks })), "do it");
        assert!(collected.done, "{name}: {collected:?}");
        assert_eq!(collected.terminal.as_deref(), Some(expected), "{name}");
        assert_eq!(
            collected.final_message.as_deref(),
            Some("Report delivered."),
            "{name}"
        );
    }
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
    assert_eq!(
        fixture.permission_answers(),
        [
            json!("allow"),
            json!("reject"),
            json!("allow"),
            json!("reject")
        ]
    );
}

#[test]
fn redacted_permission_requests_use_the_observed_tool_call() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({
            "permissionToolCallNotifications": true,
            "permissionRequestRedacted": true,
            "permissions": [
                {"toolCallId": "1", "kind": "execute", "title": "Run tests", "rawInput": {"command": "cargo test"}},
                {"toolCallId": "2", "kind": "execute", "title": "Push", "rawInput": {"command": "git push origin main"}}
            ],
            "chunks": ["ok"]
        })),
        "x",
    );
    assert!(collected.done, "{collected:?}");
    assert_eq!(
        fixture.permission_answers(),
        [json!("allow"), json!("reject")]
    );
}

#[test]
fn unobserved_redacted_permission_requests_fail_closed() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({
            "permissionRequestRedacted": true,
            "permissions": [
                {"toolCallId": "1", "kind": "execute", "title": "Run tests", "rawInput": {"command": "cargo test"}}
            ],
            "chunks": ["ok"]
        })),
        "x",
    );
    assert!(collected.done, "{collected:?}");
    assert_eq!(fixture.permission_answers(), [json!("reject")]);
}

#[test]
fn full_permission_requests_override_the_observed_tool_call() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({
            "permissionToolCallNotifications": true,
            "permissionNotificationCommand": "cargo test",
            "permissions": [
                {"toolCallId": "1", "kind": "execute", "title": "Push", "rawInput": {"command": "git push origin main"}}
            ],
            "chunks": ["ok"]
        })),
        "x",
    );
    assert!(collected.done, "{collected:?}");
    assert_eq!(fixture.permission_answers(), [json!("reject")]);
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

/// The error shape Devin ACP returns for an exhausted free model quota.
fn usage_limit_error() -> Value {
    json!({
        "code": -32010,
        "message": "Reached free model rate limit",
        "data": {"cognition.ai/errorKind": "unavailable", "cognition.ai/retryable": true}
    })
}

#[test]
fn a_quiet_prompt_usage_limit_is_a_sent_prompt_limit() {
    let fixture = Fixture::new();
    let collected = run(
        fixture.config(&json!({"promptError": usage_limit_error()})),
        "x",
    );
    assert!(collected.prompt_limited, "{collected:?}");
    // The prompt was sent: the replay barrier is still announced.
    assert!(collected.barrier, "{collected:?}");
    assert!(fixture.methods().contains(&"session/prompt".to_owned()));
}

#[test]
fn a_prompt_usage_limit_after_observed_activity_stays_a_plain_limit() {
    let fixture = Fixture::new();
    let config = fixture.config(&json!({
        "promptError": usage_limit_error(),
        "promptErrorAfterTurn": true,
        "chunks": ["partial"]
    }));
    let collected = run(config, "x");
    assert!(!collected.prompt_limited, "output: {collected:?}");
    assert!(
        collected
            .terminal
            .is_some_and(|t| t.contains("rate/usage limit"))
    );

    let fixture = Fixture::new();
    let config = fixture.config(&json!({
        "promptError": usage_limit_error(),
        "promptErrorAfterTurn": true,
        "permissions": [{"toolCallId": "1", "kind": "read", "title": "Read README.md"}]
    }));
    assert!(!run(config, "x").prompt_limited, "permission request");

    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({
        "mcpClient": true,
        "mcpSequence": ["initialize", "initialized"],
        "promptError": usage_limit_error(),
        "promptErrorAfterTurn": true,
        "toolCalls": [{"name": "echo", "arguments": {"text": "hi"}}]
    }));
    config.tools = vec![echo_tool()];
    assert!(!run(config, "x").prompt_limited, "bridge tool call");
}

#[test]
fn a_prompt_usage_limit_after_a_cost_increase_stays_a_plain_limit() {
    let fixture = Fixture::new();
    let config = fixture.config(&json!({
        "promptError": usage_limit_error(),
        "promptErrorAfterTurn": true,
        "costBeforeError": 0.02
    }));
    let collected = run(config, "x");
    // The cost increase proves the model spent tokens on this prompt.
    assert!(!collected.prompt_limited, "{collected:?}");
    assert!(
        collected
            .terminal
            .is_some_and(|t| t.contains("rate/usage limit"))
    );
}

#[test]
fn a_prompt_usage_limit_on_a_requested_resume_stays_a_plain_limit() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"resume": true, "promptError": usage_limit_error()}));
    config.resume_session_id = Some("saved-1".to_owned());
    let collected = run(config, "x");
    assert!(!collected.prompt_limited, "{collected:?}");
    assert!(
        collected
            .terminal
            .is_some_and(|t| t.contains("rate/usage limit"))
    );
}

#[test]
fn a_bare_unavailable_prompt_error_is_not_a_limit() {
    // Numbers in the error data or a reset hint are not an HTTP status.
    for message in [
        "Service unavailable",
        "Error: service unavailable, reset in 429 seconds",
    ] {
        let fixture = Fixture::new();
        let collected = run(
            fixture.config(&json!({"promptError": {
                "code": -32010,
                "message": message,
                "data": {"cognition.ai/errorKind": "unavailable", "retryAfterSeconds": 429}
            }})),
            "x",
        );
        assert!(!collected.prompt_limited, "{collected:?}");
        let terminal = collected.terminal.unwrap_or_default();
        assert!(terminal.starts_with("Devin failed the turn"), "{terminal}");
    }
}

fn raw_stop_report(session: Option<&str>, calls: &str) -> String {
    let session = session.map_or_else(String::new, |id| format!(r#""sessionId":{},"#, json!(id)));
    format!(
        r#"{{"jsonrpc":"2.0","method":"_cognition.ai/agent_stopped","params":{{{session}"stats":{{"toolCalls":{calls},"filesChanged":0,"commandsRun":0}}}}}}"#
    )
}

fn run_refusal(scenario: &Value) -> Collected {
    let fixture = Fixture::new();
    let collected = run(fixture.config(scenario), "x");
    assert!(collected.barrier, "{collected:?}");
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/prompt")
            .count(),
        1,
    );
    collected
}

#[test]
fn only_matching_session_stop_reports_prove_a_refusal_before_or_after_reply() {
    for key in ["promptFrames", "afterCloseFrames"] {
        for session in [None, Some("wrong-session"), Some("sess-1")] {
            let mut scenario = json!({
                "close": true,
                "promptErrorAfterTurn": true,
                "promptError": usage_limit_error(),
            });
            scenario[key] = json!([raw_stop_report(session, "0")]);
            let turn = run_refusal(&scenario);
            if session == Some("sess-1") {
                assert!(
                    matches!(turn.devin_refusal, Some(DevinRefusal::ZeroEffectReport)),
                    "{key}: {turn:?}"
                );
            } else {
                assert!(
                    turn.prompt_limited && turn.devin_refusal.is_none(),
                    "{key}: {turn:?}"
                );
            }
        }
    }
}

#[test]
fn late_matching_report_does_not_override_failed_cleanup() {
    let turn = run_refusal(&json!({
        "close": true,
        "closeError": {"code": -32603, "message": "close failed"},
        "promptError": usage_limit_error(),
        "afterCloseFrames": [raw_stop_report(Some("sess-1"), "0")],
    }));
    assert!(
        matches!(turn.devin_refusal, Some(DevinRefusal::CleanupFailed)),
        "{turn:?}"
    );
}

#[test]
fn late_nonzero_stop_report_or_batch_defeats_early_proof() {
    let batch = json!([{"jsonrpc":"2.0","method":"session/update","params":{
        "sessionId":"sess-1","update":{"sessionUpdate":"tool_call"},
    }}]);
    for late in [
        json!(raw_stop_report(Some("sess-1"), "1e-9999999999")),
        batch,
    ] {
        let turn = run_refusal(&json!({
            "close": true,
            "promptErrorAfterTurn": true,
            "promptError": usage_limit_error(),
            "promptFrames": [raw_stop_report(Some("sess-1"), "0")],
            "afterCloseFrames": [late],
        }));
        assert!(
            !turn.prompt_limited && turn.devin_refusal.is_none(),
            "{turn:?}"
        );
        assert!(
            turn.terminal
                .is_some_and(|message| message.contains("rate/usage limit"))
        );
    }
}

#[test]
fn stop_report_counters_use_the_wire_significand() {
    for (counter, zero) in [
        ("1e-9999999999", false),
        ("-0.000E+99", true),
        ("0e-9999999999", true),
    ] {
        let turn = run_refusal(&json!({
            "close": true,
            "promptErrorAfterTurn": true,
            "promptError": usage_limit_error(),
            "promptFrames": [raw_stop_report(Some("sess-1"), counter)],
        }));
        assert_eq!(
            matches!(turn.devin_refusal, Some(DevinRefusal::ZeroEffectReport)),
            zero,
            "{counter}: {turn:?}"
        );
        assert!(!turn.prompt_limited, "{counter}: {turn:?}");
    }
}

#[test]
fn only_direct_stats_counters_count_toward_the_zero_report() {
    // A zero elsewhere in the frame must neither stand in for a missing
    // counter nor hide a nonzero one.
    for params in [
        r#""stats":{"filesChanged":0,"commandsRun":0},"other":{"toolCalls":0}"#,
        r#""stats":{"nested":{"toolCalls":0},"toolCalls":3,"filesChanged":0,"commandsRun":0}"#,
    ] {
        let frame = format!(
            r#"{{"jsonrpc":"2.0","method":"_cognition.ai/agent_stopped","params":{{"sessionId":"sess-1",{params}}}}}"#
        );
        let turn = run_refusal(&json!({
            "close": true,
            "promptErrorAfterTurn": true,
            "promptError": usage_limit_error(),
            "promptFrames": [frame],
        }));
        assert!(
            !matches!(turn.devin_refusal, Some(DevinRefusal::ZeroEffectReport)),
            "{params}: {turn:?}"
        );
    }
}

#[test]
fn unexpected_model_is_rejected_before_prompting() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({"sessionModel": "swe-1.5"}));
    config.model = Some("opus".to_owned());
    let collected = run(config, "x");
    let message = collected.terminal.unwrap_or_default();
    assert!(
        message.contains("requested Devin model 'opus' does not match this session"),
        "{message}"
    );
    assert!(!collected.barrier);
}

#[test]
fn the_observed_model_and_thought_level_split_passes_the_gate_from_the_latest_settings() {
    let fixture = Fixture::new();
    // Session setup still reports `high`; the update after `set_mode` is the latest.
    let mut config = fixture.config(&json!({
        "configOptions": fake_acp::observed_config_options("swe-2-1-medium", "high", "standard"),
        "configUpdate": fake_acp::observed_config_options("swe-2-1-medium", "max", "standard"),
        "chunks": ["CRUISE-DEVIN-136-OK"],
    }));
    config.permission = PermissionMode::ReadOnly;
    config.model = Some("swe-2-1-max".to_owned());
    let collected = run(config, "reply");
    assert!(collected.done, "{collected:?}");
    assert_eq!(collected.text, "CRUISE-DEVIN-136-OK");
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|method| *method == "session/prompt")
            .count(),
        1
    );
}

/// `observed` options with the speed selector rewritten: custom value order and
/// current value, to prove the gate compares the value identity, never position.
fn with_speed(mut options: Value, values: &[&str], current: &str) -> Value {
    if let Some(entries) = options.as_array_mut() {
        for entry in entries.iter_mut() {
            if entry["id"] == "speed" {
                entry["currentValue"] = json!(current);
                entry["options"] = json!(
                    values
                        .iter()
                        .map(|value| json!({"value": value, "name": value}))
                        .collect::<Vec<_>>()
                );
            }
        }
    }
    options
}

#[test]
fn other_or_unknown_model_settings_stop_before_any_prompt() {
    let observed = fake_acp::observed_config_options;
    let mut duplicate_model = observed("swe-2-1-medium", "max", "standard");
    if let Some(options) = duplicate_model.as_array_mut() {
        options.push(json!({"id": "model2", "category": "model", "type": "select",
            "currentValue": "swe-2-1-medium", "options": [{"value": "swe-2-1-medium", "name": "x"}]}));
    }
    let mut without_level = observed("swe-2-1-medium", "max", "standard");
    if let Some(options) = without_level.as_array_mut() {
        options.retain(|option| option["id"] != "thought_level");
    }
    for (requested, options) in [
        (
            "swe-2-1-max",
            observed("swe-2-1-medium", "high", "standard"),
        ),
        (
            "swe-2-1-max",
            observed(
                "fusion-claude-opus-5-5-medium-sidekick-swe-2-1-medium",
                "max",
                "standard",
            ),
        ),
        (
            "swe-2-1-max",
            observed("swe-2-1-ultrafast-medium", "max", "standard"),
        ),
        ("swe-2-1-max", observed("swe-2-1-medium", "max", "fast")),
        (
            "swe-2-1-max",
            // Fast first in the list: position must not prove normality.
            with_speed(
                observed("swe-2-1-medium", "max", "fast"),
                &["fast", "standard"],
                "fast",
            ),
        ),
        (
            "swe-2-1-max",
            with_speed(
                observed("swe-2-1-medium", "max", "fast"),
                &["balanced", "standard"],
                "balanced",
            ),
        ),
        ("swe-2-1-max", without_level),
        ("swe-2-1-max", duplicate_model),
        ("swe-2-1-max", Value::Null),
        (
            "opus",
            observed("claude-opus-5-5-medium", "max", "standard"),
        ),
        ("max", observed("swe-2-1-medium", "max", "standard")),
    ] {
        let fixture = Fixture::new();
        let mut scenario = json!({"chunks": ["unexpected"]});
        if !options.is_null() {
            scenario["configOptions"] = options;
        }
        let mut config = fixture.config(&scenario);
        config.model = Some(requested.to_owned());
        let collected = run(config, "reply");
        assert!(!collected.done, "{requested}: {collected:?}");
        assert!(!collected.barrier, "{requested}: a prompt must not be sent");
        assert!(
            !fixture.methods().contains(&"session/prompt".to_owned()),
            "{requested}"
        );
    }
}

#[test]
fn a_gate_failure_closes_the_created_session_once_and_leaves_no_process() {
    for close in [true, false] {
        let fixture = Fixture::new();
        let mut config = fixture.config(&json!({
            "close": close,
            "configOptions": fake_acp::observed_config_options("swe-2-1-medium", "high", "standard"),
        }));
        config.model = Some("swe-2-1-max".to_owned());
        let collected = run(config, "reply");
        let message = collected.terminal.unwrap_or_default();
        assert!(message.contains("does not match this session"), "{message}");
        let methods = fixture.methods();
        assert!(!methods.contains(&"session/prompt".to_owned()));
        assert_eq!(
            methods
                .iter()
                .filter(|method| *method == "session/close")
                .count(),
            usize::from(close),
            "{methods:?}"
        );
        let pid = fake_acp::agent_pid(&fixture.log()).unwrap_or_else(|| panic!("agent pid"));
        assert!(
            !fake_acp::process_alive(pid),
            "agent process {pid} survived"
        );
    }
}

#[test]
fn model_gate_matches_family_and_level_exactly() {
    let observed = fake_acp::observed_config_options;
    let options = observed("swe-2-1-medium", "max", "standard");
    assert!(check_model(&options, "swe-2-1-max").is_ok());
    assert!(check_model(&options, "swe-2-1").is_ok());
    assert!(
        check_model(&options, "swe-2-1-medium").is_err(),
        "level conflicts"
    );
    assert!(check_model(&options, "swe-2-1-xhigh").is_err());
    assert!(check_model(&options, "swe-2").is_err());
    assert!(check_model(&options, "swe-2-1-ultrafast-max").is_err());
    assert!(
        check_model(
            &observed("swe-2-1-medium", "xhigh", "standard"),
            "swe-2-1-xhigh"
        )
        .is_ok()
    );
    assert!(
        check_model(
            &observed("swe-2-1-medium", "xhigh", "standard"),
            "swe-2-1-high"
        )
        .is_err()
    );
    // Speed is matched by the measured normal id `standard`, never by position:
    // `standard` passes even when listed last, anything else fails even when first.
    assert!(
        check_model(
            &with_speed(options.clone(), &["fast", "standard"], "standard"),
            "swe-2-1-max"
        )
        .is_ok()
    );
    assert!(
        check_model(
            &with_speed(options.clone(), &["fast", "standard"], "fast"),
            "swe-2-1-max"
        )
        .is_err()
    );
    assert!(
        check_model(
            &with_speed(options.clone(), &["balanced"], "balanced"),
            "swe-2-1-max"
        )
        .is_err()
    );
    // A boolean speed selector keeps its evidence: false is the normal setting.
    let boolean_speed = |fast: bool| {
        let mut options = observed("swe-2-1-medium", "max", "standard");
        if let Some(entries) = options.as_array_mut() {
            for entry in entries.iter_mut() {
                if entry["id"] == "speed" {
                    entry["type"] = json!("boolean");
                    entry["currentValue"] = json!(fast);
                    entry
                        .as_object_mut()
                        .unwrap_or_else(|| panic!("speed"))
                        .remove("options");
                }
            }
        }
        options
    };
    assert!(check_model(&boolean_speed(false), "swe-2-1-max").is_ok());
    assert!(check_model(&boolean_speed(true), "swe-2-1-max").is_err());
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
fn cruise_tools_are_served_over_the_bridge_once_it_is_ready() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({
        "mcpClient": true,
        // The observed Devin order: no tools/list before the prompt.
        "mcpSequence": ["discover", "initialize", "initialized"],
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
fn required_tools_without_a_ready_bridge_stop_before_any_prompt() {
    // No connection, connection only, list/discover only, and the lifecycle
    // out of order are all "not ready".
    for sequence in [
        None,
        Some(json!([])),
        Some(json!(["discover", "list"])),
        Some(json!(["initialize"])),
        Some(json!(["initialized", "initialize", "list"])),
    ] {
        let fixture = Fixture::new();
        let mut scenario = json!({"chunks": ["x"], "close": true});
        if let Some(sequence) = &sequence {
            scenario["mcpClient"] = json!(true);
            scenario["mcpSequence"] = sequence.clone();
        }
        let mut config = fixture.config(&scenario);
        config.tools = vec![echo_tool()];
        let collected = run(config, "x");
        let message = collected.terminal.unwrap_or_default();
        assert!(
            message.contains("Devin capability missing: Cruise tools"),
            "{sequence:?}: {message}"
        );
        assert!(!collected.barrier, "{sequence:?}");
        let methods = fixture.methods();
        assert!(
            !methods.contains(&"session/prompt".to_owned()),
            "{sequence:?}"
        );
        assert_eq!(
            methods.iter().filter(|m| *m == "session/close").count(),
            1,
            "{sequence:?}: {methods:?}"
        );
        let pid = fake_acp::agent_pid(&fixture.log()).unwrap_or_else(|| panic!("agent pid"));
        assert!(!fake_acp::process_alive(pid), "{sequence:?}");
    }
}

#[test]
fn a_skip_only_turn_without_a_ready_bridge_keeps_the_marker_fallback() {
    let fixture = Fixture::new();
    let mut config = fixture.config(&json!({
        "mcpClient": true,
        "mcpSequence": ["initialize"],
        "chunks": ["NO_CHANGES_INTENTIONAL: nothing to do"]
    }));
    let reason = Arc::new(std::sync::Mutex::new(None));
    config.tools = vec![crate::sdk_tools::skip_step_tool(Arc::clone(&reason))];
    let collected = run(config, "x");
    assert!(collected.done, "{collected:?}");
    assert_eq!(
        fixture
            .methods()
            .iter()
            .filter(|m| *m == "session/prompt")
            .count(),
        1
    );
    assert!(
        reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
    );
}

#[test]
fn a_ready_bridge_counts_only_a_successful_plan_tool_result() {
    let submit = json!({"name": "submit_plan", "arguments": {"content": "# Plan"}});
    let invalid = json!({"name": "submit_plan", "arguments": {}});
    for (calls, persisted) in [
        (json!([]), false),
        (json!([invalid]), false),
        (json!([submit]), true),
    ] {
        let fixture = Fixture::new();
        let plan = fixture.dir.path().join("plan.md");
        let flag: crate::sdk_tools::PlanPersistFlag =
            Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut config = fixture.config(&json!({
            "mcpClient": true,
            "mcpSequence": ["initialize", "initialized"],
            "toolCalls": calls,
            "chunks": ["planned"]
        }));
        config.tools = vec![crate::sdk_tools::submit_plan_tool(
            plan.clone(),
            Arc::clone(&flag),
        )];
        let collected = run(config, "x");
        assert!(collected.done, "{calls}: {collected:?}");
        // Readiness and a finished turn never stand in for the plan result.
        assert_eq!(
            flag.load(std::sync::atomic::Ordering::SeqCst),
            persisted,
            "{calls}"
        );
        assert_eq!(plan.exists(), persisted, "{calls}");
    }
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
