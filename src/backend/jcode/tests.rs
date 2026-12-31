#![cfg(unix)]

use super::*;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use jcode_sdk::api::{
    API_VERSION_MAJOR, ApiRequest, ClientFrame, ErrorCode, ModelRouteInfo, ServerFrame,
    SessionInfo, read_frame, write_frame,
};
use jcode_sdk::{ConnectOptions, Error, ErrorKind, JcodeClient, Transport};
use serde_json::json;
use tempfile::TempDir;

struct PairTransport(UnixStream);

impl Transport for PairTransport {
    fn split(
        self: Box<Self>,
    ) -> jcode_sdk::Result<(Box<dyn BufRead + Send>, Box<dyn Write + Send>)> {
        let writer = self
            .0
            .try_clone()
            .map_err(|error| Error::new(ErrorKind::Transport, error.to_string()))?;
        Ok((Box::new(BufReader::new(self.0)), Box::new(writer)))
    }
}

fn fake_harness(handle: impl FnMut(&ClientFrame, &mut UnixStream) + Send + 'static) -> JcodeClient {
    fake_harness_with_capabilities(
        vec!["sessions".to_string(), "session_tools".to_string()],
        handle,
    )
}

fn fake_harness_with_capabilities(
    capabilities: Vec<String>,
    mut handle: impl FnMut(&ClientFrame, &mut UnixStream) + Send + 'static,
) -> JcodeClient {
    let (client, server) = UnixStream::pair().unwrap_or_else(|error| panic!("{error}"));
    std::thread::spawn(move || {
        let mut reader =
            BufReader::new(server.try_clone().unwrap_or_else(|error| panic!("{error}")));
        let mut writer = server;
        while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
            if matches!(&frame.request, ApiRequest::Hello { .. }) {
                send_reply(
                    &frame,
                    jcode_sdk::api::ApiEvent::HelloOk {
                        version: API_VERSION_MAJOR,
                        server: "jcode-harness-api-bridge/0.1.0".to_string(),
                        capabilities: capabilities.clone(),
                    },
                    &mut writer,
                );
                continue;
            }
            handle(&frame, &mut writer);
        }
    });
    JcodeClient::connect_with(
        Box::new(PairTransport(client)),
        ConnectOptions {
            request_timeout: Some(Duration::from_secs(5)),
            ensure_runtime: false,
            ..Default::default()
        },
    )
    .unwrap_or_else(|error| panic!("{error}"))
}

#[test]
fn ordinary_sdk_errors_recommend_the_managed_install() {
    assert_sdk_remedies(
        &LaunchMode::Default,
        "cruise install jcode",
        "checksum-verified MicroVM host jcode release",
    );
}

#[cfg(feature = "microvm-experimental")]
#[test]
fn microvm_sdk_errors_recommend_checking_the_pinned_release() {
    assert_sdk_remedies(
        &LaunchMode::MicroVm(microvm::Guest {
            worker_command: String::new(),
            workdir: String::new(),
            base_commit: String::new(),
            branch: String::new(),
        }),
        "checksum-verified MicroVM host jcode release",
        "cruise install jcode",
    );
}

fn assert_sdk_remedies(mode: &LaunchMode, expected: &str, unexpected: &str) {
    for kind in [
        ErrorKind::JcodeNotFound,
        ErrorKind::HandshakeFailed,
        ErrorKind::Harness(ErrorCode::UnsupportedVersion),
    ] {
        let error = Error::new(kind, "fixture SDK detail");
        let message = sdk_startup_error(mode, &error);
        assert!(message.starts_with("could not start the jcode SDK runtime;"));
        assert!(message.ends_with(&error.to_string()), "{message}");
        assert!(
            message.contains(expected) && !message.contains(unexpected),
            "{message}"
        );
    }
    let error = Error::new(ErrorKind::Timeout, "fixture timeout");
    assert_eq!(
        sdk_startup_error(mode, &error),
        format!("could not start the jcode SDK runtime: {error}")
    );
    for (capabilities, missing) in [
        (vec![], "sessions"),
        (vec!["sessions".into()], "session tools"),
    ] {
        let client =
            fake_harness_with_capabilities(capabilities, |_, _| panic!("unexpected SDK request"));
        let mut recorded = false;
        let Err(message) = check_sdk_capabilities(&client, true, mode, &mut recorded) else {
            panic!("SDK unexpectedly supported {missing}");
        };
        assert!(recorded);
        assert!(message.starts_with(&format!("the jcode harness does not support {missing};")));
        assert!(
            message.contains(expected) && !message.contains(unexpected),
            "{message}"
        );
    }
}

fn send_reply<W: Write>(frame: &ClientFrame, event: jcode_sdk::ApiEvent, writer: &mut W) {
    write_frame(
        writer,
        &ServerFrame {
            v: API_VERSION_MAJOR,
            reply_to: Some(frame.id),
            event,
        },
    )
    .unwrap_or_else(|error| panic!("{error}"));
}

fn send_event<W: Write>(event: jcode_sdk::ApiEvent, writer: &mut W) {
    write_frame(
        writer,
        &ServerFrame {
            v: API_VERSION_MAJOR,
            reply_to: None,
            event,
        },
    )
    .unwrap_or_else(|error| panic!("{error}"));
}

fn session(id: &str) -> SessionInfo {
    SessionInfo {
        user_connected: false,
        edit_stats: None,
        parent_session_id: None,
        agent_label: None,
        swarm_status: None,
        session_id: id.to_string(),
        working_dir: None,
        title: None,
        status: "idle".to_string(),
        transcript_bytes: None,
        saved: false,
        updated_at_ms: None,
        last_active_at_ms: None,
        archived: false,
        archived_at_ms: None,
        save_label: None,
    }
}

#[cfg(feature = "microvm-experimental")]
pub(super) fn microvm_attached_fixture() -> Option<JcodeClient> {
    let reported = std::env::var("MICROVM_TEST_ATTACHED_CWD").ok()?;
    let working_dir = (!reported.is_empty()).then_some(reported);
    Some(fake_harness(move |frame, writer| match &frame.request {
        ApiRequest::AttachSession { session_id } => send_reply(
            frame,
            jcode_sdk::ApiEvent::Attached {
                session: SessionInfo {
                    working_dir: working_dir.clone(),
                    ..session(session_id)
                },
            },
            writer,
        ),
        request => panic!("unexpected request after fixture Attached response: {request:?}"),
    }))
}

fn session_home() -> (TempDir, SessionHome) {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_root = source_home.join(SESSION_HOME_DIR);
    let storage_home = storage_root.join("test-session");
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    (
        temp,
        SessionHome {
            source_home,
            storage_root,
            storage_home,
            expected_home: None,
            temporary_alias: None,
            stable_alias_root: None,
            fresh: true,
            resume_session_found: false,
            active_lock: None,
        },
    )
}

type TurnWorkerResult = (
    std::result::Result<StreamChunk, String>,
    Option<String>,
    TempDir,
);
type TurnWorker = JoinHandle<TurnWorkerResult>;

fn spawn_turn(
    client: JcodeClient,
    config: JcodeRunnerConfig,
) -> (Receiver<StreamChunk>, TurnWorker) {
    let (tx, rx) = sync_channel(0);
    let (temp, mut home) = session_home();
    let worker = std::thread::spawn(move || {
        let mut turn = TurnState::default();
        let result = run_client_turn(
            &client,
            (&config, &LaunchMode::Default),
            "do the task",
            &tx,
            &mut home,
            &mut turn,
        );
        (result, turn.session_id, temp)
    });
    (rx, worker)
}

