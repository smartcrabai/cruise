//! Configuration contracts for the supported SDKs.
use cruise::config::{WorkflowConfig, validate_config};

fn config_error(yaml: &str) -> String {
    match WorkflowConfig::from_yaml(yaml) {
        Ok(config) => match validate_config(&config) {
            Ok(()) => panic!("expected invalid configuration"),
            Err(error) => error.to_string(),
        },
        Err(error) => error.to_string(),
    }
}

#[test]
fn removed_sdk_values_report_the_supported_sdk() {
    for sdk in ["claude", concat!("open", "code")] {
        let yaml = format!(
            "sdk: {sdk}\nmodel: claude/claude-opus-4-5\nsteps:\n  main:\n    prompt: inspect\n"
        );
        let error = config_error(&yaml);
        assert!(
            error.contains(&format!(
                "unsupported SDK \"{sdk}\"; only \"jcode\" and \"devin\" are supported"
            )),
            "{error}"
        );
    }
}

#[test]
fn unsupported_candidate_sdk_and_subagent_objects_are_rejected() {
    let candidate_error = config_error(
        "model: [primary, {sdk: claude, model: fallback}]\nsteps:\n  main:\n    prompt: inspect\n",
    );
    assert!(
        candidate_error.contains("unsupported SDK \"claude\""),
        "{candidate_error}"
    );

    let subagent_error = config_error(
        "subagent_model: {sdk: jcode, model: worker, disabled_during: ['00:00-24:00']}\nsteps:\n  main:\n    prompt: inspect\n",
    );
    assert!(
        subagent_error
            .contains("SDK-qualified model objects are unsupported; use a plain model string"),
        "{subagent_error}"
    );
}

#[test]
fn model_and_plan_model_accept_mixed_backend_candidates_and_schedules() {
    for yaml in [
        "model: [primary, {model: external/model, command: [llm-cli, --model, '{model}'], disabled_during: ['00:00-24:00']}, {model: sdk/model, sdk: jcode}]\nsteps:\n  main:\n    prompt: inspect\n",
        "command: [llm-cli, -p]\nmodel: [primary, {model: inherited-command, disabled_during: ['00:00-24:00']}]\nsteps:\n  main:\n    prompt: inspect\n",
        "plan_model: [{model: external/planner, command: [llm-cli, --plan]}]\nsteps:\n  main:\n    prompt: inspect\n",
    ] {
        let config =
            WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("parse: {error}"));
        validate_config(&config).unwrap_or_else(|error| panic!("validate: {error}"));
    }
}

#[test]
fn mixed_command_candidates_allow_no_file_changes_prompts() {
    let yaml = r#"
sdk: jcode
model:
  - model: fixture/command
    command: [sh, -c, 'printf "%s\n" "fixture"']
  - {model: fixture/sdk, sdk: jcode}
steps:
  implement:
    prompt: inspect
    require_bubblewrap: true
    if:
      no-file-changes: failed
"#;
    let config = WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("parse: {error}"));
    validate_config(&config).unwrap_or_else(|error| panic!("validate: {error}"));
}

#[test]
fn candidate_backend_shapes_reject_invalid_argv_and_role_overrides() {
    for (yaml, expected) in [
        (
            "model: [{model: external, command: []}]\nsteps:\n  main:\n    prompt: inspect\n",
            "nonblank executable",
        ),
        (
            "model: [{model: external, sdk: jcode, command: [runner]}]\nsteps:\n  main:\n    prompt: inspect\n",
            "mutually exclusive",
        ),
        (
            "model: [{model: external, sdk: claude}]\nsteps:\n  main:\n    prompt: inspect\n",
            "unsupported SDK \"claude\"",
        ),
        (
            "advisor_model: [{model: reviewer, disabled_during: ['00:00-24:00'], command: [runner]}]\nsteps:\n  main:\n    prompt: inspect\n",
            "backend overrides",
        ),
    ] {
        let error = config_error(yaml);
        assert!(error.contains(expected), "{expected}: {error}");
    }
    for yaml in [
        "model: [{model: external, command: null}]\nsteps:\n  main:\n    prompt: inspect\n",
        "model: [{model: external, sdk: null}]\nsteps:\n  main:\n    prompt: inspect\n",
    ] {
        assert!(!config_error(yaml).is_empty(), "accepted {yaml}");
    }

    let command_with_nul =
        cruise::config::ModelSpec::Multiple(vec![cruise::config::ModelEntry::SdkModel(
            cruise::config::SdkModel {
                sdk: None,
                command: Some(vec!["runner".into(), "\0".into()]),
                model: "external".into(),
                disabled_during: vec![],
            },
        )]);
    let Err(error) = command_with_nul.validate("model") else {
        panic!("NUL argv must be rejected");
    };
    assert!(error.to_string().contains("NUL"), "{error}");
}

