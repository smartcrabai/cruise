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
    for feature in ["disallowed_tools", "mcp_servers", "computer_use"] {
        let mut req = base_req(&env);
        req.model = Some(&spec);
        match feature {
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

#[test]
fn restricted_permission_skips_command_candidates_in_order() {
    use crate::config::PermissionMode;
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["must-not-start"]},
        {"model": "skip/first", "sdk": "jcode"},
        {"model": "cli-2", "command": ["must-not-start"]},
        {"model": "skip/second", "sdk": "jcode"}
    ]));
    let env = HashMap::new();
    for permission in [PermissionMode::ReadOnly, PermissionMode::Edit] {
        let notices = std::sync::Mutex::new(Vec::new());
        let on_notice = |notice: &str| {
            notices
                .lock()
                .unwrap_or_else(|error| panic!("{error}"))
                .push(notice.to_owned());
        };
        let mut req = base_req(&env);
        req.model = Some(&spec);
        req.permission = permission;
        req.on_notice = Some(&on_notice);
        let candidates = runnable_candidates(
            resolve_candidates(Some(&spec), Sdk::Jcode),
            &req,
            CommandAlternative::None,
        )
        .unwrap_or_else(|error| panic!("{permission:?}: {error}"));
        let models = candidates
            .iter()
            .map(|candidate| (candidate.backend.is_command(), candidate.model.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            models,
            [(false, Some("skip/first")), (false, Some("skip/second"))]
        );
        let notices = notices
            .into_inner()
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("#1, #3"), "{notices:?}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn restricted_permission_never_starts_a_leading_command_candidate() {
    use crate::config::PermissionMode;
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["/bin/sh", "-c", "touch invoked"]},
        {"model": "skip-window/sdk", "sdk": "jcode", "disabled_during": ["00:00-24:00"]}
    ]));
    let env = HashMap::new();
    for permission in [PermissionMode::ReadOnly, PermissionMode::Edit] {
        let mut req = base_req(&env);
        req.model = Some(&spec);
        req.permission = permission;
        req.working_dir = Some(temp.path());
        // The only jcode candidate is window-blocked, so no backend starts.
        let Err(error) = Executor::Jcode.run(req).await else {
            panic!("{permission:?}: a window-blocked jcode candidate cannot run");
        };
        assert!(!error.to_string().contains("cannot honor"), "{error}");
        assert!(!temp.path().join("invoked").exists());
    }
}