#[test]
fn disconnected_create_session_is_a_pre_send_failure() {
    let client = fake_harness(|frame, socket| {
        assert!(matches!(&frame.request, ApiRequest::CreateSession { .. }));
        socket
            .shutdown(std::net::Shutdown::Both)
            .unwrap_or_else(|error| panic!("{error}"));
    });
    let (_chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    let (result, session, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert!(
        matches!(result, Ok(StreamChunk::Unstarted(_))),
        "{result:?}"
    );
    assert!(session.is_none());
}

fn send_text_after_accept<W: Write>(writer: &mut W, session_id: &str) {
    send_event(
        jcode_sdk::ApiEvent::TextDelta {
            session_id: session_id.to_string(),
            text: "finished".to_string(),
            message_id: Some("message-1".to_string()),
        },
        writer,
    );
    send_event(
        jcode_sdk::ApiEvent::TextDone {
            session_id: session_id.to_string(),
            message_id: Some("message-1".to_string()),
        },
        writer,
    );
    send_event(
        jcode_sdk::ApiEvent::TurnDone {
            session_id: session_id.to_string(),
            pending_soft_interrupts: None,
        },
        writer,
    );
}

fn send_message_accepted<W: Write>(writer: &mut W, session_id: &str) {
    send_event(
        jcode_sdk::ApiEvent::MessageAccepted {
            session_id: session_id.to_string(),
        },
        writer,
    );
}

fn model_settings_harness(requests: Arc<Mutex<Vec<&'static str>>>, fail: bool) -> JcodeClient {
    fake_harness(move |frame, writer| {
        let mut seen = requests.lock().unwrap_or_else(|error| panic!("{error}"));
        match &frame.request {
            ApiRequest::CreateSession { .. } => send_reply(
                frame,
                jcode_sdk::api::ApiEvent::Attached {
                    session: session("models"),
                },
                writer,
            ),
            ApiRequest::Ping => send_reply(frame, jcode_sdk::api::ApiEvent::Ok, writer),
            ApiRequest::GetRuntimeInfo { session_id } => {
                seen.push("runtime");
                send_reply(
                    frame,
                    jcode_sdk::api::ApiEvent::RuntimeInfo {
                        session_id: session_id.clone(),
                        provider: None,
                        model: None,
                        reasoning_effort: None,
                        auth_method: None,
                        routes: vec![ModelRouteInfo {
                            model: "cheap-model".to_string(),
                            provider: "OpenAI-compatible".to_string(),
                            api_method: "openai-compatible:minimax".to_string(),
                            available: true,
                            detail: String::new(),
                            usage: None,
                        }],
                    },
                    writer,
                );
            }
            ApiRequest::SetModel { model, .. } => {
                seen.push("model");
                assert_eq!(model, "openai:main-model");
                send_reply(frame, jcode_sdk::api::ApiEvent::Ok, writer);
            }
            ApiRequest::SetReasoningEffort { effort, .. } => {
                seen.push("effort");
                assert_eq!(effort, "high");
                send_reply(frame, jcode_sdk::api::ApiEvent::Ok, writer);
            }
            ApiRequest::RuntimeCommand {
                session_id,
                command,
                args,
            } => {
                seen.push("swarm");
                assert_eq!(session_id, "models");
                assert_eq!(*command, jcode_sdk::api::RuntimeCommand::Agents);
                assert_eq!(args, &["swarm", "minimax:cheap-model"]);
                let event = if fail {
                    jcode_sdk::api::ApiEvent::Error {
                        code: ErrorCode::Internal,
                        message: "swarm rejected".to_string(),
                    }
                } else {
                    jcode_sdk::api::ApiEvent::RuntimeCommandResult {
                        session_id: session_id.clone(),
                        command: *command,
                        data: json!({}),
                        message: "configured".to_string(),
                    }
                };
                send_reply(frame, event, writer);
            }
            ApiRequest::SendMessage { session_id, .. } => {
                seen.push("send");
                send_message_accepted(writer, session_id);
                send_text_after_accept(writer, session_id);
            }
            request => panic!("unexpected request: {request:?}"),
        }
    })
}

#[test]
fn subagent_model_uses_agents_swarm_after_model_and_effort() {
    for (main_model, subagent_model, fail) in [
        (true, true, false),
        (false, true, false),
        (true, false, false),
        (false, false, false),
        (true, true, true),
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let client = model_settings_harness(Arc::clone(&seen), fail);
        let (chunks, worker) = spawn_turn(
            client,
            JcodeRunnerConfig {
                model: main_model.then(|| "main-model".to_string()),
                provider: Some("openai".to_string()),
                effort: Some(EffortLevel::High),
                subagent_model: subagent_model.then(|| "cheap-model".to_string()),
                subagent_provider: Some("minimax".to_string()),
                ..Default::default()
            },
        );
        assert!(matches!(
            chunks.recv().unwrap_or_else(|error| panic!("{error}")),
            StreamChunk::Session(_)
        ));
        if !fail {
            assert!(matches!(
                chunks.recv().unwrap_or_else(|error| panic!("{error}")),
                StreamChunk::Delta(_)
            ));
        }
        let (result, _, _home) = worker
            .join()
            .unwrap_or_else(|_| panic!("turn worker panicked"));
        if fail {
            assert!(
                matches!(result, Err(message) if message.contains("failed to set the jcode subagent model:") && message.contains("swarm rejected"))
            );
        } else {
            assert!(matches!(result, Ok(StreamChunk::Done(_))));
        }
        let mut expected = Vec::new();
        if main_model || subagent_model {
            expected.push("runtime");
        }
        if main_model {
            expected.push("model");
        }
        expected.push("effort");
        if subagent_model {
            expected.push("swarm");
        }
        if !fail {
            expected.push("send");
        }
        assert_eq!(
            *seen.lock().unwrap_or_else(|error| panic!("{error}")),
            expected
        );
    }
}
#[test]
fn jcode_capability_errors_name_the_required_runtime_floor() {
    let client =
        fake_harness_with_capabilities(vec!["session_tools".to_string()], |frame, _writer| {
            panic!("unexpected request: {:?}", frame.request)
        });
    let (_chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    let (result, session_id, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert!(session_id.is_none());
    assert!(
        matches!(result, Err(message) if message.contains("sessions") && message.contains("0.88.0"))
    );

    let client = fake_harness_with_capabilities(vec!["sessions".to_string()], |frame, _writer| {
        panic!("unexpected request: {:?}", frame.request)
    });
    let (_chunks, worker) = spawn_turn(
        client,
        JcodeRunnerConfig {
            tools: vec![skip_tool(Arc::new(Mutex::new(None)))],
            ..Default::default()
        },
    );
    let (result, session_id, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert!(session_id.is_none());
    assert!(
        matches!(result, Err(message) if message.contains("session tools") && message.contains("0.88.0"))
    );
}

fn skip_tool(reason_store: Arc<Mutex<Option<String>>>) -> CruiseTool {
    crate::sdk_tools::skip_step_tool(reason_store)
}

#[test]
fn session_tool_round_trip_records_skip_step_and_final_text() {
    let reason_store = Arc::new(Mutex::new(None));
    let configured_tools = Arc::new(Mutex::new(Vec::new()));
    let configured_tools_for_harness = Arc::clone(&configured_tools);
    let client = fake_harness(move |frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => {
            send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session("s1"),
                },
                writer,
            );
        }
        ApiRequest::ConfigureTools { tools, .. } => {
            let names = tools.custom.iter().map(|tool| tool.name.clone()).collect();
            *configured_tools_for_harness
                .lock()
                .unwrap_or_else(|error| panic!("{error}")) = names;
            send_reply(frame, jcode_sdk::ApiEvent::Ok, writer);
        }
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_event(
                jcode_sdk::ApiEvent::ToolCall {
                    session_id: session_id.clone(),
                    call_id: "call-1".to_string(),
                    name: "skip_step".to_string(),
                    input: json!({"reason": "the workflow requires no changes"}),
                },
                writer,
            );
        }
        ApiRequest::ToolResult { .. } => {
            send_reply(frame, jcode_sdk::ApiEvent::Ok, writer);
            send_text_after_accept(writer, "s1");
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let config = JcodeRunnerConfig {
        tools: vec![skip_tool(Arc::clone(&reason_store))],
        ..Default::default()
    };
    let (chunks, worker) = spawn_turn(client, config);

    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "s1")
    );
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Delta(text) if text == "finished")
    );
    let (result, id, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert_eq!(id.as_deref(), Some("s1"));
    assert!(matches!(result, Ok(StreamChunk::Done(text)) if text == "finished"));
    assert_eq!(
        reason_store
            .lock()
            .unwrap_or_else(|error| panic!("{error}"))
            .as_deref(),
        Some("the workflow requires no changes")
    );
    assert_eq!(
        *configured_tools
            .lock()
            .unwrap_or_else(|error| panic!("{error}")),
        ["skip_step"]
    );
}

/// Run one turn whose text events are `(message_id, event)` in order.
fn turn_text(events: Vec<jcode_sdk::ApiEvent>) -> String {
    let client = fake_harness(move |frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => send_reply(
            frame,
            jcode_sdk::ApiEvent::Attached {
                session: session("s1"),
            },
            writer,
        ),
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            for event in &events {
                send_event(event.clone(), writer);
            }
            send_event(
                jcode_sdk::ApiEvent::TurnDone {
                    session_id: session_id.clone(),
                    pending_soft_interrupts: None,
                },
                writer,
            );
        }
        _ => send_reply(frame, jcode_sdk::ApiEvent::Ok, writer),
    });
    let (chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    while chunks.recv().is_ok() {}
    let (result, _, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    match result {
        Ok(StreamChunk::Done(text)) => text,
        other => panic!("{other:?}"),
    }
}

fn finished_message(id: &str, text: &str) -> [jcode_sdk::ApiEvent; 2] {
    [
        jcode_sdk::ApiEvent::TextDelta {
            session_id: "s1".to_string(),
            text: text.to_string(),
            message_id: Some(id.to_string()),
        },
        jcode_sdk::ApiEvent::TextDone {
            session_id: "s1".to_string(),
            message_id: Some(id.to_string()),
        },
    ]
}

#[test]
fn done_carries_every_message_of_the_turn_not_only_the_last() {
    const REPORT: &str = "# Consolidated Findings\n\n## Worklist\n\n### W1 | critical | src/queue.rs:88\n- contributing findings: REV-1\n\n### W2 | minor | docs/usage.md:31\n- contributing findings: DOC-1\n";
    const CLOSING: &str = "The worklist report was delivered and recorded as complete.";
    let mut events = finished_message("text-1", REPORT).to_vec();
    events.push(jcode_sdk::ApiEvent::ToolStart {
        session_id: "s1".to_string(),
        call_id: "call-1".to_string(),
        name: "bash".to_string(),
    });
    events.extend(finished_message("text-2", CLOSING));
    assert_eq!(
        turn_text(events),
        format!("{}\n\n{CLOSING}", REPORT.trim_end())
    );
    // A single message, including its trailing newline, is unchanged.
    assert_eq!(
        turn_text(finished_message("text-1", REPORT).to_vec()),
        REPORT
    );
}

#[test]
fn a_retracted_message_leaves_the_turn_text() {
    let mut events = finished_message("text-1", "draft").to_vec();
    events.push(jcode_sdk::ApiEvent::TextReplace {
        session_id: "s1".to_string(),
        text: String::new(),
        message_id: Some("text-1".to_string()),
    });
    events.extend(finished_message("text-2", "answer"));
    assert_eq!(turn_text(events), "answer");
}

#[test]
fn attaching_a_session_reapplies_tools_and_dispatches_them() {
    let reason_store = Arc::new(Mutex::new(None));
    let configured = Arc::new(AtomicBool::new(false));
    let configured_in_harness = Arc::clone(&configured);
    let client = fake_harness(move |frame, writer| match &frame.request {
        ApiRequest::AttachSession { session_id } => {
            assert_eq!(session_id, "persisted-session");
            send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session(session_id),
                },
                writer,
            );
        }
        ApiRequest::ConfigureTools { tools, .. } => {
            assert_eq!(
                tools.custom.first().map(|tool| tool.name.as_str()),
                Some("skip_step")
            );
            configured_in_harness.store(true, Ordering::SeqCst);
            send_reply(frame, jcode_sdk::ApiEvent::Ok, writer);
        }
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_event(
                jcode_sdk::ApiEvent::ToolCall {
                    session_id: session_id.clone(),
                    call_id: "resume-call".to_string(),
                    name: "skip_step".to_string(),
                    input: json!({"reason": "the resumed workflow also needs no changes"}),
                },
                writer,
            );
        }
        ApiRequest::ToolResult { .. } => {
            send_reply(frame, jcode_sdk::ApiEvent::Ok, writer);
            send_text_after_accept(writer, "persisted-session");
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let config = JcodeRunnerConfig {
        resume_session_id: Some("persisted-session".to_string()),
        tools: vec![skip_tool(Arc::clone(&reason_store))],
        ..Default::default()
    };
    let (chunks, worker) = spawn_turn(client, config);
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "persisted-session")
    );
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Delta(text) if text == "finished")
    );
    let (result, id, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert_eq!(id.as_deref(), Some("persisted-session"));
    assert!(matches!(result, Ok(StreamChunk::Done(text)) if text == "finished"));
    assert!(configured.load(Ordering::SeqCst));
    assert_eq!(
        reason_store
            .lock()
            .unwrap_or_else(|error| panic!("{error}"))
            .as_deref(),
        Some("the resumed workflow also needs no changes")
    );
}
#[test]
fn missing_saved_session_starts_a_fresh_session() {
    let client = fake_harness(|frame, writer| match &frame.request {
        ApiRequest::AttachSession { session_id } => {
            assert_eq!(session_id, "legacy-plan-session");
            send_reply(
                frame,
                jcode_sdk::ApiEvent::Error {
                    code: ErrorCode::UnknownSession,
                    message: "Unknown session 'legacy-plan-session'".to_string(),
                },
                writer,
            );
        }
        ApiRequest::CreateSession { .. } => send_reply(
            frame,
            jcode_sdk::ApiEvent::Attached {
                session: session("fresh-plan-session"),
            },
            writer,
        ),
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_text_after_accept(writer, session_id);
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let (chunks, worker) = spawn_turn(
        client,
        JcodeRunnerConfig {
            resume_session_id: Some("legacy-plan-session".to_string()),
            ..Default::default()
        },
    );
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "fresh-plan-session")
    );
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Delta(text) if text == "finished")
    );
    let (result, session_id, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert_eq!(session_id.as_deref(), Some("fresh-plan-session"));
    assert!(matches!(result, Ok(StreamChunk::Done(text)) if text == "finished"));
}
#[test]
fn context_limit_error_event_is_not_a_rate_limit() {
    let client = fake_harness(|frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => send_reply(
            frame,
            jcode_sdk::ApiEvent::Attached {
                session: session("context-limit"),
            },
            writer,
        ),
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_event(
                jcode_sdk::ApiEvent::TurnStopped {
                    session_id: session_id.clone(),
                    reason: TurnStopReason::LimitReached,
                    message: "Context limit exceeded after 3 compaction retries".to_string(),
                    provider_stop_reason: None,
                },
                writer,
            );
            send_event(
                jcode_sdk::ApiEvent::Error {
                    code: ErrorCode::Internal,
                    message: "provider rejected the turn".to_string(),
                },
                writer,
            );
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let (chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "context-limit")
    );
    let (result, _, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert!(
        matches!(result, Ok(StreamChunk::Error(message)) if message.contains("Context limit exceeded"))
    );
}

#[test]
fn turn_stop_reason_preserves_limit_classification() {
    let client = fake_harness(|frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => {
            send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session("limit"),
                },
                writer,
            );
        }
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_event(
                jcode_sdk::ApiEvent::TurnStopped {
                    session_id: session_id.clone(),
                    reason: TurnStopReason::LimitReached,
                    message: "HTTP 429 rate limit exceeded".to_string(),
                    provider_stop_reason: None,
                },
                writer,
            );
            send_event(
                jcode_sdk::ApiEvent::Error {
                    code: ErrorCode::Internal,
                    message: "HTTP 429 Too Many Requests".to_string(),
                },
                writer,
            );
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let (chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "limit")
    );
    let (result, _, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert!(
        matches!(result, Ok(StreamChunk::Limit(LimitError { provider, .. })) if provider == "jcode")
    );
}
#[test]
fn context_limit_stop_is_not_a_retryable_limit() {
    let result = stop_chunk(
        TurnStopReason::LimitReached,
        "Context limit exceeded after 3 compaction retries".to_string(),
        None,
    );
    assert!(
        matches!(result, StreamChunk::Error(message) if message.contains("Context limit exceeded"))
    );
}

