//! Feasibility probe for jcode's direct SDK launch, not a Cruise workflow.
#![cfg(all(unix, feature = "microvm-experimental"))]

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use jcode_sdk::{ApiEvent, JcodeClient, LaunchOptions, SessionToolDefinition, ToolConfiguration};
use serde_json::json;

const PROMPT: &str = "MICROVM_SDK_FIXTURE_REQUEST";
const CUSTOM: &str = "sdk_fixture_registered";
const CUSTOM_OUTPUT: &str = "SDK_FIXTURE_REGISTERED_OK";

fn require<T, E: std::fmt::Debug>(result: Result<T, E>, context: impl std::fmt::Display) -> T {
    match result {
        Ok(value) => value,
        Err(error) => panic!("{context}: {error:?}"),
    }
}

#[test]
#[ignore = "requires the checksum-pinned host release in MICROVM_JCODE_HOST"]
fn pinned_host_sdk_worker() {
    // Python bounds each child (including the SDK-launched process tree) and
    // supplies a scrubbed environment before the SDK starts any processes.
    if let Some(options_path) = env::var_os("MICROVM_SDK_CHILD_OPTIONS") {
        run_sdk_turn(Path::new(&options_path));
        return;
    }
    let executable = require(env::current_exe(), "locate SDK fixture executable");
    let output = Command::new("python3")
        .arg("-B")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/microvm_isolation/sdk_probe.py"
        ))
        .arg(executable)
        .output();
    let output = require(output, "run SDK fixture with Python 3");
    println!("{}", String::from_utf8_lossy(&output.stdout));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[derive(serde::Deserialize)]
struct Options {
    binary: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
    model: String,
    worker: String,
    workdir: String,
    register_tool: bool,
    disable_write: bool,
}

fn run_sdk_turn(options_path: &Path) {
    let bytes = require(
        std::fs::read(options_path),
        format_args!("read SDK options from {}", options_path.display()),
    );
    let Options {
        binary,
        home,
        workspace,
        model,
        worker,
        workdir,
        register_tool,
        disable_write,
    } = require(
        serde_json::from_slice(&bytes),
        format_args!("parse SDK options from {}", options_path.display()),
    );
    let client = JcodeClient::launch(LaunchOptions {
        binary: Some(binary),
        jcode_home: Some(home),
        working_dir: Some(workspace),
        inherit_logins: false,
        inherit_stderr: true,
        env: [
            ("JCODE_EXEC_WORKER".into(), worker.into()),
            ("JCODE_EXEC_WORKDIR".into(), workdir.into()),
        ]
        .into(),
        startup_timeout: Duration::from_secs(15),
        request_timeout: Some(Duration::from_secs(15)),
        ..Default::default()
    });
    let client = require(client, "launch private pinned jcode using SDK");
    let session = require(client.create_session(None), "create SDK session");
    let id = &session.session_id;
    configure_sdk_tools(&client, id, register_tool, disable_write);
    require(
        client.set_model(id, &model),
        "select synthetic provider model",
    );
    let events = client.events(Some(id));
    require(
        client.send_message(id, PROMPT, Vec::new(), None),
        "send fixture turn",
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut text = String::new();
    let mut callbacks = 0;
    while Instant::now() < deadline {
        match events.next_timeout(Duration::from_millis(100)) {
            Some(ApiEvent::TextDelta { text: delta, .. }) => text.push_str(&delta),
            Some(ApiEvent::ToolCall {
                session_id,
                call_id,
                name,
                input,
            }) => {
                assert!(register_tool);
                assert_eq!(session_id, *id);
                assert_eq!(name, CUSTOM);
                assert_eq!(input, json!({"marker": "sdk-fixture"}));
                callbacks += 1;
                require(
                    client.submit_tool_result(id, &call_id, CUSTOM_OUTPUT, None),
                    "answer SDK callback",
                );
            }
            Some(ApiEvent::TurnStopped {
                reason, message, ..
            }) => println!("SDK_TURN_STOPPED {reason:?} {message:?}"),
            Some(ApiEvent::Error { code, message }) => println!("SDK_API_ERROR {code:?} {message}"),
            Some(ApiEvent::TurnDone { .. }) => {
                assert_eq!(callbacks, usize::from(register_tool));
                println!("SDK_TURN_DONE {text}");
                return;
            }
            None => assert!(!client.is_closed(), "SDK disconnected mid-turn"),
            _ => {}
        }
    }
    panic!("SDK turn did not finish: {text}");
}

fn configure_sdk_tools(client: &JcodeClient, id: &str, register_tool: bool, disable_write: bool) {
    if !register_tool && !disable_write {
        return;
    }
    let custom = if register_tool {
        let schema = json!({
            "type": "object",
            "properties": {"marker": {"type": "string"}},
            "required": ["marker"]
        });
        let serde_json::Value::Object(parameters) = schema else {
            panic!("SDK callback fixture schema must be an object: {schema}");
        };
        vec![SessionToolDefinition {
            name: CUSTOM.into(),
            description: "Synthetic SDK callback fixture".into(),
            parameters,
        }]
    } else {
        Vec::new()
    };
    require(
        client.configure_tools(
            id,
            ToolConfiguration {
                custom,
                disabled: if disable_write {
                    vec!["write".into()]
                } else {
                    Vec::new()
                },
                ..Default::default()
            },
        ),
        "configure SDK tools",
    );
}