#[test]
fn restricted_permission_rejects_command_only_chain_with_step_and_candidates() {
    use crate::config::PermissionMode;
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["must-not-start"]},
        {"model": "cli-2", "command": ["must-not-start"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.permission = PermissionMode::ReadOnly;
    req.usage = Some(crate::usage::UsageScope {
        session_id: None,
        step: Some("quint-draft"),
        purpose: crate::usage::UsagePurpose::WorkflowStep,
    });
    let Err(error) = runnable_candidates(
        resolve_candidates(Some(&spec), Sdk::Jcode),
        &req,
        CommandAlternative::None,
    ) else {
        panic!("a command-only chain cannot honor read-only");
    };
    let message = error.to_string();
    for fragment in ["step 'quint-draft'", "read-only", "#1, #2"] {
        assert!(message.contains(fragment), "{fragment:?} in {message}");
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
async fn strict_command_only_candidate_chain_stops_before_starting_command() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["/bin/sh", "-c", "touch invoked"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());

    let Err(error) = Executor::Jcode
        .run_with_candidate_origin(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
            true,
        )
        .await
    else {
        panic!("a command-only strict chain must not run unconfined");
    };

    assert!(
        matches!(error, CruiseError::InvalidStepConfig(_)),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("no isolatable candidate available"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
}

#[cfg(all(unix, not(all(target_os = "linux", feature = "jcode-bubblewrap"))))]
#[tokio::test]
async fn strict_mixed_chain_stops_before_command_when_isolation_is_unavailable() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["/bin/sh", "-c", "touch invoked"]},
        {"model": "fixture/sdk", "sdk": "jcode"}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());

    let Err(error) = Executor::Jcode
        .run_with_candidate_origin(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
            true,
        )
        .await
    else {
        panic!("strict isolation must stop before spawning on this host");
    };

    assert!(
        matches!(error, CruiseError::InvalidStepConfig(_)),
        "{error}"
    );
    assert!(
        error.to_string().contains("isolation unavailable on host"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn strict_filtering_never_runs_command_when_sdk_is_window_blocked() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["/bin/sh", "-c", "touch invoked"]},
        {"model": "strict-window/sdk", "sdk": "jcode", "disabled_during": ["00:00-24:00"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());

    let Err(error) = Executor::Jcode
        .run_inner(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
            CommandAlternative::None,
            true,
            || true,
        )
        .await
    else {
        panic!("a window-blocked SDK must stop the strict chain");
    };

    assert!(
        error
            .to_string()
            .contains("no isolatable candidate available"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn strict_fallback_chain_naming_only_command_is_an_explicit_error() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "strict-sdk/main", "sdk": "jcode"},
        {"model": "test-chain/cli", "command": ["/bin/sh", "-c", "touch invoked"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());

    let result = crate::retry::with_active_policy(
        Some(fast_policy(&[("test-chain/*", &["test-chain/spare"])])),
        Executor::Jcode.run_inner(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
            CommandAlternative::None,
            true,
            || true,
        ),
    )
    .await;
    let Err(error) = result else {
        panic!("a command-only fallback chain must reject the strict step");
    };

    assert!(
        error
            .to_string()
            .contains("names only command or devin candidates"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn narrowed_command_candidate_origin_keeps_candidate_chain_validation() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let scalar: ModelSpec =
        serde_yaml::from_str("cli").unwrap_or_else(|error| panic!("scalar fixture: {error}"));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&scalar);
    req.working_dir = Some(temp.path());

    let result = crate::retry::with_active_policy(
        Some(fast_policy(&[("cli", &["spare"])])),
        Executor::Command {
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "touch invoked".to_string(),
            ],
        }
        .run_inner(
            req,
            crate::backend::jcode::SandboxAccess::default(),
            CommandAlternative::None,
            true,
            || true,
        ),
    )
    .await;
    let Err(error) = result else {
        panic!("a narrowed command candidate must keep candidate-chain validation");
    };

    assert!(
        error
            .to_string()
            .contains("cannot override a model candidate list containing command backends"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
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

#[cfg(unix)]
#[tokio::test]
async fn strict_safe_sdk_refusal_stops_as_no_isolatable_candidate() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "strict-safe/sdk", "sdk": "jcode"},
        {"model": "cli", "command": ["/bin/sh", "-c", "touch invoked"]}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());
    let candidates = resolve_candidates(Some(&spec), Sdk::Jcode)
        .into_iter()
        .filter(|candidate| !candidate.backend.is_command())
        .collect::<Vec<_>>();

    let Err(error) = run_with_candidates_inner(
        &req,
        Sdk::Jcode.into(),
        Some(fast_policy(&[])),
        Some(candidates),
        None,
        true,
        |_, _| {
            Err(PromptAttemptError::Safe(CruiseError::IoError(
                std::io::Error::from(std::io::ErrorKind::WouldBlock),
            )))
        },
    )
    .await
    else {
        panic!("a safe SDK refusal must not start a command");
    };

    assert!(
        error
            .to_string()
            .contains("no isolatable candidate available"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
}

#[tokio::test]
async fn strict_isolation_init_failure_stops_without_switching_candidates() {
    let spec = disabled_window_spec(json!([
        {"model": "strict-init/primary", "sdk": "jcode"},
        {"model": "strict-init/spare", "sdk": "jcode"}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.max_retries = 2;
    let mut starts = 0;

    let Err(error) = run_with_candidates_inner(
        &req,
        Sdk::Jcode.into(),
        Some(fast_policy(&[])),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        true,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                StreamChunk::Error("Bubblewrap isolation init failed".into()),
            ]))
        },
    )
    .await
    else {
        panic!("isolation initialization failure must stop the step");
    };

    assert!(
        error
            .to_string()
            .contains("Bubblewrap isolation init failed"),
        "{error}"
    );
    assert_eq!(starts, 1, "init failure must not switch candidates");
}

#[cfg(unix)]
#[tokio::test]
async fn strict_isolation_removes_devin_candidates_like_commands() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let spec = disabled_window_spec(json!([
        {"model": "cli", "command": ["/bin/sh", "-c", "touch invoked"]},
        {"model": "opus", "sdk": "devin"}
    ]));
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.working_dir = Some(temp.path());

    let Err(error) = Executor::Jcode
        .run_with_candidate_origin(
            req,
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap: true,
                ..Default::default()
            },
            true,
        )
        .await
    else {
        panic!("Devin cannot run inside Cruise's Bubblewrap sandbox");
    };
    assert!(
        error
            .to_string()
            .contains("no isolatable candidate available"),
        "{error}"
    );
    assert!(!temp.path().join("invoked").exists());
}

#[tokio::test]
async fn devin_candidates_reject_unsupported_requests_before_launch() {
    let spec = disabled_window_spec(json!([{"model": "opus", "sdk": "devin"}]));
    let subagent = crate::config::ModelEntry::String("claude/sonnet".to_owned());
    let effort = disabled_window_spec(json!([{"model": "opus:high", "sdk": "devin"}]));
    let env = HashMap::new();
    for (case, expected) in [
        ("computer_use", "cannot honor computer_use"),
        ("subagent_model", "cannot honor subagent_model"),
        ("effort", "must not carry an `:effort` suffix"),
    ] {
        let mut req = base_req(&env);
        req.model = Some(&spec);
        match case {
            "computer_use" => req.computer_use = true,
            "subagent_model" => req.subagent_model = Some(&subagent),
            _ => req.model = Some(&effort),
        }
        let Err(error) = Executor::Jcode.run(req).await else {
            panic!("{case} must be rejected");
        };
        assert!(error.to_string().contains(expected), "{case}: {error}");
    }
}

#[test]
fn devin_is_selected_by_name_and_owns_its_default_backend() {
    let executor = Executor::new(Some("devin"), &[]);
    assert!(executor.is_sdk());
    assert_eq!(executor.default_backend(), Sdk::Devin.into());
    let spec = disabled_window_spec(json!(["opus"]));
    assert!(executor.step_includes_devin(None, Some(&spec)));
    assert!(!Executor::Jcode.step_includes_devin(None, Some(&spec)));
}

#[test]
fn a_missing_devin_cli_is_safe_to_fall_back_but_bad_models_stop() {
    let temp = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let env = HashMap::from([(
        "PATH".to_owned(),
        temp.path().to_string_lossy().into_owned(),
    )]);
    let mut req = base_req(&env);
    req.working_dir = Some(temp.path());
    assert!(matches!(
        build_devin_config(&req, Some("opus")),
        Err(PromptAttemptError::Safe(_))
    ));
    assert!(matches!(
        build_devin_config(&req, Some("opus:high")),
        Err(PromptAttemptError::Stop(_))
    ));
}

#[tokio::test]
async fn strict_resume_never_continues_another_sdk_conversation() {
    let env = HashMap::new();
    let spec = disabled_window_spec(json!(["opus"]));
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.resume = Some(SdkSessionId {
        sdk: Sdk::Jcode,
        id: "plan-conversation".to_owned(),
    });
    req.strict_resume = true;
    let Err(error) = Executor::Devin.run(req).await else {
        panic!("verification must not start a fresh Devin session");
    };
    assert!(
        error
            .to_string()
            .contains("cannot continue a jcode conversation on devin"),
        "{error}"
    );
}

// -- retry.devin_prompt_limit_resend ----------------------------------------

/// The error shape the Devin backend reports for a fresh session whose
/// `session/prompt` was refused for a usage limit before any observed turn
/// activity.
fn prompt_limit_chunk() -> StreamChunk {
    StreamChunk::PromptLimit(LimitError {
        provider: "devin".to_string(),
        detail: "Reached free model rate limit".to_string(),
    })
}

/// A retry policy opted into `devin_prompt_limit_resend`.
fn resend_policy() -> Arc<RetryPolicy> {
    Arc::new(RetryPolicy::new(crate::config::RetryConfig {
        base_delay_ms: 1,
        max_delay_ms: 300_000,
        model_fallback: true,
        devin_prompt_limit_resend: true,
        fallback_chains: HashMap::new(),
    }))
}

/// Each case uses its own Devin model id: a switch cools that id down for the
/// whole process.
fn devin_then_jcode_spec(devin: &str) -> ModelSpec {
    disabled_window_spec(json!([
        {"model": devin, "sdk": "devin"},
        {"model": "test-pl-spare", "sdk": "jcode"}
    ]))
}

#[cfg(unix)]
#[tokio::test]
async fn opted_in_prompt_limit_switches_once_to_the_next_candidate() {
    let spec = devin_then_jcode_spec("test-pl-switch");
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.max_retries = 1;
    let checkpoints = Mutex::new(Vec::new());
    let callback = |session: &SdkSessionId| {
        checkpoints
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(session.clone());
        Ok(())
    };
    req.on_session_id = Some(&callback);
    let mut attempts = Vec::new();
    let (answer, _) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |sdk, model| {
            attempts.push((sdk, model.map(str::to_owned), resume_for(&req, sdk)));
            Ok(canned(if sdk == Sdk::Devin {
                vec![
                    StreamChunk::Session("devin-session".into()),
                    StreamChunk::RetryBarrier,
                    prompt_limit_chunk(),
                ]
            } else {
                vec![
                    StreamChunk::Session("jcode-session".into()),
                    StreamChunk::Done("done".into()),
                ]
            }))
        },
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(answer.result.output, "done");
    assert_eq!(
        attempts,
        [
            (Sdk::Devin, Some("test-pl-switch".to_owned()), None),
            (Sdk::Jcode, Some("test-pl-spare".to_owned()), None),
        ],
        "the interrupted Devin session id must never resume another candidate"
    );
    // The final session is the succeeding candidate's; both ids were
    // checkpointed in order and neither crossed into the other backend.
    assert_eq!(
        answer.session_id,
        Some(SdkSessionId {
            sdk: Sdk::Jcode,
            id: "jcode-session".to_owned()
        }),
    );
    let saved = checkpoints
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        saved.as_slice(),
        [
            SdkSessionId {
                sdk: Sdk::Devin,
                id: "devin-session".to_owned()
            },
            SdkSessionId {
                sdk: Sdk::Jcode,
                id: "jcode-session".to_owned()
            },
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn prompt_limit_stays_barriered_without_the_opt_in() {
    let spec = devin_then_jcode_spec("test-pl-default");
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.max_retries = 2;
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(fast_policy(&[])),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                prompt_limit_chunk(),
            ]))
        },
    )
    .await
    else {
        panic!("default configuration must not resend a sent prompt");
    };
    assert_eq!(starts, 1);
    assert!(error.prompt_replay_blocked(), "{error}");
    assert!(error.to_string().contains("rate limit"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "four independent negative gates share one canned shape"
)]
async fn prompt_limit_is_not_resent_without_budget_or_candidate_or_freshness() {
    let spec = devin_then_jcode_spec("test-pl-gated");
    let env = HashMap::new();
    // Budget 0, despite the opt-in.
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.max_retries = 0;
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                prompt_limit_chunk(),
            ]))
        },
    )
    .await
    else {
        panic!("budget 0 must stop with the original error");
    };
    assert_eq!(starts, 1);
    assert!(error.prompt_replay_blocked(), "{error}");

    // No next candidate.
    let solo = disabled_window_spec(json!([{"model": "test-pl-solo", "sdk": "devin"}]));
    let mut req = base_req(&env);
    req.model = Some(&solo);
    req.max_retries = 2;
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&solo), Sdk::Jcode)),
        None,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                prompt_limit_chunk(),
            ]))
        },
    )
    .await
    else {
        panic!("a missing candidate must stop with the original error");
    };
    assert_eq!(starts, 1);
    assert!(error.prompt_replay_blocked(), "{error}");

    // A resumed session never qualifies.
    let resumed = devin_then_jcode_spec("test-pl-resumed");
    let mut req = base_req(&env);
    req.model = Some(&resumed);
    req.max_retries = 2;
    req.resume = Some(SdkSessionId {
        sdk: Sdk::Devin,
        id: "resumed-session".to_owned(),
    });
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&resumed), Sdk::Jcode)),
        None,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                prompt_limit_chunk(),
            ]))
        },
    )
    .await
    else {
        panic!("a resumed session must keep the barrier");
    };
    assert_eq!(starts, 1);
    assert!(error.prompt_replay_blocked(), "{error}");

    // Output streamed before the refusal keeps the barrier too.
    let streamed = devin_then_jcode_spec("test-pl-streamed");
    let mut req = base_req(&env);
    req.model = Some(&streamed);
    req.max_retries = 2;
    let streamed_lines = Mutex::new(Vec::new());
    let on_stdout = |line: &str| {
        streamed_lines
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(line.to_owned());
    };
    let streams = crate::step::prompt::StreamCallbacks {
        on_stdout: Some(&on_stdout),
        on_stderr: None,
    };
    req.stream = Some(&streams);
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&streamed), Sdk::Jcode)),
        None,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                StreamChunk::Delta("partial".into()),
                prompt_limit_chunk(),
            ]))
        },
    )
    .await
    else {
        panic!("streamed output must keep the barrier");
    };
    assert_eq!(starts, 1);
    assert!(error.prompt_replay_blocked(), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_later_candidate_failure_after_the_resend_stays_replay_blocked() {
    let spec = devin_then_jcode_spec("test-pl-later");
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.max_retries = 1;
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |sdk, _| {
            starts += 1;
            if sdk == Sdk::Devin {
                Ok(canned(vec![
                    StreamChunk::RetryBarrier,
                    prompt_limit_chunk(),
                ]))
            } else {
                // The next candidate fails before sending anything; the
                // refused Devin prompt was still sent, so the final error
                // must keep the replay block.
                Err(PromptAttemptError::Safe(CruiseError::IoError(
                    std::io::Error::from(std::io::ErrorKind::WouldBlock),
                )))
            }
        },
    )
    .await
    else {
        panic!("the run must fail with the later candidate's error");
    };
    assert_eq!(starts, 2);
    assert!(error.prompt_replay_blocked(), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn plain_limit_chunks_keep_the_existing_barrier_with_the_opt_in() {
    let spec = devin_then_jcode_spec("test-pl-plain");
    let env = HashMap::new();
    let mut req = base_req(&env);
    req.model = Some(&spec);
    req.max_retries = 2;
    let mut starts = 0;
    let Err(error) = run_with_candidates(
        &req,
        Sdk::Jcode.into(),
        Some(resend_policy()),
        Some(resolve_candidates(Some(&spec), Sdk::Jcode)),
        None,
        |_, _| {
            starts += 1;
            Ok(canned(vec![
                StreamChunk::RetryBarrier,
                StreamChunk::Limit(LimitError {
                    provider: "devin".to_string(),
                    detail: "HTTP status 429 too many requests".to_string(),
                }),
            ]))
        },
    )
    .await
    else {
        panic!("the plain 429 regression path must not switch candidates");
    };
    assert_eq!(
        starts, 1,
        "a barriered Limit never switches in a mixed chain"
    );
    assert!(error.prompt_replay_blocked(), "{error}");
}