#[test]
fn provider_error_text_is_classified_for_fallback() {
    let client = fake_harness(|frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => {
            send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session("missing"),
                },
                writer,
            );
        }
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_event(
                jcode_sdk::ApiEvent::Error {
                    code: ErrorCode::Internal,
                    message: "HTTP 404 model not found".to_string(),
                },
                writer,
            );
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let (chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "missing")
    );
    let (result, _, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    let Ok(StreamChunk::Error(message)) = result else {
        panic!("expected the provider error");
    };
    assert_eq!(
        jcode_fallback::classify_retryable(&message),
        Some(jcode_fallback::RetryClass::ModelMissing)
    );
}

#[test]
fn cancellation_requests_session_cancel_before_returning() {
    let (message_accepted_tx, message_accepted_rx) = sync_channel(1);
    let (cancelled_session_tx, cancelled_session_rx) = sync_channel(1);
    let client = fake_harness(move |frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => {
            send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session("cancel-me"),
                },
                writer,
            );
        }
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            let _ = message_accepted_tx.send(());
        }
        ApiRequest::Cancel { session_id } => {
            let _ = cancelled_session_tx.send(session_id.clone());
            send_reply(frame, jcode_sdk::ApiEvent::Ok, writer);
            send_event(
                jcode_sdk::ApiEvent::TurnStopped {
                    session_id: session_id.clone(),
                    reason: TurnStopReason::Interrupted,
                    message: "cancelled by client".to_string(),
                    provider_stop_reason: None,
                },
                writer,
            );
            send_event(
                jcode_sdk::ApiEvent::TurnDone {
                    session_id: session_id.clone(),
                    pending_soft_interrupts: None,
                },
                writer,
            );
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let token = CancellationToken::new();
    let (chunks, worker) = spawn_turn(
        client,
        JcodeRunnerConfig {
            cancel: Some(token.clone()),
            ..Default::default()
        },
    );
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "cancel-me")
    );
    if let Err(error) = message_accepted_rx.recv_timeout(Duration::from_secs(5)) {
        token.cancel();
        drop(
            worker
                .join()
                .unwrap_or_else(|_| panic!("turn worker panicked")),
        );
        panic!("jcode did not accept the session message before cancellation: {error:?}");
    }
    token.cancel();
    let (result, _, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert_eq!(
        cancelled_session_rx.try_recv().ok().as_deref(),
        Some("cancel-me"),
        "cancellation must target the active session"
    );
    assert!(matches!(result, Ok(StreamChunk::Error(message)) if message.contains("Interrupted")));
}
#[test]
fn abandoned_delta_stream_cancels_the_active_session() {
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let cancel_in_harness = Arc::clone(&saw_cancel);
    let client = fake_harness(move |frame, writer| match &frame.request {
        ApiRequest::CreateSession { .. } => send_reply(
            frame,
            jcode_sdk::ApiEvent::Attached {
                session: session("abandoned"),
            },
            writer,
        ),
        ApiRequest::SendMessage { session_id, .. } => {
            send_message_accepted(writer, session_id);
            send_event(
                jcode_sdk::ApiEvent::TextDelta {
                    session_id: session_id.clone(),
                    text: "unconsumed".to_string(),
                    message_id: Some("message-1".to_string()),
                },
                writer,
            );
        }
        ApiRequest::Cancel { .. } => {
            cancel_in_harness.store(true, Ordering::SeqCst);
            send_reply(frame, jcode_sdk::ApiEvent::Ok, writer);
        }
        request => panic!("unexpected request: {request:?}"),
    });
    let (chunks, worker) = spawn_turn(client, JcodeRunnerConfig::default());
    assert!(
        matches!(chunks.recv().unwrap_or_else(|error| panic!("{error}")), StreamChunk::Session(id) if id == "abandoned")
    );
    drop(chunks);
    let (result, _, _home) = worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"));
    assert!(saw_cancel.load(Ordering::SeqCst));
    assert!(matches!(result, Err(message) if message.contains("output stream was closed")));
}

#[test]
fn model_routes_keep_provider_prefixes_and_resolve_profiles() {
    let route = ModelRouteInfo {
        model: "cheap-model".to_string(),
        provider: "OpenAI-compatible".to_string(),
        api_method: "openai-compatible:minimax".to_string(),
        available: true,
        detail: String::new(),
        usage: None,
    };
    assert_eq!(
        model_switch_request(Some("anthropic-api"), "claude-opus", &[]),
        "claude-api:claude-opus"
    );
    assert_eq!(
        model_switch_request(Some("openai"), "gpt-5-mini", &[]),
        "openai:gpt-5-mini"
    );
    assert_eq!(
        model_switch_request(Some("minimax"), "cheap-model", &[route]),
        "minimax:cheap-model"
    );
    let parsed = parse_model_ref(Some("openrouter/meta-llama/model:free"))
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(parsed.0.as_deref(), Some("openrouter"));
    assert_eq!(parsed.1.as_deref(), Some("meta-llama/model:free"));
    assert_eq!(parsed.2, None);
}

#[test]
fn sdk_child_environment_keeps_workflow_env_and_forces_required_overrides() {
    let workflow = HashMap::from([
        (
            "CRUISE_GUARD_COMMON_DIR".to_string(),
            "/tmp/guard".to_string(),
        ),
        ("GIT_CONFIG_COUNT".to_string(), "1".to_string()),
        (JCODE_HOME_ENV.to_string(), "/tmp/action-jcode".to_string()),
        (NO_TELEMETRY_ENV.to_string(), "0".to_string()),
        (OPENAI_SERVICE_TIER_ENV.to_string(), String::new()),
        (JCODE_CHECK_UPDATES_ENV.to_string(), "1".to_string()),
    ]);
    let env = launch_environment(
        &workflow,
        None,
        None,
        true,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );
    assert_eq!(
        env.get(OsStr::new("CRUISE_GUARD_COMMON_DIR"))
            .and_then(|value| value.to_str()),
        Some("/tmp/guard")
    );
    assert_eq!(
        env.get(OsStr::new("GIT_CONFIG_COUNT"))
            .and_then(|value| value.to_str()),
        Some("1")
    );
    assert!(!env.contains_key(OsStr::new(JCODE_HOME_ENV)));
    assert_eq!(
        env.get(OsStr::new(NO_TELEMETRY_ENV))
            .and_then(|value| value.to_str()),
        Some("1")
    );
    assert_eq!(
        env.get(OsStr::new(OPENAI_SERVICE_TIER_ENV))
            .and_then(|value| value.to_str()),
        Some("")
    );
}

#[test]
fn launch_environment_preserves_the_workflow_disabled_tools_policy() {
    let expected = "bash,macos_computer_use";
    let env = launch_environment(
        &HashMap::from([("JCODE_DISABLED_TOOLS".to_string(), expected.to_string())]),
        None,
        None,
        true,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );

    assert_eq!(
        env.get(OsStr::new("JCODE_DISABLED_TOOLS"))
            .and_then(|value| value.to_str()),
        Some(expected)
    );
}

#[test]
fn launch_environment_disables_computer_use_by_default() {
    let env = launch_environment(
        &HashMap::new(),
        None,
        None,
        false,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );

    assert_eq!(
        env.get(OsStr::new(JCODE_DISABLED_TOOLS_ENV))
            .and_then(|value| value.to_str()),
        Some(COMPUTER_USE_TOOL)
    );
}

#[test]
fn launch_environment_merges_jcode_config_disabled_tools() {
    let env = launch_environment(
        &HashMap::new(),
        None,
        None,
        false,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: Some("[tools]\ndisabled = [\"bash\"]"),
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );

    assert_eq!(
        env.get(OsStr::new(JCODE_DISABLED_TOOLS_ENV))
            .and_then(|value| value.to_str()),
        Some("bash,macos_computer_use")
    );
}

