use super::*;
use serde_json::json;

#[cfg(unix)]
#[tokio::test]
async fn mixed_safe_sdk_failure_uses_same_named_command_model_and_stdin() {
    let spec = disabled_window_spec(json!([
        "same-model",
        {"model": "same-model", "command": ["/bin/sh", "-c", "test \"$1\" = same-model && /bin/cat", "fixture", "{model}"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.prompt = "stdin isolated fixture";
    req.model = Some(&spec);
    req.max_retries = 1;
    for failure in [
        Err(PromptAttemptError::Safe(CruiseError::IoError(
            std::io::Error::from(std::io::ErrorKind::WouldBlock),
        ))),
        Ok(canned(vec![StreamChunk::Unstarted(
            "SDK disconnected before send".into(),
        )])),
    ] {
        let mut failure = Some(failure);
        let (answer, command) = run_with_candidates(
            &req,
            Sdk::Jcode.into(),
            Some(fast_policy(&[])),
            Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
            None,
            |_, model| {
                assert_eq!(model, Some("same-model"));
                failure.take().unwrap_or_else(|| panic!("SDK was retried"))
            },
        )
        .await
        .unwrap_or_else(|error| panic!("{error}"));
        assert!(command);
        assert_eq!(answer.result.output, "stdin isolated fixture");
        assert!(answer.session_id.is_none());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_sdk_stream_outcomes_do_not_dispatch_command() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        "test-mixed-stream/sdk", {"model": "external", "command": ["/bin/sh", "-c", "echo bad >> invoked"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());
    req.max_retries = 2;
    for chunks in [
        vec![limit_chunk()],
        vec![StreamChunk::Delta("partial".into()), limit_chunk()],
        vec![StreamChunk::RetryBarrier, limit_chunk()],
        vec![StreamChunk::Error("HTTP 401 Unauthorized".into())],
        vec![StreamChunk::Error("SDK transport disconnected".into())],
        vec![],
    ] {
        let mut chunks = Some(chunks);
        let result = run_with_candidates(
            &req,
            Sdk::Jcode.into(),
            Some(fast_policy(&[])),
            Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
            None,
            |_, _| {
                Ok(canned(
                    chunks
                        .take()
                        .unwrap_or_else(|| panic!("SDK prompt was replayed")),
                ))
            },
        )
        .await;
        assert!(result.is_err(), "attempt unexpectedly succeeded");
        assert!(
            !temp.path().join("invoked").exists(),
            "command received SDK prompt after uncertain outcome"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_command_exit_with_stderr_limit_is_never_replayed() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "test-cli", "command": ["/bin/sh", "-c", "printf x >> invoked; echo 'HTTP 429' >&2; exit 1"]},
        { "model": "never-launched", "sdk": "jcode" }
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());
    req.max_retries = 2;
    let result = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(fast_policy(&[])),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, _| panic!("SDK received a command prompt with unknown effects"),
    )
    .await;
    let Err(error) = result else {
        panic!("an exit after spawn is not retryable");
    };
    assert!(error.prompt_replay_blocked(), "{error}");
    assert!(!crate::auto_requeue::is_eligible_error(&error));
    assert!(error.to_string().contains("HTTP 429"), "{error}");
    assert_eq!(
        std::fs::read(temp.path().join("invoked")).unwrap_or_default(),
        b"x".to_vec()
    );
}

#[tokio::test]
async fn mixed_start_skips_command_window_without_disabling_same_named_sdk() {
    let spec = disabled_window_spec(json!([
        {"model": "same-name", "command": ["must-not-start"], "disabled_during": ["00:00-24:00"]},
        { "model": "same-name", "sdk": "jcode" }
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    let (outcome, command) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        None,
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, model| {
            assert_eq!(model, Some("same-name"));
            Ok(canned(vec![StreamChunk::Done("sdk output".into())]))
        },
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert!(!command);
    assert_eq!(outcome.result.output, "sdk output");
}

#[tokio::test]
async fn mixed_preflight_rejects_disabled_command_under_effective_restrictions() {
    use crate::config::PermissionMode;
    let spec = disabled_window_spec(json!([
        {"model": "disabled-sdk", "disabled_during": ["00:00-24:00"]},
        {"model": "disabled-cli", "command": ["must-not-start"], "disabled_during": ["00:00-24:00"]}
    ]));
    let env = HashMap::new();
    let mut mcp_servers = crate::config::McpServers::new();
    mcp_servers.insert(
        "fixture".into(),
        crate::config::McpServerConfig {
            command: Some("must-not-start".into()),
            ..Default::default()
        },
    );
    for feature in [
        "read-only",
        "edit",
        "disallowed_tools",
        "mcp_servers",
        "computer_use",
    ] {
        let mut req = base_req(&env);
        req.model = Some(&spec);
        match feature {
            "read-only" => req.permission = PermissionMode::ReadOnly,
            "edit" => req.permission = PermissionMode::Edit,
            "disallowed_tools" => req.tool_policy.deny_web = true,
            "mcp_servers" => req.mcp_servers = &mcp_servers,
            "computer_use" => req.computer_use = true,
            _ => unreachable!(),
        }
        let Err(error) = Executor::Jcode.run(req).await else {
            panic!("incompatible disabled tail accepted");
        };
        assert!(
            matches!(error, CruiseError::InvalidStepConfig(_)),
            "{error}"
        );
        assert!(error.to_string().contains(feature), "{error}");
    }
}

#[tokio::test]
async fn mixed_preflight_still_rejects_required_sdk_tools_with_command_candidates() {
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["must-not-start"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.tools = vec![CruiseTool::new(
        "required_fixture_tool",
        "required fixture tool",
        json!({"type": "object", "properties": {}}),
        Arc::new(|_| Ok(String::new())),
    )];

    let Err(error) = Executor::Jcode.run(req).await else {
        panic!("required SDK tool accepted with a command candidate");
    };
    assert!(
        matches!(error, CruiseError::InvalidStepConfig(_)),
        "{error}"
    );
    assert!(error.to_string().contains("required SDK tools"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_preflight_allows_required_bubblewrap_with_command_candidates() {
    let spec = disabled_window_spec(json!([
        {"model": "fixture/sdk", "disabled_during": ["00:00-24:00"]},
        {"model": "cli", "command": ["/bin/sh", "-c", "cat", "fixture", "{model}"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);

    let outcome = Executor::Jcode
        .run_with_jcode_access(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
        )
        .await
        .unwrap_or_else(|error| {
            panic!("required Bubblewrap rejected a command candidate: {error}")
        });

    assert_eq!(outcome.result.output, "hi");
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_cancellation_during_sdk_attempt_never_starts_the_command() {
    for mid_stream in [false, true] {
        let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let spec = disabled_window_spec(json!([
            "cancel-mixed/sdk",
            {"model": "cancel-cli", "command": ["/bin/sh", "-c", "touch invoked"]}
        ]));
        let token = CancellationToken::new();
        let env = HashMap::new();
        let mut req = base_req(&env);
        req.model = Some(&spec);
        req.working_dir = Some(temp.path());
        req.cancel_token = Some(&token);
        req.max_retries = 1;
        let result = run_with_candidates(
            &req,
            Sdk::Jcode.into(),
            Some(fast_policy(&[])),
            Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
            None,
            |_, _| {
                token.cancel();
                if mid_stream {
                    Ok(canned(vec![StreamChunk::Delta("partial".into())]))
                } else {
                    // An unstarted failure would otherwise switch to the command candidate.
                    Err(PromptAttemptError::Safe(CruiseError::IoError(
                        std::io::Error::from(std::io::ErrorKind::WouldBlock),
                    )))
                }
            },
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "mid_stream={mid_stream}: expected Interrupted"
        );
        assert!(
            !temp.path().join("invoked").exists(),
            "mid_stream={mid_stream}: command started after cancellation"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn mixed_command_identity_includes_argv_not_only_model() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "same-cli", "command": ["/bin/sh", "-c", "printf first"], "disabled_during": ["00:00-24:00"]},
        {"model": "same-cli", "command": ["/bin/sh", "-c", "printf second"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());
    let (outcome, command) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(fast_policy(&[])),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, _| panic!("SDK must not run for a command-only chain"),
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert!(command);
    assert_eq!(outcome.result.output, "second");
}

#[tokio::test]
async fn mixed_sdk_start_stop_error_does_not_fall_back_to_command() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        "stop-mixed/sdk",
        {"model": "stop-cli", "command": ["/bin/sh", "-c", "touch invoked"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());
    req.max_retries = 1;
    let result = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(fast_policy(&[])),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, _| {
            Err(PromptAttemptError::Stop(CruiseError::Other(
                "sdk start rejected".into(),
            )))
        },
    )
    .await;
    let Err(error) = result else {
        panic!("a stopped SDK start must not fall back");
    };
    assert!(error.to_string().contains("sdk start rejected"), "{error}");
    assert!(!temp.path().join("invoked").exists());
}