#[test]
fn model_spec_candidate_routing_preserves_legacy_command_strings() {
    let strings: cruise::config::ModelSpec = serde_yaml::from_str("[first, second]")
        .unwrap_or_else(|error| panic!("parse strings: {error}"));
    assert!(!strings.uses_candidate_backends(true));
    assert!(strings.includes_command(true));
    assert!(!strings.includes_command(false));

    let inherited_object: cruise::config::ModelSpec =
        serde_yaml::from_str("[first, {model: second}]")
            .unwrap_or_else(|error| panic!("parse inherited object: {error}"));
    assert!(inherited_object.uses_candidate_backends(true));
    assert!(!inherited_object.uses_candidate_backends(false));
    assert!(inherited_object.includes_command(true));
    assert!(!inherited_object.includes_command(false));

    let sdk_candidate: cruise::config::ModelSpec =
        serde_yaml::from_str("[{model: second, sdk: jcode}]")
            .unwrap_or_else(|error| panic!("parse SDK candidate: {error}"));
    assert!(sdk_candidate.uses_candidate_backends(false));
    assert!(!sdk_candidate.includes_command(false));

    let command_candidate: cruise::config::ModelSpec =
        serde_yaml::from_str("[{model: second, command: [runner]}]")
            .unwrap_or_else(|error| panic!("parse command candidate: {error}"));
    assert!(command_candidate.uses_candidate_backends(false));
    assert!(command_candidate.includes_command(false));

    assert!(cruise::config::ModelSpec::Multiple(vec![]).includes_command(true));
    assert!(!cruise::config::ModelSpec::Multiple(vec![]).includes_command(false));
}

#[test]
fn sdk_qualified_retry_fallback_objects_are_rejected_as_non_string() {
    let error = config_error(
        "sdk: jcode\nmodel: claude/claude-opus-4-5\nretry:\n  fallback_chains:\n    claude/claude-opus-4-5:\n      - {sdk: claude, model: openai/fallback}\nsteps:\n  main:\n    prompt: inspect\n",
    );
    assert!(
        error.contains("retry.fallback_chains") && error.contains("expected a string"),
        "{error}"
    );
}
#[test]
fn sdk_qualified_mcp_entries_are_rejected() {
    let error = config_error(
        "sdk: jcode\nmodel: claude/claude-opus-4-5\nmcp_servers:\n  local:\n    sdk: claude\n    command: local-mcp\nsteps:\n  main:\n    prompt: inspect\n",
    );
    assert!(
        error.contains("mcp_servers") && error.contains("sdk"),
        "{error}"
    );
}

#[test]
fn jcode_keeps_plain_string_fallback_and_subagent_models() {
    let yaml = "sdk: jcode\nmodel: [claude/claude-opus-4-5, openai/fallback]\nsubagent_model: openai/worker\nretry:\n  fallback_chains:\n    claude/claude-opus-4-5:\n      - openai/fallback\nsteps:\n  main:\n    prompt: inspect\n";
    let config =
        WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("parse config: {error}"));
    validate_config(&config).unwrap_or_else(|error| panic!("validate config: {error}"));
}

#[test]
fn jcode_rejects_remote_mcp_transports_but_keeps_stdio() {
    for transport in ["http", "sse"] {
        let yaml = format!(
            "sdk: jcode\nmodel: claude/claude-opus-4-5\nmcp_servers:\n  remote:\n    type: {transport}\n    url: https://example.invalid/mcp\nsteps:\n  main:\n    prompt: inspect\n"
        );
        let error = config_error(&yaml);
        assert!(
            error.contains("mcp_servers") && error.to_ascii_lowercase().contains("stdio"),
            "{error}"
        );
    }

    let config = WorkflowConfig::from_yaml(
        "sdk: jcode\nmodel: claude/claude-opus-4-5\nmcp_servers:\n  local:\n    command: local-mcp\nsteps:\n  main:\n    prompt: inspect\n",
    )
    .unwrap_or_else(|error| panic!("parse stdio config: {error}"));
    validate_config(&config).unwrap_or_else(|error| panic!("validate stdio config: {error}"));
}

#[test]
fn devin_is_a_supported_sdk_for_workflows_and_candidates() {
    for yaml in [
        "sdk: devin\nmodel: opus\nsteps:\n  main:\n    prompt: inspect\n",
        "sdk: devin\nsteps:\n  main:\n    prompt: inspect\n",
        "sdk: jcode\nmodel:\n  - claude/claude-opus-4-6\n  - {model: opus, sdk: devin}\nplan_model:\n  - {model: opus, sdk: devin}\nsteps:\n  main:\n    prompt: inspect\n",
        "sdk: devin\npermission: read-only\nmcp_servers:\n  docs:\n    command: docs-mcp\nsteps:\n  main:\n    prompt: inspect\n",
    ] {
        let config =
            WorkflowConfig::from_yaml(yaml).unwrap_or_else(|error| panic!("parse {yaml}: {error}"));
        validate_config(&config).unwrap_or_else(|error| panic!("validate {yaml}: {error}"));
    }
}

#[test]
fn devin_rejects_features_it_cannot_honor() {
    for (yaml, expected) in [
        (
            "sdk: devin\nmodel: opus:high\nsteps:\n  main:\n    prompt: inspect\n",
            "must not carry an `:effort` suffix",
        ),
        (
            "model: [{model: 'opus:high', sdk: devin}]\nsteps:\n  main:\n    prompt: inspect\n",
            "must not carry an `:effort` suffix",
        ),
        (
            "sdk: devin\nmodel: opus\ncomputer_use: true\nsteps:\n  main:\n    prompt: inspect\n",
            "computer_use requires the jcode backend",
        ),
        (
            "sdk: devin\nmodel: opus\nsubagent_model: claude/sonnet\nsteps:\n  main:\n    prompt: inspect\n",
            "not supported on the devin backend",
        ),
    ] {
        let error = config_error(yaml);
        assert!(error.contains(expected), "{expected}: {error}");
    }
}