#[test]
fn computer_use_disabled_tools_uses_workflow_then_process_then_config_precedence() {
    let config = "[tools]\ndisabled = [\"config-tool\"]";

    assert_eq!(
        computer_use_disabled_tools(
            Some("workflow-tool"),
            Some("process-tool"),
            Some(config),
            true
        ),
        "workflow-tool,macos_computer_use"
    );
    assert_eq!(
        computer_use_disabled_tools(None, Some("process-tool"), Some(config), true),
        "process-tool,macos_computer_use"
    );
    assert_eq!(
        computer_use_disabled_tools(None, Some(""), Some(config), true),
        "macos_computer_use"
    );
}

#[test]
fn computer_use_disabled_tools_deduplicates_and_ignores_invalid_toml() {
    assert_eq!(
        computer_use_disabled_tools(
            Some(" bash, macos_computer_use\nbash "),
            None,
            Some("not valid toml = ["),
            true,
        ),
        "bash,macos_computer_use"
    );
    assert_eq!(
        computer_use_disabled_tools(None, None, Some("not valid toml = ["), true),
        "macos_computer_use"
    );
}

#[test]
fn launch_environment_leaves_disabled_tool_policy_unchanged_when_enabled() {
    let workflow = HashMap::from([(
        JCODE_DISABLED_TOOLS_ENV.to_string(),
        "bash, macos_computer_use".to_string(),
    )]);
    let env = launch_environment(
        &workflow,
        None,
        None,
        true,
        UserLaunchSettings {
            disabled_tools: Some("process-tool"),
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );

    assert_eq!(
        env.get(OsStr::new(JCODE_DISABLED_TOOLS_ENV))
            .and_then(|value| value.to_str()),
        Some("bash, macos_computer_use")
    );
    let env = launch_environment(
        &HashMap::new(),
        None,
        None,
        true,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );
    assert!(!env.contains_key(OsStr::new(JCODE_DISABLED_TOOLS_ENV)));
}

#[test]
fn private_runtime_disables_auto_update_with_environment_override() {
    let env = launch_environment(
        &HashMap::from([(JCODE_CHECK_UPDATES_ENV.to_string(), "1".to_string())]),
        None,
        None,
        true,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );
    assert_eq!(
        env.get(OsStr::new(JCODE_CHECK_UPDATES_ENV))
            .and_then(|value| value.to_str()),
        Some("0")
    );
}

fn assert_private_copied_file(path: &Path, contents: &[u8]) {
    use std::os::unix::fs::PermissionsExt;

    let metadata = fs::symlink_metadata(path).unwrap_or_else(|error| panic!("{error}"));
    assert!(metadata.file_type().is_file());
    assert!(!metadata.file_type().is_symlink());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    assert_eq!(
        fs::read(path).unwrap_or_else(|error| panic!("{error}")),
        contents
    );
}

fn assert_private_model_catalog_copies(storage_home: &Path, fixtures: &[(&str, &[u8])]) {
    let catalog_dir = storage_home.join("config/jcode");
    for (name, contents) in fixtures {
        assert_private_copied_file(&catalog_dir.join(name), contents);
    }
    assert!(
        !catalog_dir.join("gemini_models_cache.json").exists(),
        "catalog caches absent from the source must stay absent"
    );
}

fn assert_external_auth_trust(
    storage_home: &Path,
    trusted_hosts_entry: &str,
    untrusted_apps_entry: &str,
    expected_hosts_entries: usize,
) {
    let config_path = storage_home.join(JCODE_CONFIG_FILE);
    let config: toml::Table =
        toml::from_str(&fs::read_to_string(&config_path).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
    let trusted_paths = config
        .get("auth")
        .and_then(toml::Value::as_table)
        .and_then(|auth| auth.get("trusted_external_source_paths"))
        .and_then(toml::Value::as_array)
        .unwrap_or_else(|| panic!("private config trust list missing"));
    assert_eq!(
        trusted_paths
            .iter()
            .filter(|entry| {
                entry
                    .as_str()
                    .is_some_and(|entry| entry.eq_ignore_ascii_case(trusted_hosts_entry))
            })
            .count(),
        expected_hosts_entries
    );
    assert!(!trusted_paths.iter().any(|entry| {
        entry
            .as_str()
            .is_some_and(|entry| entry.eq_ignore_ascii_case(untrusted_apps_entry))
    }));
    assert!(
        trusted_paths
            .iter()
            .any(|entry| entry.as_str() == Some("manual-source"))
    );
    assert_eq!(
        config
            .get("tools")
            .and_then(toml::Value::as_table)
            .and_then(|tools| tools.get("disabled"))
            .and_then(toml::Value::as_array)
            .and_then(|tools| tools.first())
            .and_then(toml::Value::as_str),
        Some("bash")
    );
}

fn path_trust_entry(source_id: &str, path: &Path) -> String {
    format!(
        "{source_id}|{}",
        fs::canonicalize(path)
            .unwrap_or_else(|error| panic!("{error}"))
            .to_string_lossy()
            .to_ascii_lowercase()
    )
}

fn write_trusted_external_config(source_home: &Path, hosts_path: &Path) {
    let source_entry = path_trust_entry("copilot_hosts_json", hosts_path);
    let config = format!(
        "[tools]\ndisabled = [\"bash\"]\n[auth]\ntrusted_external_source_paths = [\
         {source_entry:?}, \"manual-source\"]\n"
    );
    fs::write(source_home.join(JCODE_CONFIG_FILE), config)
        .unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn private_home_copies_catalogs_and_external_auth_idempotently() {
    let _process_lock = crate::test_support::lock_process();
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let home_dir = temp.path().join("user-home");
    let source_home = temp.path().join("source-home");
    let app_config_dir = source_home.join("config/jcode");
    let github_config_dir = home_dir.join(".config/github-copilot");
    fs::create_dir_all(&app_config_dir).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&github_config_dir).unwrap_or_else(|error| panic!("{error}"));
    let _home = crate::test_support::EnvGuard::set(
        "HOME",
        home_dir
            .to_str()
            .unwrap_or_else(|| panic!("test home path is not UTF-8")),
    );
    let _jcode_home = crate::test_support::EnvGuard::set(
        JCODE_HOME_ENV,
        source_home
            .to_str()
            .unwrap_or_else(|| panic!("test jcode home path is not UTF-8")),
    );

    let catalog_fixtures: [(&str, &[u8]); 3] = [
        ("openai_model_catalog_cache.json", b"openai-cache"),
        ("anthropic_model_catalog_cache.json", b"anthropic-cache"),
        ("copilot_models_cache.json", b"copilot-cache"),
    ];
    for (name, contents) in catalog_fixtures {
        fs::write(app_config_dir.join(name), contents).unwrap_or_else(|error| panic!("{error}"));
    }
    let hosts_path = github_config_dir.join("hosts.json");
    let apps_path = github_config_dir.join("apps.json");
    fs::write(&hosts_path, b"trusted copilot credentials")
        .unwrap_or_else(|error| panic!("{error}"));
    fs::write(&apps_path, b"untrusted copilot credentials")
        .unwrap_or_else(|error| panic!("{error}"));
    write_trusted_external_config(&source_home, &hosts_path);

    let session_id = "external-auth-copy-test";
    let session_key = session_storage_key(session_id);
    let mcp_servers = crate::config::McpServers::default();
    let mut home =
        prepare_session_home(source_home.clone(), &session_key, None, &mcp_servers, false)
            .unwrap_or_else(|error| panic!("{error}"));
    let storage_home = home.storage_home.clone();
    let private_hosts = storage_home.join("external/.config/github-copilot/hosts.json");
    let private_apps = storage_home.join("external/.config/github-copilot/apps.json");
    assert_private_copied_file(&private_hosts, b"trusted copilot credentials");
    assert_private_copied_file(&private_apps, b"untrusted copilot credentials");
    assert_private_model_catalog_copies(&storage_home, &catalog_fixtures);
    let private_hosts_entry = path_trust_entry("copilot_hosts_json", &private_hosts);
    let private_apps_entry = path_trust_entry("copilot_apps_json", &private_apps);
    assert_external_auth_trust(&storage_home, &private_hosts_entry, &private_apps_entry, 1);

    fs::write(
        app_config_dir.join("openai_model_catalog_cache.json"),
        b"updated openai cache",
    )
    .unwrap_or_else(|error| panic!("{error}"));
    fs::write(&hosts_path, b"updated trusted credentials")
        .unwrap_or_else(|error| panic!("{error}"));
    fs::write(&apps_path, b"updated untrusted credentials")
        .unwrap_or_else(|error| panic!("{error}"));
    // Simulate a concurrent fork retaining the same open file description through owner teardown.
    let inherited_lock = home.active_lock.as_ref().map(|file| {
        file.try_clone()
            .unwrap_or_else(|error| panic!("failed to clone session home lock: {error}"))
    });
    finish_session_home(&mut home, Some(session_id), true)
        .unwrap_or_else(|error| panic!("{error}"));
    drop(home);

    let mut resumed = prepare_session_home(
        source_home,
        &session_key,
        Some(session_id),
        &mcp_servers,
        false,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    drop(inherited_lock);
    let updated_catalog_fixtures = [
        (
            "openai_model_catalog_cache.json",
            &b"updated openai cache"[..],
        ),
        (
            "anthropic_model_catalog_cache.json",
            &b"anthropic-cache"[..],
        ),
        ("copilot_models_cache.json", &b"copilot-cache"[..]),
    ];
    assert_private_copied_file(&private_hosts, b"updated trusted credentials");
    assert_private_copied_file(&private_apps, b"updated untrusted credentials");
    assert_private_model_catalog_copies(&storage_home, &updated_catalog_fixtures);
    assert_external_auth_trust(&storage_home, &private_hosts_entry, &private_apps_entry, 1);
    finish_session_home(&mut resumed, None, false).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn fresh_and_resumed_session_alias_socket_paths_are_valid() {
    let _process_lock = crate::test_support::lock_process();

    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("Users").join("cruise-user").join(".jcode");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    let user_home = temp.path().join("user-home");
    let _home = crate::test_support::EnvGuard::set(
        "HOME",
        user_home.to_str().unwrap_or_else(|| panic!("utf8")),
    );
    let _jcode_home = crate::test_support::EnvGuard::set(
        JCODE_HOME_ENV,
        source_home.to_str().unwrap_or_else(|| panic!("utf8")),
    );
    let mcp_servers = crate::config::McpServers::default();
    let assert_alias = |sdk_home: &Path| {
        let socket = sdk_home.join("run/jcode-api.sock");
        assert!(sdk_home.starts_with(short_home_alias_root()));
        assert_eq!(
            sdk_home.file_name().and_then(OsStr::to_str).map(str::len),
            Some(16)
        );
        assert!(
            std::os::unix::net::SocketAddr::from_pathname(&socket).is_ok(),
            "{} is too long",
            socket.display()
        );
    };
    let fresh_key = uuid::Uuid::new_v4().simple().to_string();
    let mut fresh =
        prepare_session_home(source_home.clone(), &fresh_key, None, &mcp_servers, false)
            .unwrap_or_else(|error| panic!("{error}"));
    assert_alias(fresh.sdk_home());
    finish_session_home(&mut fresh, None, false).unwrap_or_else(|error| panic!("{error}"));

    let session_id = "resumed-session-for-socket-path-regression";
    let storage_home = source_home
        .join(SESSION_HOME_DIR)
        .join(session_storage_key(session_id));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    fs::write(storage_home.join(SESSION_ID_FILE), session_id)
        .unwrap_or_else(|error| panic!("{error}"));
    let mut resumed = prepare_session_home(
        source_home,
        &session_storage_key(session_id),
        Some(session_id),
        &mcp_servers,
        false,
    )
    .unwrap_or_else(|error| panic!("{error}"));
    assert!(resumed.resume_session_found);
    assert_alias(resumed.sdk_home());
    finish_session_home(&mut resumed, None, false).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn sdk_socket_path_preflight_rejects_an_overlong_home() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let sdk_home = temp.path().join("x".repeat(120));
    let Err(error) = validate_sdk_socket_paths(&sdk_home) else {
        panic!("expected overlong socket path to fail")
    };
    let debug_socket = sdk_home.join("run/jcode-debug.sock");
    assert!(error.contains("jcode SDK socket path"));
    assert!(error.contains(&debug_socket.display().to_string()));
}

#[test]
fn non_resumable_prompt_home_is_removed_after_the_turn() {
    let (_temp, mut home) = session_home();
    let storage_home = home.storage_home.clone();
    finish_session_home(&mut home, Some("transient-session"), false)
        .unwrap_or_else(|error| panic!("{error}"));
    assert!(!storage_home.exists());
}

#[test]
fn deleting_cruise_session_removes_its_private_plan_home() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let session_id = "persisted-plan-session";
    let home = temp
        .path()
        .join(SESSION_HOME_DIR)
        .join(session_storage_key(session_id));
    fs::create_dir_all(&home).unwrap_or_else(|error| panic!("{error}"));
    fs::write(home.join(SESSION_ID_FILE), session_id).unwrap_or_else(|error| panic!("{error}"));
    cleanup_session_home_at(temp.path(), session_id).unwrap_or_else(|error| panic!("{error}"));
    assert!(!home.exists());
}
#[test]
fn stale_registry_pid_is_not_signalled_when_process_is_not_jcode_daemon() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let home = temp.path().join("session-home");
    let runtime = home.join("run");
    fs::create_dir_all(&runtime).unwrap_or_else(|error| panic!("{error}"));
    let socket = runtime.join("jcode.sock");
    let mut unrelated = Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap_or_else(|error| panic!("{error}"));
    fs::write(
        home.join("servers.json"),
        serde_json::json!({
            "unrelated": {
                "pid": unrelated.id(),
                "socket": socket,
            }
        })
        .to_string(),
    )
    .unwrap_or_else(|error| panic!("{error}"));
    let cleanup = clear_private_daemon(&home);
    let still_running = unrelated
        .try_wait()
        .unwrap_or_else(|error| panic!("{error}"))
        .is_none();
    let _ = unrelated.kill();
    let _ = unrelated.wait();
    cleanup.unwrap_or_else(|error| panic!("{error}"));
    assert!(still_running, "the stale registry PID was not jcode serve");
    assert!(!home.join("servers.json").exists());
}
#[test]
fn private_daemon_identity_matches_its_private_runtime() {
    let home = PathBuf::from("/tmp/cruise-private-home");
    let runtime = home.join("run");
    let socket = runtime.join("jcode.sock");
    let command = "/opt/homebrew/bin/jcode --provider auto serve";
    let environment = format!(
        "JCODE_HOME={} JCODE_RUNTIME_DIR={} JCODE_SOCKET={}",
        home.display(),
        runtime.display(),
        socket.display()
    );

    assert!(private_daemon_identity_matches(
        command,
        &environment,
        &socket
    ));
    assert!(!private_daemon_identity_matches(
        command,
        &environment,
        Path::new("/tmp/another-home/run/jcode.sock")
    ));
    assert!(!private_daemon_identity_matches(
        "/bin/sleep 30",
        &environment,
        &socket
    ));
}
#[test]
fn private_daemon_without_registry_is_stopped_by_its_socket_identity() {
    use std::os::unix::process::CommandExt as _;

    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let socket = temp.path().join("run/jcode.sock");
    fs::create_dir_all(socket.parent().unwrap_or_else(|| panic!("socket parent")))
        .unwrap_or_else(|error| panic!("{error}"));
    let mut command = Command::new("sleep");
    command
        .arg("30")
        .arg0(format!("jcode --socket {} serve", socket.display()));
    let mut daemon = command.spawn().unwrap_or_else(|error| panic!("{error}"));

    let cleanup = stop_private_daemons(std::slice::from_ref(&socket));
    let stopped = daemon
        .try_wait()
        .unwrap_or_else(|error| panic!("{error}"))
        .is_some();
    if !stopped {
        let _ = daemon.kill();
        let _ = daemon.wait();
    }
    cleanup.unwrap_or_else(|error| panic!("{error}"));
    assert!(
        stopped,
        "the daemon matching this private socket should stop"
    );
}
#[test]
fn private_daemon_is_stopped_under_a_pinned_release_filename() {
    use std::os::unix::process::CommandExt as _;

    for release in [
        "jcode-macos-aarch64",
        "jcode-macos-x86_64",
        "jcode-linux-aarch64",
        "jcode-linux-x86_64",
        "jcode-linux-x86_64.bin",
    ] {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let socket = temp.path().join("run/jcode.sock");
        fs::create_dir_all(socket.parent().unwrap_or_else(|| panic!("socket parent")))
            .unwrap_or_else(|error| panic!("{error}"));
        let mut command = Command::new("sleep");
        command
            .arg("30")
            .arg0(format!("{release} --socket {} serve", socket.display()));
        let mut daemon = command.spawn().unwrap_or_else(|error| panic!("{error}"));

        let cleanup = stop_private_daemons(std::slice::from_ref(&socket));
        let stopped = daemon
            .try_wait()
            .unwrap_or_else(|error| panic!("{error}"))
            .is_some();
        if !stopped {
            let _ = daemon.kill();
            let _ = daemon.wait();
        }
        cleanup.unwrap_or_else(|error| panic!("{error}"));
        assert!(stopped, "the {release} daemon should be recognized");
    }
}
#[test]
fn relative_jcode_home_is_resolved_against_the_run_working_directory() {
    let _process_lock = crate::test_support::lock_process();
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let _jcode_home = crate::test_support::EnvGuard::set(JCODE_HOME_ENV, "relative-jcode-home");
    let working_dir = temp.path().join("checkout");
    fs::create_dir_all(&working_dir).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        resolve_source_home(Some(&working_dir)),
        working_dir.join("relative-jcode-home")
    );
}

#[test]
fn stale_unclaimed_homes_are_pruned_only_when_their_lock_is_free() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let abandoned = temp.path().join("abandoned");
    let retained = temp.path().join("retained");
    let active = temp.path().join("active");
    fs::create_dir_all(&abandoned).unwrap_or_else(|error| panic!("{error}"));
    fs::write(abandoned.join(HOME_LOCK_FILE), []).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&retained).unwrap_or_else(|error| panic!("{error}"));
    fs::write(retained.join(SESSION_ID_FILE), "persisted")
        .unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&active).unwrap_or_else(|error| panic!("{error}"));
    let _active_lock = lock_session_home(&active)
        .unwrap_or_else(|error| panic!("{error}"))
        .unwrap_or_else(|| panic!("unix session home lock"));
    let now = SystemTime::now() + STALE_SESSION_HOME_AGE + Duration::from_secs(1);
    prune_unclaimed_session_homes_at(temp.path(), now).unwrap_or_else(|error| panic!("{error}"));
    assert!(!abandoned.exists());
    assert!(retained.exists());
    assert!(active.exists());
}

