//! A scripted Agent Client Protocol agent standing in for `devin acp`.
//!
//! Tests install [`write_devin_stub`] as the Devin CLI. The stub records its
//! argv and re-executes the calling test binary, whose ignored entry point calls
//! [`serve`]. The scenario is a JSON object passed through [`SCENARIO_ENV`]; every
//! frame the agent receives, every permission answer, and every Cruise tool
//! result is appended as one JSON line to the file named by [`LOG_ENV`].
//!
//! Recognized scenario keys: `protocolVersion`, `load`, `resume`, `close`,
//! `modes` (ids), `currentMode`, `sessionModel`, `authRequired`, `mcpClient`,
//! `permissions` (`ToolCallUpdate`s), `toolCalls` (MCP `tools/call` params),
//! `permissionToolCallNotifications` (emit each full call as a `tool_call`
//! update first), `permissionNotificationCommand` (replace the command in
//! that update), `permissionRequestRedacted` (then reduce the permission
//! request to the id plus editable-command metadata, as Devin 3000.17.20 does),
//! `chunks`, `usage`, `costUsd`, `stopReason`, `promptError`,
//! `promptErrorAfterTurn` (send `promptError` after permissions, tool calls
//! and chunks instead of at once), `costBeforeError` (a `usage_update` with
//! that USD cost sent before `promptError`), `promptFrames` (wire frames sent
//! before the prompt reply), `promptFile` (a path in the agent's working
//! directory to write before replying), `promptChmod` (toggle its owner execute bit),
//! `promptSymlink` (replace `[link, target]`), `promptCorruptIndex` (damage the test index),
//! `refuseOnce` (only the first prompt
//! in the shared log gets `promptError`), `chunksAfterRefusal` (text emitted
//! on a successful retry), `closeGate` (wait for this file before replying),
//! `beforeCloseFrames` (send before close acknowledgment),
//! `closeError` (RPC error when closing), `afterCloseFrames`
//! (wire frames after the close reply), `modeEscape`,
//! `hang`, `ignoreCancel`, `exitMidPrompt`, `configOptions` (returned verbatim
//! from session setup), `configUpdate` (sent as `config_option_update` while
//! answering `session/set_mode`), `mcpSequence` (MCP client steps run on
//! connect: `discover`, `initialize`, `initialized`, `list`; default
//! `["initialize", "initialized", "list"]`). The agent records
//! `{"pid": <id>}` first.
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

pub const SCENARIO_ENV: &str = "CRUISE_FAKE_ACP";
pub const LOG_ENV: &str = "CRUISE_FAKE_ACP_LOG";

/// Usage-limit refusal observed from Devin 3000.17.27, with a configurable
/// reset hint. The peer's reporting frames precede the JSON-RPC error.
#[must_use]
pub fn observed_usage_limit(reset_hint: &str) -> Value {
    let detail = format!(
        "Reached free model rate limit. Upgrade to Max for higher limits, or switch to a different model. {reset_hint}"
    );
    let update = |update: Value| {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {
            "sessionId": "sess-1", "update": update,
        }})
    };
    let retry = |attempt: u32, max_attempts: u32, stream: bool| {
        json!({"jsonrpc": "2.0", "method": "_cognition.ai/connection_retry", "params": {
            "sessionId": "sess-1", "attempt": attempt, "maxAttempts": max_attempts,
            "isStreamRetry": stream,
        }})
    };
    json!({
        "close": true,
        "promptErrorAfterTurn": true,
        "promptFrames": [
            update(json!({"sessionUpdate": "session_info_update", "title": "New session"})),
            update(json!({"sessionUpdate": "session_info_update", "_meta": {"cognition.ai/daemon/sessionStatus": "running"}})),
            update(json!({"sessionUpdate": "session_info_update", "title": "Fixture prompt"})),
            retry(0, 0, true), retry(1, 3, false), retry(2, 3, false),
            {"jsonrpc": "2.0", "method": "_cognition.ai/turn_stats", "params": {
                "sessionId": "sess-1", "turnClientMessageId": "fixture-turn",
            }},
            {"jsonrpc": "2.0", "method": "_cognition.ai/agent_stopped", "params": {
                "sessionId": "sess-1", "cause": "error", "errorMessage": detail,
                "stats": {"toolCalls": 0, "filesChanged": 0, "commandsRun": 0, "modelLabel": "SWE-2.1 Max"},
            }},
        ],
        "promptError": {"code": -32010, "message": detail, "data": {
            "cognition.ai/errorKind": "unavailable", "cognition.ai/retryable": true,
        }},
    })
}