#[test]
fn explicit_provider_and_model_override_environment_defaults_at_launch() {
    let workflow = HashMap::from([
        (JCODE_PROVIDER_ENV.to_string(), "wrong-provider".to_string()),
        (JCODE_MODEL_ENV.to_string(), "wrong-model".to_string()),
    ]);
    let env = launch_environment(
        &workflow,
        Some("anthropic-api"),
        Some("claude-opus"),
        true,
        UserLaunchSettings {
            disabled_tools: None,
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Full,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );
    assert_eq!(
        env.get(OsStr::new(JCODE_PROVIDER_ENV))
            .and_then(|value| value.to_str()),
        Some("anthropic-api")
    );
    assert_eq!(
        env.get(OsStr::new(JCODE_MODEL_ENV))
            .and_then(|value| value.to_str()),
        Some("claude-api:claude-opus")
    );
}

#[test]
fn missing_global_mcp_leaves_absent_session_copy_absent() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let destination = storage_home.join("mcp.json");

    write_session_mcp(
        &source_home,
        &storage_home,
        &crate::config::McpServers::new(),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    assert!(
        !destination.exists(),
        "no session MCP file should be created"
    );
}

#[test]
fn missing_global_mcp_removes_a_stale_session_copy() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let destination = storage_home.join("mcp.json");
    fs::write(&destination, b"stale").unwrap_or_else(|error| panic!("{error}"));

    write_session_mcp(
        &source_home,
        &storage_home,
        &crate::config::McpServers::new(),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    assert!(
        !destination.exists(),
        "stale session MCP config must be removed"
    );
}

#[test]
fn invalid_global_mcp_is_copied_verbatim_when_no_workflow_mcp_is_configured() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let source = source_home.join("mcp.json");
    let destination = storage_home.join("mcp.json");
    let contents = b"not valid JSON\n";
    fs::write(&source, contents).unwrap_or_else(|error| panic!("{error}"));

    write_session_mcp(
        &source_home,
        &storage_home,
        &crate::config::McpServers::new(),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    assert_eq!(
        fs::read(destination).unwrap_or_else(|error| panic!("{error}")),
        contents,
        "an invalid source file must retain today's verbatim-copy behavior"
    );
}

#[test]
fn global_mcp_copy_strips_the_cruise_server_without_modifying_the_source() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let source = source_home.join("mcp.json");
    let destination = storage_home.join("mcp.json");
    let contents =
        br#"{"mcpServers":{"cruise":{"command":"cruise"},"external":{"command":"node"}}}"#;
    fs::write(&source, contents).unwrap_or_else(|error| panic!("{error}"));

    write_session_mcp(
        &source_home,
        &storage_home,
        &crate::config::McpServers::new(),
    )
    .unwrap_or_else(|error| panic!("{error}"));

    let copied: serde_json::Value =
        serde_json::from_slice(&fs::read(destination).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
    assert!(copied["mcpServers"]["cruise"].is_null());
    assert_eq!(
        copied["mcpServers"]["external"]["command"].as_str(),
        Some("node")
    );
    assert_eq!(
        fs::read(source).unwrap_or_else(|error| panic!("{error}")),
        contents,
        "copying session MCP config must not modify the user's source"
    );
}

fn workflow_mcp_servers() -> crate::config::McpServers {
    let mut servers = crate::config::McpServers::new();
    servers.insert(
        "workflow_tool".to_string(),
        crate::config::McpServerConfig {
            command: Some("workflow-command".to_string()),
            args: vec!["server.js".to_string()],
            ..Default::default()
        },
    );
    servers
}

#[test]
fn workflow_mcp_is_written_when_global_config_is_missing() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let destination = storage_home.join("mcp.json");

    write_session_mcp(&source_home, &storage_home, &workflow_mcp_servers())
        .unwrap_or_else(|error| panic!("{error}"));

    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(&destination).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(written.as_object().map(serde_json::Map::len), Some(1));
    assert_eq!(
        written["mcpServers"]["workflow_tool"]["type"].as_str(),
        Some("stdio")
    );
    assert_eq!(
        written["mcpServers"]["workflow_tool"]["command"].as_str(),
        Some("workflow-command")
    );
    assert_eq!(
        fs::metadata(destination)
            .unwrap_or_else(|error| panic!("{error}"))
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn workflow_mcp_merges_over_global_servers_and_strips_cruise_without_modifying_source() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let source = source_home.join("mcp.json");
    let destination = storage_home.join("mcp.json");
    let source_contents = br#"{"mcpServers":{"cruise":{"command":"old-cruise"},"workflow_tool":{"command":"global-command"},"global_tool":{"command":"global"}},"other":"preserved"}"#;
    fs::write(&source, source_contents).unwrap_or_else(|error| panic!("{error}"));

    write_session_mcp(&source_home, &storage_home, &workflow_mcp_servers())
        .unwrap_or_else(|error| panic!("{error}"));

    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(destination).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
    assert!(written["mcpServers"]["cruise"].is_null());
    assert_eq!(
        written["mcpServers"]["workflow_tool"]["command"].as_str(),
        Some("workflow-command")
    );
    assert_eq!(
        written["mcpServers"]["global_tool"]["command"].as_str(),
        Some("global")
    );
    assert_eq!(written["other"].as_str(), Some("preserved"));
    assert!(written.get("servers").is_none());
    assert_eq!(
        fs::read(source).unwrap_or_else(|error| panic!("{error}")),
        source_contents
    );
}

#[test]
fn workflow_mcp_preserves_the_existing_servers_alias() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let source = source_home.join("mcp.json");
    let destination = storage_home.join("mcp.json");
    fs::write(
        &source,
        br#"{"servers":{"global_tool":{"command":"global"}}}"#,
    )
    .unwrap_or_else(|error| panic!("{error}"));

    write_session_mcp(&source_home, &storage_home, &workflow_mcp_servers())
        .unwrap_or_else(|error| panic!("{error}"));

    let written: serde_json::Value =
        serde_json::from_slice(&fs::read(destination).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
    assert!(written.get("mcpServers").is_none());
    assert_eq!(
        written["servers"]["workflow_tool"]["command"].as_str(),
        Some("workflow-command")
    );
    assert_eq!(
        written["servers"]["global_tool"]["command"].as_str(),
        Some("global")
    );
}

#[test]
fn invalid_global_mcp_errors_when_workflow_servers_need_merging() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    let source = source_home.join("mcp.json");
    let source_contents = b"invalid source JSON\n";
    fs::write(&source, source_contents).unwrap_or_else(|error| panic!("{error}"));

    let Err(error) = write_session_mcp(&source_home, &storage_home, &workflow_mcp_servers()) else {
        panic!("invalid source JSON must reject a workflow MCP merge");
    };

    assert!(
        error
            .to_string()
            .contains("cannot merge workflow mcp_servers")
    );
    assert_eq!(
        fs::read(source).unwrap_or_else(|error| panic!("{error}")),
        source_contents
    );
}

#[test]
fn workflow_mcp_merge_rejects_non_object_server_maps() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let source_home = temp.path().join("source");
    let storage_home = temp.path().join("session");
    fs::create_dir_all(&source_home).unwrap_or_else(|error| panic!("{error}"));
    fs::create_dir_all(&storage_home).unwrap_or_else(|error| panic!("{error}"));
    fs::write(source_home.join("mcp.json"), br#"{"mcpServers":[]}"#)
        .unwrap_or_else(|error| panic!("{error}"));

    let Err(error) = write_session_mcp(&source_home, &storage_home, &workflow_mcp_servers()) else {
        panic!("a non-object mcpServers value must reject a workflow MCP merge");
    };

    assert!(
        error
            .to_string()
            .contains("`mcpServers` must be a JSON object")
    );
}

fn disabled_list(env: &HashMap<OsString, OsString>) -> Vec<String> {
    env.get(OsStr::new(JCODE_DISABLED_TOOLS_ENV))
        .and_then(|value| value.to_str())
        .map(|value| value.split(',').map(str::to_string).collect())
        .unwrap_or_default()
}

fn env_with_permission(
    workflow: &HashMap<String, String>,
    computer_use: bool,
    process: Option<&str>,
    config_toml: Option<&str>,
    permission: crate::config::PermissionMode,
) -> HashMap<OsString, OsString> {
    launch_environment(
        workflow,
        None,
        None,
        computer_use,
        UserLaunchSettings {
            disabled_tools: process,
            pre_tool: None,
            config_toml,
        },
        LaunchRestrictions {
            permission,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    )
}

#[test]
fn launch_environment_read_only_disables_mutation_shell_and_computer_use() {
    let env = env_with_permission(
        &HashMap::new(),
        false,
        None,
        None,
        crate::config::PermissionMode::ReadOnly,
    );
    let mut tools = disabled_list(&env);
    tools.sort();
    assert_eq!(
        tools,
        [
            "apply_patch",
            "bash",
            "edit",
            "macos_computer_use",
            "replace",
            "write"
        ]
    );
}

#[test]
fn launch_environment_edit_disables_only_shell_and_computer_use() {
    let env = env_with_permission(
        &HashMap::new(),
        false,
        None,
        None,
        crate::config::PermissionMode::Edit,
    );
    let mut tools = disabled_list(&env);
    tools.sort();
    assert_eq!(tools, ["bash", "macos_computer_use"]);
}

#[test]
fn launch_environment_read_only_disables_replace_even_with_computer_use() {
    for computer_use in [false, true] {
        let workflow = HashMap::from([(
            JCODE_DISABLED_TOOLS_ENV.to_string(),
            "user-tool".to_string(),
        )]);
        let env = env_with_permission(
            &workflow,
            computer_use,
            None,
            None,
            crate::config::PermissionMode::ReadOnly,
        );
        let tools = disabled_list(&env);
        assert_eq!(tools.iter().filter(|tool| *tool == "replace").count(), 1);
        assert!(tools.iter().any(|tool| tool == "user-tool"));
    }
}

#[test]
fn launch_environment_full_keeps_existing_computer_use_behavior() {
    let env = env_with_permission(
        &HashMap::new(),
        false,
        None,
        None,
        crate::config::PermissionMode::Full,
    );
    assert_eq!(disabled_list(&env), ["macos_computer_use"]);
    let env = env_with_permission(
        &HashMap::new(),
        true,
        None,
        None,
        crate::config::PermissionMode::Full,
    );
    assert!(!env.contains_key(OsStr::new(JCODE_DISABLED_TOOLS_ENV)));
}

#[test]
fn launch_environment_restricted_modes_override_computer_use_true() {
    for (mode, must_have) in [
        (crate::config::PermissionMode::ReadOnly, "write"),
        (crate::config::PermissionMode::Edit, "bash"),
    ] {
        let env = env_with_permission(&HashMap::new(), true, None, None, mode);
        let tools = disabled_list(&env);
        assert!(tools.iter().any(|t| t == must_have), "{mode:?}: {tools:?}");
        assert!(
            tools.iter().any(|t| t == "macos_computer_use"),
            "{mode:?}: {tools:?}"
        );
    }
}

#[test]
fn launch_environment_merges_permission_disabled_tools_without_dropping_user_policy() {
    let workflow = HashMap::from([(
        JCODE_DISABLED_TOOLS_ENV.to_string(),
        "webfetch, bash".to_string(),
    )]);
    let env = env_with_permission(
        &workflow,
        false,
        Some("process-tool"),
        Some("[tools]\ndisabled = [\"config-tool\"]"),
        crate::config::PermissionMode::ReadOnly,
    );
    let tools = disabled_list(&env);
    assert!(tools.iter().any(|t| t == "webfetch"));
    assert!(
        !tools
            .iter()
            .any(|t| t == "process-tool" || t == "config-tool")
    );
    for tool in [
        "bash",
        "edit",
        "write",
        "replace",
        "apply_patch",
        "macos_computer_use",
    ] {
        assert_eq!(
            tools.iter().filter(|t| *t == tool).count(),
            1,
            "{tool} exactly once: {tools:?}"
        );
    }
}

#[test]
fn launch_environment_permission_tools_follow_process_then_config_precedence() {
    let config = Some("[tools]\ndisabled = [\"config-tool\"]");
    let env = env_with_permission(
        &HashMap::new(),
        false,
        Some("process-tool"),
        config,
        crate::config::PermissionMode::Edit,
    );
    let tools = disabled_list(&env);
    assert!(tools.iter().any(|t| t == "process-tool"));
    assert!(!tools.iter().any(|t| t == "config-tool"));

    let env = env_with_permission(
        &HashMap::new(),
        false,
        None,
        config,
        crate::config::PermissionMode::Edit,
    );
    let tools = disabled_list(&env);
    assert!(tools.iter().any(|t| t == "config-tool"));
    assert!(tools.iter().any(|t| t == "bash"));
}

#[test]
fn restricted_computer_use_merges_user_disabled_tools_with_mode_tools() {
    let env = launch_environment(
        &HashMap::new(),
        None,
        None,
        true,
        UserLaunchSettings {
            disabled_tools: Some("grep"),
            pre_tool: None,
            config_toml: None,
        },
        LaunchRestrictions {
            permission: crate::config::PermissionMode::Edit,
            policy: &crate::tool_policy::ToolPolicy::default(),
            gate_command: None,
        },
    );
    let value = env
        .get(OsStr::new(JCODE_DISABLED_TOOLS_ENV))
        .and_then(|value| value.to_str())
        .unwrap_or_else(|| panic!("{JCODE_DISABLED_TOOLS_ENV} missing"))
        .to_string();
    let tools: Vec<&str> = value.split(',').collect();
    assert!(tools.contains(&"grep"));
    assert!(tools.contains(&"bash"));
    assert!(tools.contains(&COMPUTER_USE_TOOL));
}

#[test]
fn configured_pre_tool_hooks_preserves_supported_values_and_filters_other_types() {
    for config in [
        None,
        Some("not valid toml ["),
        Some("[tools]\ndisabled = []"),
        Some("hooks = 'not a table'"),
        Some("[hooks]\nother = 'ignored'"),
        Some("[hooks]\npre_tool = 42"),
        Some("[hooks.pre_tool]\ncommand = 'unsupported'"),
    ] {
        assert!(configured_pre_tool_hooks(config).is_empty(), "{config:?}");
    }
    for (config, expected) in [
        ("[hooks]\npre_tool = 'scalar'", vec!["scalar"]),
        (
            "[hooks]\npre_tool = ['first', 'second']",
            vec!["first", "second"],
        ),
        (
            "[hooks]\npre_tool = ['first', 42, false, {command = 'ignored'}, 'last']",
            vec!["first", "last"],
        ),
    ] {
        assert_eq!(
            configured_pre_tool_hooks(Some(config)),
            expected,
            "{config}"
        );
    }
}

// Exercise the actual launch_client path without changing global process env.
// The SDK runs this PATH-local stub as its api-bridge child. It only uses shell
// builtins, starts no daemon, and exits immediately. The pinned SDK observes the
// exit with try_wait rather than waiting for its 30-second startup deadline.
#[cfg(unix)]
fn assert_captured_launch_case(case: &str) {
    let _process = crate::test_support::lock_process();
    let executable = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let mut command = std::process::Command::new(executable);
    command.args([
        "--ignored",
        "--exact",
        "backend::jcode::tests::launch_client_captured_environment_probe",
        "--nocapture",
    ]);
    command.env("CRUISE_TEST_JCODE_LAUNCH_CASE", case);
    for name in [
        JCODE_DISABLED_TOOLS_ENV,
        "JCODE_HOOK_PRE_TOOL",
        "JCODE_HOOKS_DISABLED",
        "CRUISE_JCODE_SHELL_DENY",
    ] {
        command.env_remove(name);
    }
    if matches!(case, "workflow" | "process" | "computer-use-deny") {
        command.env(JCODE_DISABLED_TOOLS_ENV, "process-tool");
        command.env("JCODE_HOOK_PRE_TOOL", "process-hook");
    }
    let output = command.output().unwrap_or_else(|error| panic!("{error}"));
    assert!(
        output.status.success()
            && String::from_utf8_lossy(&output.stdout).contains("running 1 test"),
        "{case}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if case == "hooks-disabled-explicit" {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("JCODE_HOOKS_DISABLED") && stderr.contains("shell gate"),
            "{stderr}"
        );
        assert!(!stderr.contains("commit guard remains active"), "{stderr}");
    }
}