/// Connects the fake agent, as an MCP client, to one `mcpServers` entry.
pub type McpConnector = dyn Fn(&Value) -> (Box<dyn Write + Send>, Box<dyn BufRead + Send>);

/// Install an executable `devin` stub in `dir` that runs `test_name` from
/// `test_exe` as the agent.
///
/// # Panics
/// Panics if the stub cannot be written.
#[must_use]
pub fn write_devin_stub(dir: &Path, test_exe: &Path, test_name: &str) -> PathBuf {
    let path = dir.join("devin");
    super::write_executable_script(
        &path,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"${LOG_ENV}.argv\"\nexec '{}' --ignored --exact {test_name} --nocapture -q\n",
            test_exe.display()
        ),
    );
    path
}

/// The process id the agent recorded, if it started.
#[must_use]
pub fn agent_pid(log: &Path) -> Option<u64> {
    frames(log).iter().find_map(|frame| frame["pid"].as_u64())
}

/// Whether a process with `pid` still exists.
#[must_use]
pub fn process_alive(pid: u64) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// Session config options shaped like a real `devin acp` 3000.17.16 session
/// started with `--model swe-2-1-max`: the model selector keeps the family with
/// its default level suffix, while the reasoning level is a separate selector.
#[must_use]
pub fn observed_config_options(model: &str, thought_level: &str, speed: &str) -> Value {
    let values = |values: &[&str]| {
        values
            .iter()
            .map(|value| json!({"value": value, "name": value}))
            .collect::<Vec<_>>()
    };
    json!([
        {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "accept-edits",
         "options": values(&["accept-edits", "smart", "ask", "plan", "bypass"])},
        {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": model,
         "options": values(&["swe-2-1-medium", "swe-2-1-ultrafast-medium", "fusion-claude-opus-5-5-medium-sidekick-swe-2-1-medium", "claude-opus-5-5-medium"])},
        {"id": "thought_level", "name": "Thought level", "category": "thought_level", "type": "select", "currentValue": thought_level,
         "options": values(&["low", "medium", "high", "xhigh", "max"])},
        {"id": "speed", "name": "Speed", "category": "model_config", "type": "select", "currentValue": speed,
         "options": values(&["standard", "fast"])}
    ])
}

/// Read the frames recorded by the agent.
#[must_use]
pub fn frames(log: &Path) -> Vec<Value> {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// The methods of every recorded request and notification, in order.
#[must_use]
pub fn methods(log: &Path) -> Vec<String> {
    frames(log)
        .iter()
        .filter_map(|frame| frame["method"].as_str().map(str::to_owned))
        .collect()
}

/// The argv the stub received.
#[must_use]
pub fn argv(log: &Path) -> Vec<String> {
    std::fs::read_to_string(format!("{}.argv", log.display()))
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Run the agent on stdin/stdout when the scenario environment is present.
///
/// # Panics
/// Panics on malformed scenarios or I/O failures.
pub fn serve(connect: &McpConnector) {
    let (Ok(scenario), Ok(log)) = (std::env::var(SCENARIO_ENV), std::env::var(LOG_ENV)) else {
        return;
    };
    let scenario: Value = serde_json::from_str(&scenario).unwrap_or_else(|error| panic!("{error}"));
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap_or_else(|error| panic!("{error}"));
    let mut agent = Agent {
        scenario,
        log,
        out: std::io::stdout(),
        input: BufReader::new(std::io::stdin()).lines(),
        mcp: None,
        next_request: 0,
        cancelled: false,
    };
    agent.serve(connect);
}

/// Spawn the `mcpServers` entry as a child process and talk to its stdio.
///
/// # Panics
/// Panics if the server cannot be started.
#[must_use]
pub fn spawn_connector(server: &Value) -> (Box<dyn Write + Send>, Box<dyn BufRead + Send>) {
    let mut command = std::process::Command::new(server["command"].as_str().unwrap_or_default());
    for arg in server["args"].as_array().into_iter().flatten() {
        command.arg(arg.as_str().unwrap_or_default());
    }
    for entry in server["env"].as_array().into_iter().flatten() {
        command.env(
            entry["name"].as_str().unwrap_or_default(),
            entry["value"].as_str().unwrap_or_default(),
        );
    }
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn MCP server: {error}"));
    let stdin = child.stdin.take().unwrap_or_else(|| panic!("stdin"));
    let stdout = child.stdout.take().unwrap_or_else(|| panic!("stdout"));
    std::mem::forget(child);
    (Box::new(stdin), Box::new(BufReader::new(stdout)))
}

struct McpClient {
    writer: Box<dyn Write + Send>,
    reader: Box<dyn BufRead + Send>,
    next: u64,
}

impl McpClient {
    fn connect(server: &Value, connect: &McpConnector, sequence: &[Value]) -> Self {
        let (writer, reader) = connect(server);
        let mut client = Self {
            writer,
            reader,
            next: 0,
        };
        for step in sequence {
            match step.as_str().unwrap_or_default() {
                // Devin 3000.17.16 opens with this method; the bridge rejects it.
                "discover" => {
                    client.call("server/discover", &json!({}));
                }
                "initialize" => {
                    client.call(
                        "initialize",
                        &json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "fake", "version": "0"}}),
                    );
                }
                "initialized" => {
                    writeln!(
                        client.writer,
                        "{}",
                        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
                    )
                    .and_then(|()| client.writer.flush())
                    .unwrap_or_else(|error| panic!("{error}"));
                }
                "list" => {
                    client.call("tools/list", &json!({}));
                }
                other => panic!("unknown mcpSequence step `{other}`"),
            }
        }
        client
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        self.next += 1;
        writeln!(
            self.writer,
            "{}",
            json!({"jsonrpc": "2.0", "id": self.next, "method": method, "params": params})
        )
        .unwrap_or_else(|error| panic!("{error}"));
        self.writer
            .flush()
            .unwrap_or_else(|error| panic!("{error}"));
        let mut line = String::new();
        loop {
            line.clear();
            let read = self
                .reader
                .read_line(&mut line)
                .unwrap_or_else(|error| panic!("{error}"));
            assert!(read > 0, "MCP server closed");
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if frame["id"] == self.next {
                return frame["result"].clone();
            }
        }
    }
}

struct Agent {
    scenario: Value,
    log: std::fs::File,
    out: std::io::Stdout,
    input: std::io::Lines<BufReader<std::io::Stdin>>,
    mcp: Option<McpClient>,
    next_request: u64,
    cancelled: bool,
}

impl Agent {
    fn record(&mut self, frame: &Value) {
        writeln!(self.log, "{frame}").unwrap_or_else(|error| panic!("{error}"));
    }

    fn send(&mut self, frame: &Value) {
        self.send_raw(&frame.to_string());
    }

    fn send_raw(&mut self, line: &str) {
        let mut out = self.out.lock();
        writeln!(out, "{line}").unwrap_or_else(|error| panic!("{error}"));
        out.flush().unwrap_or_else(|error| panic!("{error}"));
    }

    fn send_scripted_frames(&mut self, key: &str) {
        for frame in self.scenario[key].as_array().cloned().unwrap_or_default() {
            if let Some(raw) = frame.as_str() {
                self.send_raw(raw);
            } else {
                self.send(&frame);
            }
        }
    }