#[cfg(unix)]
#[test]
fn launch_client_disabled_hooks_warning_does_not_claim_an_active_commit_guard() {
    assert_captured_launch_case("hooks-disabled-explicit");
}

#[cfg(unix)]
#[test]
fn launch_client_merges_pre_tool_hooks_with_source_precedence() {
    for case in ["workflow", "process", "config"] {
        assert_captured_launch_case(case);
    }
}

#[cfg(unix)]
#[test]
fn launch_client_appends_gate_after_config_hook_array() {
    assert_captured_launch_case("config-array");
}

#[cfg(unix)]
#[test]
fn launch_client_single_gate_uses_scalar_hook() {
    assert_captured_launch_case("single-gate");
}

#[cfg(unix)]
#[test]
fn launch_client_restricted_or_empty_shell_policy_does_not_inject_gate() {
    for case in ["empty-shell", "read-only", "edit"] {
        assert_captured_launch_case(case);
    }
}

#[cfg(unix)]
#[test]
fn launch_client_full_computer_use_merges_explicit_tool_denies() {
    assert_captured_launch_case("computer-use-deny");
}

#[cfg(unix)]
#[test]
fn launch_client_full_unrestricted_computer_use_keeps_environment_unchanged() {
    assert_captured_launch_case("computer-use-unrestricted");
}

#[cfg(unix)]
fn captured_launch_session_home(root: &std::path::Path) -> SessionHome {
    let home_path = root.join("home");
    fs::create_dir(&home_path).unwrap_or_else(|error| panic!("{error}"));
    SessionHome {
        source_home: root.join("source"),
        storage_root: root.to_path_buf(),
        storage_home: home_path,
        expected_home: None,
        temporary_alias: None,
        stable_alias_root: None,
        fresh: true,
        resume_session_found: false,
        active_lock: None,
    }
}