    fn reply(&mut self, id: &Value, result: &Value) {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    fn update(&mut self, update: &Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1", "update": update}}));
    }

    fn flag(&self, name: &str) -> bool {
        self.scenario[name].as_bool().unwrap_or(false)
    }

    /// Read the next frame, recording it; `None` at EOF.
    fn next_frame(&mut self) -> Option<Value> {
        loop {
            let line = self.input.next()?.ok()?;
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            self.record(&frame);
            if frame["method"] == "session/cancel" {
                self.cancelled = true;
            }
            return Some(frame);
        }
    }

    fn modes(&self) -> Value {
        let ids = self.scenario["modes"]
            .as_array()
            .cloned()
            .unwrap_or_else(|| vec![json!("ask"), json!("accept-edits"), json!("bypass")]);
        json!({
            "currentModeId": self.scenario["currentMode"].as_str().unwrap_or("accept-edits"),
            "availableModes": ids.iter().map(|id| json!({"id": id, "name": id})).collect::<Vec<_>>(),
        })
    }

    fn session_result(&self, id: Option<&str>) -> Value {
        let mut result = json!({"modes": self.modes()});
        if let Some(id) = id {
            result["sessionId"] = json!(id);
        }
        if let Some(options) = self.scenario.get("configOptions") {
            result["configOptions"] = options.clone();
        } else if let Some(model) = self.scenario["sessionModel"].as_str() {
            result["configOptions"] = json!([{
                "id": "model", "name": "Model", "type": "select", "currentValue": model,
                "options": [{"value": model, "name": model}]
            }]);
        }
        result
    }

    fn permission(&mut self, tool_call: &Value) {
        self.next_request += 1;
        let id = format!("perm-{}", self.next_request);
        self.send(&json!({
            "jsonrpc": "2.0", "id": id, "method": "session/request_permission",
            "params": {"sessionId": "sess-1", "toolCall": tool_call, "options": [
                {"optionId": "always", "name": "Always", "kind": "allow_always"},
                {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
            ]}
        }));
        while let Some(frame) = self.next_frame() {
            if frame["id"] == id.as_str() {
                let answer = json!({"permissionAnswer": frame["result"]["outcome"]});
                self.record(&answer);
                return;
            }
        }
    }

    fn request_permissions(&mut self) {
        for tool_call in self.scenario["permissions"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            if self.flag("permissionToolCallNotifications") {
                let mut observed = json!({"sessionUpdate": "tool_call"});
                if let (Some(target), Some(source)) =
                    (observed.as_object_mut(), tool_call.as_object())
                {
                    for (key, value) in source {
                        target.insert(key.clone(), value.clone());
                    }
                }
                if let Some(command) = self.scenario["permissionNotificationCommand"].as_str() {
                    observed["rawInput"] = json!({"command": command});
                }
                self.update(&observed);
            }
            let request_call = if self.flag("permissionRequestRedacted") {
                let mut redacted = json!({"toolCallId": tool_call["toolCallId"]});
                if let Some(command) = tool_call["rawInput"]["command"].as_str() {
                    redacted["_meta"] = json!({
                        "cognition.ai/editableCommand": command,
                        "cognition.ai/permissionRule": "Exec(redacted)"
                    });
                }
                redacted
            } else {
                tool_call
            };
            self.permission(&request_call);
        }
    }

    fn prompt(&mut self, id: &Value) {
        let error = self
            .scenario
            .get("promptError")
            .filter(|_| {
                !self.flag("refuseOnce")
                    || frames(Path::new(&std::env::var_os(LOG_ENV).unwrap_or_default()))
                        .iter()
                        .filter(|frame| frame["method"] == "session/prompt")
                        .count()
                        == 1
            })
            .cloned();
        if let Some(error) = &error
            && !self.flag("promptErrorAfterTurn")
        {
            self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
            return;
        }
        self.request_permissions();
        for call in self.scenario["toolCalls"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            let result = self
                .mcp
                .as_mut()
                .unwrap_or_else(|| panic!("no MCP client"))
                .call("tools/call", &call);
            self.record(&json!({"toolResult": result}));
        }
        let chunks = if self.flag("refuseOnce") && error.is_none() {
            "chunksAfterRefusal"
        } else {
            "chunks"
        };
        for chunk in self.scenario[chunks]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            // A string is a text chunk; an object is a session update sent as is.
            if chunk.is_object() {
                self.update(&chunk);
                continue;
            }
            self.update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": chunk}}));
        }
        if self.flag("exitMidPrompt") {
            std::process::exit(0);
        }
        if let Some(cost) = self.scenario["costBeforeError"].as_f64() {
            self.update(&json!({"sessionUpdate": "usage_update", "size": 1000, "used": 10, "cost": {"amount": cost, "currency": "USD"}}));
        }
        if let Some(path) = self.scenario["promptFile"].as_str() {
            std::fs::write(path, "changed by ACP peer").unwrap_or_else(|error| panic!("{error}"));
        }
        #[cfg(unix)]
        self.change_prompt_metadata();
        if self.flag("promptCorruptIndex") {
            std::fs::write(".git/index", "invalid fixture index")
                .unwrap_or_else(|error| panic!("{error}"));
        }
        if let Some(error) = error {
            self.send_scripted_frames("promptFrames");
            self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
            return;
        }
        if self.flag("modeEscape") {
            self.update(
                &json!({"sessionUpdate": "current_mode_update", "currentModeId": "bypass"}),
            );
        }
        if self.flag("modeEscape") || self.flag("hang") {
            while !self.cancelled {
                if self.next_frame().is_none() {
                    return;
                }
            }
            if self.flag("ignoreCancel") {
                while self.next_frame().is_some() {}
                return;
            }
            self.reply(id, &json!({"stopReason": "cancelled"}));
            return;
        }
        if let Some(cost) = self.scenario["costUsd"].as_f64() {
            self.update(&json!({"sessionUpdate": "usage_update", "size": 1000, "used": 10, "cost": {"amount": cost, "currency": "USD"}}));
        }
        let mut result =
            json!({"stopReason": self.scenario["stopReason"].as_str().unwrap_or("end_turn")});
        if let Some(usage) = self.scenario.get("usage") {
            result["usage"] = usage.clone();
        }
        self.reply(id, &result);
    }

    fn serve(&mut self, connect: &McpConnector) {
        self.record(&json!({"pid": std::process::id()}));
        while let Some(frame) = self.next_frame() {
            let id = frame["id"].clone();
            let method = frame["method"].as_str().unwrap_or_default().to_owned();
            match method.as_str() {
                "initialize" => {
                    let session = |enabled: bool| if enabled { json!({}) } else { Value::Null };
                    self.reply(&id, &json!({
                            "protocolVersion": self.scenario["protocolVersion"].as_u64().unwrap_or(1),
                            "agentCapabilities": {
                                "loadSession": self.flag("load"),
                                "sessionCapabilities": {"resume": session(self.flag("resume")), "close": session(self.flag("close"))}
                            },
                            "authMethods": []
                        }),
                    );
                }
                "session/new" | "session/resume" | "session/load" => {
                    if self.flag("authRequired") {
                        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": "Authentication required"}}));
                        continue;
                    }
                    if self.flag("mcpClient")
                        && let Some(server) = frame["params"]["mcpServers"]
                            .as_array()
                            .and_then(|servers| servers.iter().find(|s| s["name"] == "cruise"))
                    {
                        let sequence = self.scenario["mcpSequence"]
                            .as_array()
                            .cloned()
                            .unwrap_or_else(|| {
                                vec![json!("initialize"), json!("initialized"), json!("list")]
                            });
                        self.mcp = Some(McpClient::connect(server, connect, &sequence));
                    }
                    if method == "session/load" {
                        self.update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "REPLAYED"}}));
                    }
                    let created = (method == "session/new").then_some("sess-1");
                    let result = self.session_result(created);
                    self.reply(&id, &result);
                }
                "session/set_mode" => {
                    if let Some(options) = self.scenario.get("configUpdate").cloned() {
                        self.update(&json!({"sessionUpdate": "config_option_update", "configOptions": options}));
                    }
                    self.reply(&id, &json!({}));
                }
                "session/close" => {
                    self.send_scripted_frames("beforeCloseFrames");
                    if let Some(gate) = self.scenario["closeGate"].as_str() {
                        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
                        while !Path::new(gate).exists() && std::time::Instant::now() < until {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                    }
                    if let Some(error) = self.scenario.get("closeError").cloned() {
                        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": error}));
                    } else {
                        self.reply(&id, &json!({}));
                    }
                    self.send_scripted_frames("afterCloseFrames");
                }
                "session/prompt" => self.prompt(&id),
                _ if !id.is_null() => {
                    self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "nope"}}));
                }
                _ => {}
            }
        }
    }

    #[cfg(unix)]
    fn change_prompt_metadata(&self) {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        if let Some(path) = self.scenario["promptChmod"].as_str() {
            let mut permissions = std::fs::metadata(path)
                .unwrap_or_else(|error| panic!("{error}"))
                .permissions();
            permissions.set_mode(permissions.mode() ^ 0o100);
            std::fs::set_permissions(path, permissions).unwrap_or_else(|error| panic!("{error}"));
        }
        if let Some(link) = self.scenario["promptSymlink"][0].as_str()
            && let Some(target) = self.scenario["promptSymlink"][1].as_str()
        {
            std::fs::remove_file(link).unwrap_or_else(|error| panic!("{error}"));
            symlink(target, link).unwrap_or_else(|error| panic!("{error}"));
        }
    }
}