#[cfg(unix)]
#[test]
#[ignore = "subprocess-only captured launch probe"]
fn launch_client_captured_environment_probe() {
    use crate::tool_policy::{RuleSource, ShellRule, ToolPolicy};
    use std::os::unix::fs::PermissionsExt;

    let case = std::env::var("CRUISE_TEST_JCODE_LAUNCH_CASE")
        .unwrap_or_else(|error| panic!("launch case missing: {error}"));
    let root = tempfile::Builder::new()
        .prefix("cl-")
        .tempdir_in("/tmp")
        .unwrap_or_else(|error| panic!("{error}"));
    let home = captured_launch_session_home(root.path());
    let stub = root.path().join("jcode");
    fs::write(&stub, "#!/bin/sh\nprintf '%s' \"${JCODE_DISABLED_TOOLS-}\" > \"$CRUISE_TEST_JCODE_CAPTURE/disabled\"\nprintf '%s' \"${JCODE_HOOK_PRE_TOOL-}\" > \"$CRUISE_TEST_JCODE_CAPTURE/hook\"\nprintf '%s' \"${CRUISE_JCODE_SHELL_DENY-}\" > \"$CRUISE_TEST_JCODE_CAPTURE/rules\"\nexit 17\n")
        .unwrap_or_else(|error| panic!("{error}"));
    fs::set_permissions(&stub, fs::Permissions::from_mode(0o700))
        .unwrap_or_else(|error| panic!("{error}"));
    let no_shell = matches!(
        case.as_str(),
        "empty-shell" | "read-only" | "edit" | "computer-use-deny" | "computer-use-unrestricted"
    );
    let mut config = JcodeRunnerConfig {
        tool_policy: ToolPolicy {
            deny_web: case == "computer-use-deny",
            deny_subagent: case == "computer-use-deny",
            shell_rules: if no_shell {
                vec![]
            } else {
                vec![ShellRule {
                    prefix: "git commit".into(),
                    source: RuleSource::AllowCommit,
                }]
            },
            ..Default::default()
        },
        computer_use: case.starts_with("computer-use"),
        permission: match case.as_str() {
            "read-only" => crate::config::PermissionMode::ReadOnly,
            "edit" => crate::config::PermissionMode::Edit,
            _ => crate::config::PermissionMode::Full,
        },
        env: HashMap::from([
            ("PATH".into(), root.path().to_string_lossy().into_owned()),
            (
                "CRUISE_TEST_JCODE_CAPTURE".into(),
                root.path().to_string_lossy().into_owned(),
            ),
        ]),
        ..Default::default()
    };
    if case == "hooks-disabled-explicit" {
        config.tool_policy = ToolPolicy::for_prompt_step(
            &[crate::tool_policy::ToolRestriction::ShellPrefix(
                "git commit".into(),
            )],
            &[],
            true,
            crate::config::PermissionMode::Full,
        );
        config.env.insert("JCODE_HOOKS_DISABLED".into(), "1".into());
    }
    if matches!(case.as_str(), "empty-shell" | "read-only" | "edit") {
        config
            .env
            .insert("JCODE_HOOK_PRE_TOOL".into(), "retained-hook".into());
    }
    if case == "workflow" {
        config
            .env
            .insert(JCODE_DISABLED_TOOLS_ENV.into(), "workflow-tool".into());
        config
            .env
            .insert("JCODE_HOOK_PRE_TOOL".into(), "workflow-hook".into());
    }
    if matches!(
        case.as_str(),
        "workflow" | "process" | "config" | "computer-use-deny"
    ) {
        fs::write(
            home.storage_home.join(JCODE_CONFIG_FILE),
            "[tools]\ndisabled = ['config-tool']\n[hooks]\npre_tool = 'config-hook'\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
    } else if case == "config-array" {
        fs::write(
            home.storage_home.join(JCODE_CONFIG_FILE),
            "[hooks]\npre_tool = ['config-first', 'config-second']\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
    }
    let mut failure_recorded = false;
    let mode = LaunchMode::Default;
    let launched = launch_client(&config, &home, &mode, "", &mut failure_recorded, false);
    assert!(
        launched.is_err(),
        "capture-only stub must not connect a runtime"
    );
    assert_captured_launch_environment(&case, &root, no_shell);
}

#[cfg(unix)]
fn assert_captured_launch_environment(case: &str, root: &tempfile::TempDir, no_shell: bool) {
    let capture = |name| {
        fs::read_to_string(root.path().join(name))
            .unwrap_or_else(|error| panic!("missing capture {name}: {error}"))
    };
    let disabled = capture("disabled");
    let tools: Vec<_> = disabled.split(',').collect();
    if case == "computer-use-unrestricted" {
        assert!(
            disabled.is_empty(),
            "unrestricted computer use must not create a disabled list"
        );
    } else if case == "computer-use-deny" {
        for tool in ["webfetch", "websearch", "browser", "swarm", "process-tool"] {
            assert_eq!(
                tools.iter().filter(|value| **value == tool).count(),
                1,
                "{case}: {disabled}"
            );
        }
        assert!(!tools.contains(&COMPUTER_USE_TOOL));
        assert!(!tools.contains(&"config-tool"));
    }
    let hook = capture("hook");
    let rules = capture("rules");
    if no_shell {
        let expected_hook = match case {
            "computer-use-unrestricted" => "",
            "computer-use-deny" => "process-hook",
            _ => "retained-hook",
        };
        assert_eq!(
            hook, expected_hook,
            "do not replace existing hooks in {case}"
        );
        assert!(rules.is_empty(), "no shell rules in {case}: {rules}");
    } else {
        let rules: serde_json::Value = serde_json::from_str(&rules)
            .unwrap_or_else(|error| panic!("shell rules JSON: {error}"));
        assert_eq!(rules[0]["prefix"], "git commit");
        let existing: &[&str] = match case {
            "workflow" => &["workflow-hook"],
            "process" | "computer-use-deny" => &["process-hook"],
            "config" => &["config-hook"],
            "config-array" => &["config-first", "config-second"],
            _ => &[],
        };
        if existing.is_empty() {
            assert!(
                !hook.trim_start().starts_with('['),
                "single gate must stay a string: {hook}"
            );
            assert!(
                hook.contains("internal jcode-pre-tool"),
                "missing gate: {hook}"
            );
        } else {
            let table: toml::Table = toml::from_str(&format!("hooks = {hook}"))
                .unwrap_or_else(|error| panic!("hook TOML array: {error}"));
            let hooks = table["hooks"]
                .as_array()
                .unwrap_or_else(|| panic!("hook array"));
            assert_eq!(hooks.len(), existing.len() + 1);
            for (actual, expected) in hooks.iter().zip(existing) {
                assert_eq!(actual.as_str(), Some(*expected));
            }
            assert!(
                hooks
                    .last()
                    .and_then(toml::Value::as_str)
                    .is_some_and(|gate| gate.contains("internal jcode-pre-tool"))
            );
        }
    }
}

#[test]
fn a_sent_prompt_with_no_visible_runtime_is_an_unconfirmed_stop() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let check = |processes: Option<&[reap::Identity]>, prompt_sent, failed| {
        let attempt = Attempt {
            processes,
            prompt_sent,
            failed,
            cancel: None,
        };
        stop_attempt(temp.path(), &attempt, || ()).1
    };

    assert!(check(Some(&[]), true, true).is_err());
    // Nothing was sent, the turn succeeded, or a sandbox ends everything.
    assert_eq!(check(Some(&[]), false, true), Ok(()));
    assert_eq!(check(Some(&[]), true, false), Ok(()));
    assert_eq!(check(None, true, true), Ok(()));

    let cancel = CancellationToken::new();
    cancel.cancel();
    let cancelled = Attempt {
        processes: Some(&[]),
        prompt_sent: true,
        failed: false,
        cancel: Some(&cancel),
    };
    assert!(stop_attempt(temp.path(), &cancelled, || ()).1.is_err());
}

/// A harness for a continued conversation. It records every request and answers
/// `history` to `GetHistory`, or reports the session unknown.
fn continuing_harness(
    history: Option<Vec<&'static str>>,
    requests: Arc<Mutex<Vec<String>>>,
) -> JcodeClient {
    fake_harness(move |frame, writer| {
        let mut log = requests.lock().unwrap_or_else(|error| panic!("{error}"));
        match &frame.request {
            ApiRequest::AttachSession { session_id } => {
                log.push("attach".to_string());
                let reply = if history.is_some() {
                    jcode_sdk::ApiEvent::Attached {
                        session: session(session_id),
                    }
                } else {
                    jcode_sdk::ApiEvent::Error {
                        code: ErrorCode::UnknownSession,
                        message: "Unknown session".to_string(),
                    }
                };
                send_reply(frame, reply, writer);
            }
            ApiRequest::GetHistory { session_id } => {
                log.push("history".to_string());
                let messages = history
                    .iter()
                    .flatten()
                    .map(|content| jcode_sdk::api::HistoryMessage {
                        response_stats: None,
                        role: "user".to_string(),
                        content: (*content).to_string(),
                    })
                    .collect();
                send_reply(
                    frame,
                    jcode_sdk::ApiEvent::History {
                        session_id: session_id.clone(),
                        messages,
                        images: Vec::new(),
                    },
                    writer,
                );
            }
            ApiRequest::SendMessage {
                session_id,
                content,
                system_reminder,
                ..
            } => {
                log.push(format!(
                    "send {content:?} {}",
                    system_reminder.as_deref().unwrap_or("-")
                ));
                send_message_accepted(writer, session_id);
                send_text_after_accept(writer, session_id);
            }
            request => panic!("unexpected request: {request:?}"),
        }
    })
}

fn run_continuation(history: Option<Vec<&'static str>>) -> (Arc<StepConversation>, Vec<String>) {
    let conversation = StepConversation::open(Some("s1"), None, "implement");
    conversation.begin("saved-session", Path::new("unused"), "do the task");
    conversation.note_tool("earlier", "bash", false);
    conversation.call_finished("earlier", "done");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let client = continuing_harness(history, Arc::clone(&requests));
    let config = JcodeRunnerConfig {
        conversation: Some(Arc::clone(&conversation)),
        ..Default::default()
    };
    let (chunks, worker) = spawn_turn(client, config);
    while chunks.recv().is_ok() {}
    worker
        .join()
        .unwrap_or_else(|_| panic!("turn worker panicked"))
        .0
        .ok();
    let requests = requests
        .lock()
        .unwrap_or_else(|error| panic!("{error}"))
        .clone();
    (conversation, requests)
}

#[test]
fn a_kept_conversation_receives_only_the_continuation() {
    let (conversation, requests) = run_continuation(Some(vec!["[time] do the task"]));

    assert_eq!(
        requests,
        [
            "attach".to_string(),
            "history".to_string(),
            format!("send \"\" {}", step_conversation::CONTINUATION),
        ]
    );
    assert!(conversation.stop_error().is_none());
}

#[test]
fn an_unusable_saved_conversation_sends_nothing() {
    for (history, expected) in [
        (None, vec!["attach"]),
        (Some(vec!["something else"]), vec!["attach", "history"]),
        (Some(Vec::new()), vec!["attach", "history"]),
    ] {
        let (conversation, requests) = run_continuation(history);

        assert_eq!(requests, expected);
        assert!(
            conversation
                .stop_error()
                .is_some_and(|error| error.prompt_replay_blocked())
        );
    }
}

#[test]
fn a_first_attempt_records_what_the_model_used() {
    for (tool, kept) in [("read", false), ("bash", true)] {
        let client = fake_harness(move |frame, writer| match &frame.request {
            ApiRequest::CreateSession { .. } => send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session("new-session"),
                },
                writer,
            ),
            ApiRequest::SendMessage { session_id, .. } => {
                send_message_accepted(writer, session_id);
                send_event(
                    jcode_sdk::ApiEvent::ToolStart {
                        session_id: session_id.clone(),
                        call_id: "call".to_string(),
                        name: tool.to_string(),
                    },
                    writer,
                );
                send_text_after_accept(writer, session_id);
            }
            request => panic!("unexpected request: {request:?}"),
        });
        let conversation = StepConversation::open(Some("s1"), None, "implement");
        let config = JcodeRunnerConfig {
            conversation: Some(Arc::clone(&conversation)),
            ..Default::default()
        };
        let (chunks, worker) = spawn_turn(client, config);
        while chunks.recv().is_ok() {}
        worker
            .join()
            .unwrap_or_else(|_| panic!("turn worker panicked"))
            .0
            .ok();

        assert_eq!(conversation.is_pending(), kept, "{tool}");
    }
}

#[test]
fn a_kept_home_holds_only_the_conversation() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let home = temp.path().join("home");
    let outside = temp.path().join("auth.json");
    fs::write(&outside, "login").unwrap_or_else(|error| panic!("{error}"));
    for dir in [
        "sessions",
        "todos",
        "logs",
        "config/jcode",
        "bubblewrap/jcode/sessions",
    ] {
        fs::create_dir_all(home.join(dir)).unwrap_or_else(|error| panic!("{error}"));
    }
    for file in [
        SESSION_ID_FILE,
        "config.toml",
        "mcp.json",
        "config/jcode/provider.env",
        "sessions/saved.json",
        "bubblewrap/jcode/auth.json",
        "bubblewrap/jcode/sessions/saved.json",
    ] {
        fs::write(home.join(file), "x").unwrap_or_else(|error| panic!("{error}"));
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, home.join("auth.json"))
        .unwrap_or_else(|error| panic!("{error}"));

    scrub_retained_home(&home).unwrap_or_else(|error| panic!("{error}"));

    for gone in [
        "auth.json",
        "config.toml",
        "mcp.json",
        "config",
        "logs",
        "bubblewrap/jcode/auth.json",
    ] {
        assert!(!home.join(gone).exists(), "{gone} remains");
    }
    for kept in [
        SESSION_ID_FILE,
        "sessions/saved.json",
        "todos",
        "bubblewrap/jcode/sessions/saved.json",
    ] {
        assert!(home.join(kept).exists(), "{kept} is gone");
    }
    assert!(outside.exists(), "the link target was removed");
}

/// The harness goes away after a `bash` call, with `output` when it answered.
#[test]
fn a_runtime_lost_with_an_unfinished_command_stops_the_step() {
    let moved = "Tool 'bash' was moved to background automatically after 3 seconds";
    for (output, stopped) in [
        (None, true),
        (Some(moved), true),
        (Some("Command started in background."), true),
        (Some("late"), false),
    ] {
        let client = fake_harness(move |frame, writer| match &frame.request {
            ApiRequest::CreateSession { .. } => send_reply(
                frame,
                jcode_sdk::ApiEvent::Attached {
                    session: session("new-session"),
                },
                writer,
            ),
            ApiRequest::SendMessage { session_id, .. } => {
                send_message_accepted(writer, session_id);
                send_event(
                    jcode_sdk::ApiEvent::ToolStart {
                        session_id: session_id.clone(),
                        call_id: "call".to_string(),
                        name: "bash".to_string(),
                    },
                    writer,
                );
                if let Some(output) = output {
                    send_event(
                        jcode_sdk::ApiEvent::ToolDone {
                            session_id: session_id.clone(),
                            call_id: "call".to_string(),
                            name: "bash".to_string(),
                            output: output.to_string(),
                            error: None,
                        },
                        writer,
                    );
                }
                writer
                    .shutdown(std::net::Shutdown::Both)
                    .unwrap_or_else(|error| panic!("{error}"));
            }
            request => panic!("unexpected request: {request:?}"),
        });
        let conversation = StepConversation::open(Some("s1"), None, "implement");
        let config = JcodeRunnerConfig {
            conversation: Some(Arc::clone(&conversation)),
            ..Default::default()
        };
        let (chunks, worker) = spawn_turn(client, config);
        while chunks.recv().is_ok() {}
        let result = worker
            .join()
            .unwrap_or_else(|_| panic!("turn worker panicked"))
            .0;
        assert!(result.is_err(), "{output:?}");

        conversation.attempt_ended(true);

        assert_eq!(conversation.stop_error().is_some(), stopped, "{output:?}");
        assert!(conversation.is_pending());
    }
}
