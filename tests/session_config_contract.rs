use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use cruise::application::{CruiseApplication, NewSessionRequest};
use cruise::config::WorkflowConfig;
use cruise::planning::plan_conversation_key;
use cruise::session::SessionManager;
use cruise::session_config::{SessionConfigRef, config_reloader_for_reference};
use cruise::session_edit::{CurrentStepUpdate, SessionSettingsUpdate, update_session_settings};
use serde_json::{Value, json};
use tempfile::TempDir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    key: &'static str,
    previous: Option<OsString>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &OsStr) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: every test using this guard holds ENV_LOCK for its full lifetime.
        unsafe { std::env::set_var(key, value) };
        Self { key, previous }
    }

    fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        // SAFETY: every test using this guard holds ENV_LOCK for its full lifetime.
        unsafe { std::env::remove_var(key) };
        Self { key, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: the guard is only created while ENV_LOCK is held.
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

fn file_ref(path: &Path) -> Value {
    json!({
        "kind": "file",
        "path": path.to_string_lossy(),
    })
}

fn builtin_snapshot_ref() -> Value {
    json!({"kind": "builtin_snapshot"})
}

fn repo_snapshot_ref(relative_path: &str) -> Value {
    json!({
        "kind": "repo_snapshot",
        "relative_path": relative_path,
    })
}

fn inline_snapshot_ref() -> Value {
    json!({"kind": "inline_snapshot"})
}

fn state_value(id: &str, base_dir: &Path, config: &Value) -> Value {
    let phase = json!("Planned");
    state_value_with_phase(id, base_dir, &phase, config)
}

fn state_value_with_phase(id: &str, base_dir: &Path, phase: &Value, config: &Value) -> Value {
    json!({
        "id": id,
        "base_dir": base_dir.to_string_lossy(),
        "phase": phase,
        "config": config,
        "input": "session config contract",
        "created_at": "2026-09-21T00:00:00Z",
    })
}

fn write_state(manager: &SessionManager, id: &str, state: &Value) {
    let path = manager.state_path(id);
    fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))
        .unwrap_or_else(|error| panic!("create state directory: {error}"));
    let bytes = serde_json::to_vec_pretty(state)
        .unwrap_or_else(|error| panic!("serialize state fixture: {error}"));
    fs::write(path, bytes).unwrap_or_else(|error| panic!("write state fixture: {error}"));
}

fn read_state_json(manager: &SessionManager, id: &str) -> Value {
    let bytes = fs::read(manager.state_path(id))
        .unwrap_or_else(|error| panic!("read persisted state: {error}"));
    serde_json::from_slice(&bytes).unwrap_or_else(|error| panic!("parse persisted state: {error}"))
}

fn write_session_snapshot(manager: &SessionManager, id: &str, yaml: &str) {
    let path = manager.sessions_dir().join(id).join("config.yaml");
    fs::create_dir_all(path.parent().unwrap_or_else(|| Path::new(".")))
        .unwrap_or_else(|error| panic!("create snapshot directory: {error}"));
    fs::write(path, yaml).unwrap_or_else(|error| panic!("write snapshot fixture: {error}"));
}

fn request_value(
    input: &str,
    base_dir: &Path,
    config_path: Option<&Path>,
    config_yaml: Option<&str>,
) -> Value {
    let mut value = json!({
        "input": input,
        "baseDir": base_dir.to_string_lossy(),
        "skippedSteps": [],
    });
    if let Some(path) = config_path {
        value["configPath"] = json!(path.to_string_lossy());
    }
    if let Some(yaml) = config_yaml {
        value["configYaml"] = json!(yaml);
    }
    value
}

fn request_from_value(value: Value) -> NewSessionRequest {
    serde_json::from_value(value).unwrap_or_else(|error| panic!("decode request fixture: {error}"))
}

fn assert_file_reference(manager: &SessionManager, id: &str, expected_path: &Path) {
    let state = read_state_json(manager, id);
    assert_eq!(state["config"]["kind"], "file");
    assert_eq!(
        state["config"]["path"],
        expected_path.to_string_lossy().as_ref()
    );
    assert!(state.get("config_source").is_none());
    assert!(state.get("config_path").is_none());
    assert!(
        !manager.sessions_dir().join(id).join("config.yaml").exists(),
        "a live File reference must not be replaced with a session snapshot"
    );
}

fn load_config_error(manager: &SessionManager, id: &str) -> String {
    let state = manager
        .load(id)
        .unwrap_or_else(|error| panic!("load state before config read: {error}"));
    match manager.load_config(&state) {
        Ok(config) => panic!("expected config load to fail, got {config:?}"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn session_state_round_trips_all_tagged_config_references_without_legacy_fields() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let base_dir = temp.path().join("repo");
    let refs = [
        ("file", file_ref(&temp.path().join("explicit.yaml"))),
        ("builtin", builtin_snapshot_ref()),
        ("repo", repo_snapshot_ref(".cruise/review.yaml")),
        ("inline", inline_snapshot_ref()),
    ];

    for (index, (label, config_ref)) in refs.into_iter().enumerate() {
        let id = format!("2026092100{index:04}");
        write_state(&manager, &id, &state_value(&id, &base_dir, &config_ref));

        let state = manager
            .load(&id)
            .unwrap_or_else(|error| panic!("{label} reference must deserialize: {error}"));
        manager
            .save(&state)
            .unwrap_or_else(|error| panic!("{label} reference must serialize: {error}"));

        let saved = read_state_json(&manager, &id);
        assert_eq!(
            saved["config"], config_ref,
            "reference kind changed for {label}"
        );
        assert!(
            saved.get("config_source").is_none(),
            "legacy config_source leaked into persisted {label} state"
        );
        assert!(
            saved.get("config_path").is_none(),
            "legacy config_path leaked into persisted {label} state"
        );
    }
}

#[test]
fn state_rejects_missing_unknown_and_incomplete_config_references() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let base_dir = temp.path().join("repo");
    let cases = [
        ("missing", Value::Null, "config"),
        ("unknown", json!({"kind": "future_reference"}), "unknown"),
        ("file_without_path", json!({"kind": "file"}), "path"),
    ];

    for (index, (label, config_ref, expected_fragment)) in cases.into_iter().enumerate() {
        let id = format!("2026092101{index:04}");
        let mut state = state_value(&id, &base_dir, &config_ref);
        if label == "missing" {
            state
                .as_object_mut()
                .unwrap_or_else(|| panic!("state fixture must be an object"))
                .remove("config");
        }
        write_state(&manager, &id, &state);

        let error = manager.load(&id).map_or_else(
            |error| error.to_string(),
            |value| panic!("accepted {label}: {value:?}"),
        );
        assert!(
            error.to_lowercase().contains(expected_fragment),
            "{label} error should identify {expected_fragment}, got: {error}"
        );
        assert!(
            !error.contains("config_source"),
            "old state fields must not be used as a compatibility fallback: {error}"
        );
    }
}

#[test]
fn application_creation_persists_file_references_for_explicit_env_auto_and_user_sources() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let application = CruiseApplication::new(manager.clone());
    fs::create_dir_all(temp.path().join("xdg-state").join("cruise"))
        .unwrap_or_else(|error| panic!("history directory: {error}"));
    let _xdg_config = EnvGuard::set(
        "XDG_CONFIG_HOME",
        temp.path().join("xdg-config").as_os_str(),
    );
    let _xdg_state = EnvGuard::set("XDG_STATE_HOME", temp.path().join("xdg-state").as_os_str());
    let _cruise_config = EnvGuard::remove("CRUISE_CONFIG");

    let explicit_base = temp.path().join("explicit-base");
    let explicit_path = temp.path().join("explicit.yaml");
    fs::create_dir_all(&explicit_base).unwrap_or_else(|error| panic!("explicit base: {error}"));
    fs::write(
        &explicit_path,
        "command: [explicit]\nsteps:\n  s:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("explicit config: {error}"));
    let explicit = application
        .create_session(request_from_value(request_value(
            "explicit",
            &explicit_base,
            Some(&explicit_path),
            None,
        )))
        .unwrap_or_else(|error| panic!("explicit session: {error}"));
    assert_file_reference(&manager, &explicit.id, &explicit_path);

    let auto_base = temp.path().join("auto-base");
    let auto_path = auto_base.join("cruise.yaml");
    fs::create_dir_all(&auto_base).unwrap_or_else(|error| panic!("auto base: {error}"));
    fs::write(
        &auto_path,
        "command: [auto]\nsteps:\n  s:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("auto config: {error}"));
    let auto = application
        .create_session(request_from_value(request_value(
            "auto", &auto_base, None, None,
        )))
        .unwrap_or_else(|error| panic!("auto session: {error}"));
    assert_file_reference(&manager, &auto.id, &auto_path);

    let env_base = temp.path().join("env-base");
    let env_path = temp.path().join("env.yaml");
    fs::create_dir_all(&env_base).unwrap_or_else(|error| panic!("env base: {error}"));
    fs::write(
        &env_path,
        "command: [env]\nsteps:\n  s:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("env config: {error}"));
    let env_config = EnvGuard::set("CRUISE_CONFIG", env_path.as_os_str());
    let env_session = application
        .create_session(request_from_value(request_value(
            "env", &env_base, None, None,
        )))
        .unwrap_or_else(|error| panic!("env session: {error}"));
    drop(env_config);
    assert_file_reference(&manager, &env_session.id, &env_path);

    let user_base = temp.path().join("user-base");
    let user_path = temp
        .path()
        .join("xdg-config")
        .join("cruise")
        .join("workflows")
        .join("user.yaml");
    fs::create_dir_all(&user_base).unwrap_or_else(|error| panic!("user base: {error}"));
    fs::create_dir_all(user_path.parent().unwrap_or_else(|| Path::new(".")))
        .unwrap_or_else(|error| panic!("user workflow directory: {error}"));
    fs::write(
        &user_path,
        "command: [user]\nsteps:\n  s:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("user config: {error}"));
    let user = application
        .create_session(request_from_value(request_value(
            "user", &user_base, None, None,
        )))
        .unwrap_or_else(|error| panic!("user session: {error}"));
    assert_file_reference(&manager, &user.id, &user_path);
}

#[test]
fn new_session_rejects_config_path_and_inline_yaml_together_without_publishing_state() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let application = CruiseApplication::new(manager.clone());
    let base_dir = temp.path().join("repo");
    let file_path = temp.path().join("file.yaml");
    fs::create_dir_all(&base_dir).unwrap_or_else(|error| panic!("base dir: {error}"));
    fs::write(
        &file_path,
        "command: [file]\nsteps:\n  s:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("file config: {error}"));

    let result = application.create_session(request_from_value(request_value(
        "ambiguous",
        &base_dir,
        Some(&file_path),
        Some("command: [inline]\nsteps:\n  s:\n    command: \"true\"\n"),
    )));

    assert!(
        result.is_err(),
        "two config inputs must be rejected as ambiguous"
    );
    assert!(
        application
            .list_sessions()
            .unwrap_or_else(|error| panic!("list sessions: {error}"))
            .is_empty(),
        "an ambiguous request must not publish a new session"
    );
}

fn assert_inline_snapshot_survives_dependency_changes(
    manager: &SessionManager,
    application: &CruiseApplication,
    id: &str,
    dependency: &Path,
    snapshot_bytes: &[u8],
) {
    let snapshot = manager.sessions_dir().join(id).join("config.yaml");
    for replacement in [Some("steps:\n  changed:\n    prompt: changed\n"), None] {
        if let Some(yaml) = replacement {
            fs::write(dependency, yaml).unwrap_or_else(|error| panic!("{error}"));
        } else {
            fs::remove_file(dependency).unwrap_or_else(|error| panic!("{error}"));
        }
        let reloaded = manager
            .load_config(&manager.load(id).unwrap_or_else(|error| panic!("{error}")))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            reloaded.steps["inline/local-follow-up"].prompt.as_deref(),
            Some("persisted local {input}")
        );
        let graph = application
            .session_dag(id)
            .unwrap_or_else(|error| panic!("load graph: {error}"))
            .unwrap_or_else(|| panic!("application returned no graph"));
        assert!(graph.nodes.contains_key("inline/local-follow-up"));
        assert!(!graph.nodes.contains_key("inline/changed"));
        assert_eq!(
            fs::read(&snapshot).unwrap_or_else(|error| panic!("{error}")),
            snapshot_bytes
        );
    }
}

#[test]
fn inline_yaml_is_saved_as_an_inline_snapshot_and_is_not_reclassified_as_builtin() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let _xdg_config = EnvGuard::set("XDG_CONFIG_HOME", temp.path().join("config").as_os_str());
    let manager = SessionManager::new(temp.path().join("data"));
    let application = CruiseApplication::new(manager.clone());
    fs::create_dir_all(temp.path().join("xdg-state").join("cruise"))
        .unwrap_or_else(|error| panic!("history directory: {error}"));
    let _xdg_state = EnvGuard::set("XDG_STATE_HOME", temp.path().join("xdg-state").as_os_str());
    let _xdg_config = EnvGuard::set(
        "XDG_CONFIG_HOME",
        temp.path().join("xdg-config").as_os_str(),
    );
    let _cruise_config = EnvGuard::remove("CRUISE_CONFIG");
    let base_dir = temp.path().join("repo");
    fs::create_dir_all(&base_dir).unwrap_or_else(|error| panic!("base dir: {error}"));
    fs::write(
        base_dir.join("cruise.yaml"),
        "command: [local]\nsteps:\n  local:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("local config: {error}"));
    let dependency = base_dir.join("_shared/after-pr.yaml");
    fs::create_dir_all(
        dependency
            .parent()
            .unwrap_or_else(|| panic!("dependency has no parent")),
    )
    .unwrap_or_else(|error| panic!("shared directory: {error}"));
    fs::write(
        &dependency,
        "inputs: [message]\nsteps:\n  local-follow-up:\n    prompt: '{inputs.message}'\n",
    )
    .unwrap_or_else(|error| panic!("local dependency: {error}"));
    let inline_yaml = "command: [inline]\nsteps:\n  inline:\n    workflow_call: ./_shared/after-pr.yaml\n    with:\n      message: 'persisted local {input}'\n";

    let state = application
        .create_session(request_from_value(request_value(
            "inline",
            &base_dir,
            None,
            Some(inline_yaml),
        )))
        .unwrap_or_else(|error| panic!("inline session: {error}"));
    let saved = read_state_json(&manager, &state.id);
    assert_eq!(saved["config"]["kind"], "inline_snapshot");
    assert!(saved.get("config_source").is_none());
    assert!(saved.get("config_path").is_none());

    let snapshot = manager.sessions_dir().join(&state.id).join("config.yaml");
    assert!(
        snapshot.is_file(),
        "inline creation must persist config.yaml"
    );
    let loaded = manager
        .load_config(
            &manager
                .load(&state.id)
                .unwrap_or_else(|error| panic!("load state: {error}")),
        )
        .unwrap_or_else(|error| panic!("load inline snapshot: {error}"));
    assert_eq!(loaded.command, vec!["inline".to_string()]);
    assert_eq!(
        loaded.steps["inline/local-follow-up"].prompt.as_deref(),
        Some("persisted local {input}")
    );
    let snapshot_bytes = fs::read(&snapshot).unwrap_or_else(|error| panic!("{error}"));
    let persisted: serde_yaml::Value =
        serde_yaml::from_slice(&snapshot_bytes).unwrap_or_else(|error| panic!("{error}"));
    assert!(persisted.get("inputs").is_none());
    let persisted_step = &persisted["steps"]["inline/local-follow-up"];
    for field in ["with", "workflow_call", "prompt_file"] {
        assert!(
            persisted_step.get(field).is_none(),
            "snapshot retains {field}"
        );
    }
    assert_inline_snapshot_survives_dependency_changes(
        &manager,
        &application,
        &state.id,
        &dependency,
        &snapshot_bytes,
    );

    let history = application
        .history()
        .unwrap_or_else(|error| panic!("load history: {error}"));
    let entry = history
        .entries
        .iter()
        .find(|entry| entry.input == "inline")
        .unwrap_or_else(|| panic!("inline selection was not recorded"));
    assert_ne!(entry.resolved_config_key, "__builtin__");
    assert!(!entry.resolved_config_key.contains("config.yaml"));
}

#[test]
fn existing_builtin_snapshot_keeps_saved_after_pr_step_ids() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let id = "20260921020002";
    let mut value = state_value(id, temp.path(), &builtin_snapshot_ref());
    value["current_step"] = json!("resolve-conflict");
    value["skipped_steps"] = json!(["wait-ci"]);
    write_state(&manager, id, &value);
    write_session_snapshot(
        &manager,
        "20260921020002",
        "steps:\n  work:\n    command: 'true'\nafter-pr:\n  resolve-conflict:\n    prompt: saved conflict prompt\n  wait-ci:\n    command: 'true'\n",
    );
    let snapshot_path = manager.sessions_dir().join(id).join("config.yaml");
    let before = fs::read(&snapshot_path).unwrap_or_else(|error| panic!("{error}"));
    let state = manager.load(id).unwrap_or_else(|error| panic!("{error}"));
    let config = manager
        .load_config(&state)
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(state.current_step.as_deref(), Some("resolve-conflict"));
    assert_eq!(state.skipped_steps, vec!["wait-ci"]);
    assert!(config.after_pr.contains_key("resolve-conflict"));
    assert!(config.after_pr.contains_key("wait-ci"));
    let compiled = cruise::workflow::compile(config)
        .unwrap_or_else(|error| panic!("compile saved snapshot: {error}"))
        .to_after_pr_compiled();
    let graph = cruise::graph::build_graph(&compiled, 1)
        .unwrap_or_else(|error| panic!("build saved after-pr graph: {error}"));
    assert!(graph.nodes.contains_key("resolve-conflict"));
    assert!(graph.nodes.contains_key("wait-ci"));
    manager
        .save(&state)
        .unwrap_or_else(|error| panic!("{error}"));
    let saved = read_state_json(&manager, id);
    assert_eq!(saved["current_step"], value["current_step"]);
    assert_eq!(saved["skipped_steps"], value["skipped_steps"]);
    assert_eq!(
        fs::read(snapshot_path).unwrap_or_else(|error| panic!("{error}")),
        before
    );
}

const LEGACY_INTERNAL_SNAPSHOT: &str = r"command: [cat]
steps:
  work:
    prompt: run `cruise internal tdd-ledger-snapshot` later
    quality_gates:
      - command: cruise internal tdd-ledger-snapshot
  fan:
    parallel:
      child:
        command: cruise internal sync-review-head
after-pr:
  sync:
    command: |-
      cruise internal clear-ci-followup || exit 1
      printf x | cruise internal capture-ci-followup
  push:
    command: cruise internal finish-conflict-commit && cruise internal push-after-sync
  user:
    command: echo mycruise internal x
";

fn snapshot_command(config: &WorkflowConfig, after_pr: bool, step: &str) -> String {
    let steps = if after_pr {
        &config.after_pr
    } else {
        &config.steps
    };
    steps[step]
        .command
        .as_ref()
        .unwrap_or_else(|| panic!("{step} has no command"))
        .as_slice()
        .join("\n")
}

#[test]
fn builtin_snapshot_from_before_cruise_bin_runs_internal_steps_with_the_running_binary() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let builtin = "20260921020010";
    let inline = "20260921020011";
    write_state(
        &manager,
        builtin,
        &state_value(builtin, temp.path(), &builtin_snapshot_ref()),
    );
    write_state(
        &manager,
        inline,
        &state_value(inline, temp.path(), &inline_snapshot_ref()),
    );
    write_session_snapshot(&manager, builtin, LEGACY_INTERNAL_SNAPSHOT);
    write_session_snapshot(&manager, inline, LEGACY_INTERNAL_SNAPSHOT);
    let load = |id: &str| {
        let state = manager.load(id).unwrap_or_else(|error| panic!("{error}"));
        manager
            .load_config(&state)
            .unwrap_or_else(|error| panic!("{error}"))
    };

    let config = load(builtin);
    let work = &config.steps["work"];
    assert_eq!(
        work.quality_gates
            .as_ref()
            .map(|gates| gates[0].command.as_str()),
        Some("{cruise.bin} internal tdd-ledger-snapshot")
    );
    assert_eq!(
        work.prompt.as_deref(),
        Some("run `cruise internal tdd-ledger-snapshot` later"),
        "prompts are not commands"
    );
    let child = &config.steps["fan"]
        .parallel
        .as_ref()
        .unwrap_or_else(|| panic!("fan has no children"))["child"];
    assert_eq!(
        child
            .command
            .as_ref()
            .map(|command| command.as_slice().join("\n")),
        Some("{cruise.bin} internal sync-review-head".to_owned())
    );
    assert_eq!(
        snapshot_command(&config, true, "sync"),
        "{cruise.bin} internal clear-ci-followup || exit 1\nprintf x | {cruise.bin} internal capture-ci-followup"
    );
    assert_eq!(
        snapshot_command(&config, true, "push"),
        "{cruise.bin} internal finish-conflict-commit && {cruise.bin} internal push-after-sync"
    );
    assert_eq!(
        snapshot_command(&config, true, "user"),
        "echo mycruise internal x"
    );

    // An inline snapshot holds user-authored commands, which keep using PATH.
    let config = load(inline);
    assert_eq!(
        snapshot_command(&config, true, "push"),
        "cruise internal finish-conflict-commit && cruise internal push-after-sync"
    );
}

#[test]
fn snapshot_reference_stays_self_contained_after_clone_removal_and_source_changes() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let id = "20260921020001";
    let clone_dir = temp.path().join("clone");
    fs::create_dir_all(clone_dir.join(".cruise"))
        .unwrap_or_else(|error| panic!("clone directory: {error}"));
    fs::write(
        clone_dir.join(".cruise/review.yaml"),
        "command: [source]\nsteps:\n  source:\n    prompt: \"source\"\n",
    )
    .unwrap_or_else(|error| panic!("source config: {error}"));
    let snapshot_yaml =
        "command: [snapshot]\nsteps:\n  preserved:\n    prompt: \"inlined prompt\"\n";
    write_state(&manager, id, &{
        let repo_ref = repo_snapshot_ref(".cruise/review.yaml");
        let mut value = state_value(id, &clone_dir, &repo_ref);
        value["repo"] = json!("owner/repository");
        value
    });
    write_session_snapshot(&manager, id, snapshot_yaml);

    let before_removal = manager
        .load_config(
            &manager
                .load(id)
                .unwrap_or_else(|error| panic!("load state: {error}")),
        )
        .unwrap_or_else(|error| panic!("load repo snapshot: {error}"));
    assert_eq!(before_removal.command, vec!["snapshot".to_string()]);
    fs::write(
        clone_dir.join(".cruise/review.yaml"),
        "command: [changed-source]\nsteps:\n  changed:\n    prompt: \"changed\"\n",
    )
    .unwrap_or_else(|error| panic!("change source config: {error}"));
    fs::remove_dir_all(&clone_dir).unwrap_or_else(|error| panic!("remove clone: {error}"));

    let after_removal = manager
        .load_config(
            &manager
                .load(id)
                .unwrap_or_else(|error| panic!("reload state: {error}")),
        )
        .unwrap_or_else(|error| panic!("reload repo snapshot: {error}"));
    assert_eq!(after_removal.command, vec!["snapshot".to_string()]);
    assert_eq!(
        after_removal.steps["preserved"].prompt.as_deref(),
        Some("inlined prompt")
    );
}

#[test]
fn missing_or_invalid_file_and_snapshot_references_never_fallback_to_local_config() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let base_dir = temp.path().join("repo");
    fs::create_dir_all(&base_dir).unwrap_or_else(|error| panic!("base dir: {error}"));
    fs::write(
        base_dir.join("cruise.yaml"),
        "command: [local-fallback]\nsteps:\n  local:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("fallback config: {error}"));

    let missing_file = temp.path().join("missing.yaml");
    let file_id = "20260921030001";
    write_state(
        &manager,
        file_id,
        &state_value(file_id, &base_dir, &file_ref(&missing_file)),
    );
    let file_error = load_config_error(&manager, file_id);
    assert!(file_error.contains(missing_file.to_string_lossy().as_ref()));
    assert!(!file_error.contains("local-fallback"));

    let invalid_file = temp.path().join("invalid.yaml");
    fs::write(&invalid_file, "command: [invalid")
        .unwrap_or_else(|error| panic!("invalid file: {error}"));
    let invalid_file_id = "20260921030002";
    write_state(
        &manager,
        invalid_file_id,
        &state_value(invalid_file_id, &base_dir, &file_ref(&invalid_file)),
    );
    let invalid_file_error = load_config_error(&manager, invalid_file_id);
    assert!(invalid_file_error.contains(invalid_file.to_string_lossy().as_ref()));
    assert!(!invalid_file_error.contains("local-fallback"));

    for (index, config_ref) in [
        builtin_snapshot_ref(),
        repo_snapshot_ref(".cruise/review.yaml"),
        inline_snapshot_ref(),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("2026092103{index:04}");
        write_state(&manager, &id, &state_value(&id, &base_dir, &config_ref));
        let error = load_config_error(&manager, &id);
        assert!(
            error.contains("config.yaml"),
            "snapshot path missing from error: {error}"
        );
        assert!(!error.contains("local-fallback"));
    }
}

#[test]
fn file_reference_reads_updated_yaml_on_the_next_load() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let id = "20260921040001";
    let config_path = temp.path().join("live.yaml");
    fs::write(
        &config_path,
        "command: [first]\nsteps:\n  first:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("initial live config: {error}"));
    write_state(
        &manager,
        id,
        &state_value(id, temp.path(), &file_ref(&config_path)),
    );

    let first = manager
        .load_config(
            &manager
                .load(id)
                .unwrap_or_else(|error| panic!("load state: {error}")),
        )
        .unwrap_or_else(|error| panic!("load first live config: {error}"));
    assert_eq!(first.command, vec!["first".to_string()]);

    fs::write(
        &config_path,
        "command: [second]\nsteps:\n  second:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("updated live config: {error}"));
    let second = manager
        .load_config(
            &manager
                .load(id)
                .unwrap_or_else(|error| panic!("reload state: {error}")),
        )
        .unwrap_or_else(|error| panic!("load updated live config: {error}"));
    assert_eq!(second.command, vec!["second".to_string()]);
}

#[test]
fn application_graph_entry_point_and_manager_load_the_same_file_reference() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let application = CruiseApplication::new(manager.clone());
    let id = "20260921050001";
    let config_path = temp.path().join("graph.yaml");
    fs::write(
        &config_path,
        "command: [echo]\nsteps:\n  shared:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("graph config: {error}"));
    write_state(
        &manager,
        id,
        &state_value(id, temp.path(), &file_ref(&config_path)),
    );

    let direct = manager
        .load_config(
            &manager
                .load(id)
                .unwrap_or_else(|error| panic!("load state: {error}")),
        )
        .unwrap_or_else(|error| panic!("direct config load: {error}"));
    assert!(direct.steps.contains_key("shared"));

    let graph = application
        .session_dag(id)
        .unwrap_or_else(|error| panic!("application graph load: {error}"))
        .unwrap_or_else(|| panic!("application returned no graph"));
    assert!(graph.nodes.contains_key("shared"));
}

#[test]
fn editing_without_a_config_selection_preserves_snapshot_and_reports_no_config_change() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let _xdg_state = EnvGuard::set("XDG_STATE_HOME", temp.path().join("xdg-state").as_os_str());
    let manager = SessionManager::new(temp.path().join("data"));
    let id = "20260921060001";
    let base_dir = temp.path().join("removed-clone");
    let snapshot = "command: [repo-snapshot]\nsteps:\n  shared:\n    command: \"true\"\n";
    let repo_ref = repo_snapshot_ref(".cruise/review.yaml");
    let state = state_value(id, &base_dir, &repo_ref);
    write_state(&manager, id, &state);
    write_session_snapshot(&manager, id, snapshot);
    let before_snapshot = fs::read(manager.sessions_dir().join(id).join("config.yaml"))
        .unwrap_or_else(|error| panic!("read initial snapshot: {error}"));

    let (updated, config_changed) = update_session_settings(
        &manager,
        id,
        SessionSettingsUpdate {
            config_path: None,
            skipped_steps: vec!["shared".to_string()],
            current_step_update: CurrentStepUpdate::Unchanged,
            flags: None,
        },
    )
    .unwrap_or_else(|error| panic!("preserving snapshot during edit: {error}"));

    assert!(!config_changed);
    assert_eq!(
        serde_json::to_value(&updated).unwrap_or_else(|error| panic!("serialize state: {error}"))["config"],
        state["config"]
    );
    let after_snapshot = fs::read(manager.sessions_dir().join(id).join("config.yaml"))
        .unwrap_or_else(|error| panic!("read preserved snapshot: {error}"));
    assert_eq!(after_snapshot, before_snapshot);
}

#[test]
fn explicit_empty_config_selection_reselects_auto_file_instead_of_creating_a_builtin_snapshot() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let _xdg_config = EnvGuard::set("XDG_CONFIG_HOME", temp.path().join("config").as_os_str());
    let _xdg_state = EnvGuard::set("XDG_STATE_HOME", temp.path().join("xdg-state").as_os_str());
    let manager = SessionManager::new(temp.path().join("data"));
    let id = "20260921070001";
    let base_dir = temp.path().join("repo");
    let auto_path = base_dir.join("cruise.yaml");
    fs::create_dir_all(&base_dir).unwrap_or_else(|error| panic!("base dir: {error}"));
    fs::write(
        &auto_path,
        "command: [auto]\nsteps:\n  auto:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("auto config: {error}"));
    write_state(
        &manager,
        id,
        &state_value(id, &base_dir, &builtin_snapshot_ref()),
    );
    write_session_snapshot(
        &manager,
        id,
        "command: [old-builtin]\nsteps:\n  old:\n    command: \"true\"\n",
    );

    let (_, config_changed) = update_session_settings(
        &manager,
        id,
        SessionSettingsUpdate {
            config_path: Some(String::new()),
            skipped_steps: vec![],
            current_step_update: CurrentStepUpdate::Unchanged,
            flags: None,
        },
    )
    .unwrap_or_else(|error| panic!("explicit Auto selection: {error}"));

    assert!(config_changed);
    assert_file_reference(&manager, id, &auto_path);
}

#[test]
fn failed_session_rejects_a_config_reference_switch() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let id = "20260921080001";
    let original = temp.path().join("original.yaml");
    let replacement = temp.path().join("replacement.yaml");
    for (path, command) in [(&original, "original"), (&replacement, "replacement")] {
        fs::write(
            path,
            format!("command: [{command}]\nsteps:\n  s:\n    command: \\\"true\\\"\n"),
        )
        .unwrap_or_else(|error| panic!("write config {}: {error}", path.display()));
    }
    write_state(
        &manager,
        id,
        &state_value_with_phase(
            id,
            temp.path(),
            &json!({"Failed": "workflow failed"}),
            &file_ref(&original),
        ),
    );

    let error = update_session_settings(
        &manager,
        id,
        SessionSettingsUpdate {
            config_path: Some(replacement.to_string_lossy().into_owned()),
            skipped_steps: vec![],
            current_step_update: CurrentStepUpdate::Unchanged,
            flags: None,
        },
    )
    .map_or_else(
        |error| error.to_string(),
        |value| panic!("accepted config switch: {value:?}"),
    );
    assert!(
        error.contains("Cannot change config"),
        "unexpected phase error: {error}"
    );
}

#[test]
fn conversation_keys_reuse_stable_identity_and_change_for_content_or_backend() {
    let command_config =
        WorkflowConfig::from_yaml("command: [echo]\nsteps:\n  shared:\n    command: \"true\"\n")
            .unwrap_or_else(|error| panic!("command config: {error}"));
    let changed_config =
        WorkflowConfig::from_yaml("command: [printf]\nsteps:\n  shared:\n    command: \"true\"\n")
            .unwrap_or_else(|error| panic!("changed config: {error}"));
    let sdk_config =
        WorkflowConfig::from_yaml("sdk: jcode\nsteps:\n  shared:\n    prompt: \"use sdk\"\n")
            .unwrap_or_else(|error| panic!("sdk config: {error}"));

    let stable_identity = "owner/repository::.cruise/review.yaml";
    let same_identity = plan_conversation_key(&command_config, stable_identity);
    assert_eq!(
        same_identity,
        plan_conversation_key(&command_config, stable_identity),
        "the same resolved reference must reuse its conversation key"
    );
    assert_ne!(
        same_identity,
        plan_conversation_key(&changed_config, stable_identity),
        "effective config content changes must invalidate the conversation"
    );
    assert_ne!(
        same_identity,
        plan_conversation_key(&sdk_config, stable_identity),
        "backend changes must invalidate the conversation"
    );
}

#[test]
fn cli_json_lists_a_new_state_and_derives_config_fields_without_reading_legacy_state_fields() {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let data_home = temp.path().join("xdg-data");
    let config_path = temp.path().join("cli.yaml");
    let id = "20260921090001";
    fs::write(
        &config_path,
        "command: [cli]\nsteps:\n  cli:\n    command: \"true\"\n",
    )
    .unwrap_or_else(|error| panic!("cli config: {error}"));
    let manager = SessionManager::new(data_home.join("cruise"));
    write_state(
        &manager,
        id,
        &state_value(id, temp.path(), &file_ref(&config_path)),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_cruise"))
        .args(["list", "--json"])
        .env("CRUISE_UI_LANGUAGE", "en")
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CONFIG_HOME", temp.path().join("xdg-config"))
        .env("XDG_STATE_HOME", temp.path().join("xdg-state"))
        .output()
        .unwrap_or_else(|error| panic!("run cruise list: {error}"));
    assert!(
        output.status.success(),
        "list command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "parse list JSON: {error}; stdout: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    });
    let sessions = json
        .as_array()
        .unwrap_or_else(|| panic!("list JSON must be an array: {json}"));
    assert_eq!(sessions.len(), 1);
    let listed = &sessions[0];
    assert_eq!(listed["id"], id);
    assert_eq!(
        listed["config_path"],
        config_path.to_string_lossy().as_ref()
    );
    assert!(
        listed["config_source"]
            .as_str()
            .is_some_and(|label| label.contains(config_path.to_string_lossy().as_ref()))
    );
}

#[test]
fn file_reference_reloader_reloads_when_only_user_defaults_change() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let user_config = temp.path().join("user-config");
    let _xdg_config = EnvGuard::set("XDG_CONFIG_HOME", user_config.as_os_str());
    let user_defaults_dir = user_config.join("cruise");
    fs::create_dir_all(&user_defaults_dir)
        .unwrap_or_else(|error| panic!("create user defaults directory: {error}"));
    let user_defaults = user_defaults_dir.join("default.yaml");
    fs::write(&user_defaults, "env:\n  RELOAD_SOURCE: user-before\n")
        .unwrap_or_else(|error| panic!("write user defaults: {error}"));

    let project = temp.path().join("project");
    fs::create_dir_all(&project).unwrap_or_else(|error| panic!("create project: {error}"));
    let workflow = project.join("workflow.yaml");
    fs::write(
        &workflow,
        "command: [echo]\nsteps:\n  first:\n    command: 'true'\n",
    )
    .unwrap_or_else(|error| panic!("write workflow: {error}"));
    let reloader = config_reloader_for_reference(
        &SessionConfigRef::File { path: workflow },
        Some(project),
        3,
        None,
    )
    .unwrap_or_else(|| panic!("expected a File-reference reloader"));
    assert!(
        reloader()
            .unwrap_or_else(|error| panic!("check initial config: {error}"))
            .is_none()
    );

    fs::write(&user_defaults, "env:\n  RELOAD_SOURCE: user-after-longer\n")
        .unwrap_or_else(|error| panic!("update user defaults: {error}"));
    let updated = reloader()
        .unwrap_or_else(|error| panic!("reload user defaults: {error}"))
        .unwrap_or_else(|| panic!("user-defaults change did not reload the workflow"));
    assert_eq!(
        updated
            .compiled
            .env
            .get("RELOAD_SOURCE")
            .map(String::as_str),
        Some("user-after-longer")
    );
}

#[test]
fn file_reference_reloader_reloads_when_only_project_defaults_change() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let user_config = temp.path().join("user-config");
    let _xdg_config = EnvGuard::set("XDG_CONFIG_HOME", user_config.as_os_str());

    let project = temp.path().join("project");
    let project_defaults_dir = project.join(".cruise");
    fs::create_dir_all(&project_defaults_dir)
        .unwrap_or_else(|error| panic!("create project defaults directory: {error}"));
    let project_defaults = project_defaults_dir.join("default.yaml");
    fs::write(&project_defaults, "env:\n  RELOAD_SOURCE: project-before\n")
        .unwrap_or_else(|error| panic!("write project defaults: {error}"));
    let workflow = project.join("workflow.yaml");
    fs::write(
        &workflow,
        "command: [echo]\nsteps:\n  first:\n    command: 'true'\n",
    )
    .unwrap_or_else(|error| panic!("write workflow: {error}"));
    let reloader = config_reloader_for_reference(
        &SessionConfigRef::File { path: workflow },
        Some(project),
        3,
        None,
    )
    .unwrap_or_else(|| panic!("expected a File-reference reloader"));
    assert!(
        reloader()
            .unwrap_or_else(|error| panic!("check initial config: {error}"))
            .is_none()
    );

    fs::write(
        &project_defaults,
        "env:\n  RELOAD_SOURCE: project-after-longer\n",
    )
    .unwrap_or_else(|error| panic!("update project defaults: {error}"));
    let updated = reloader()
        .unwrap_or_else(|error| panic!("reload project defaults: {error}"))
        .unwrap_or_else(|| panic!("project-defaults change did not reload the workflow"));
    assert_eq!(
        updated
            .compiled
            .env
            .get("RELOAD_SOURCE")
            .map(String::as_str),
        Some("project-after-longer")
    );
}

fn jcode_config_value() -> Value {
    json!({
        "sdk": "jcode",
        "model": [
            "openai/gpt-6.1-sol:medium",
            "claude/claude-sonnet-5-5:medium",
            "openrouter/z-ai/glm-5.3-flash:high"
        ],
        "plan_model": [
            "shared-model:medium",
            "shared-model:high",
            "shared-model:medium"
        ],
        "steps": {"shared": {"prompt": "preserve model candidates"}}
    })
}

#[test]
fn jcode_session_snapshots_round_trip_plain_candidate_shapes_and_order() {
    assert_candidate_snapshots_round_trip(&jcode_config_value());
}

#[test]
fn mixed_backend_candidate_snapshots_round_trip_command_argv_sdk_and_windows() {
    assert_candidate_snapshots_round_trip(&json!({
        "model": [
            {"command": ["llm-cli", "--model", "{model}", ""], "model": "external/model:high", "disabled_during": ["mon-fri 01:00-04:00 UTC"]},
            {"sdk": "jcode", "model": "openai/gpt-6.1-sol:medium", "disabled_during": ["sat,sun 00:00-24:00"]},
            "claude/claude-sonnet-5-5:medium"
        ],
        "plan_model": [
            {"command": ["planner-cli"], "model": "planner-model"},
            "planner-plain"
        ],
        "interactive_planning": false,
        "steps": {"shared": {"prompt": "preserve mixed candidates"}}
    }));
}

fn assert_candidate_snapshots_round_trip(expected: &Value) {
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let manager = SessionManager::new(temp.path().join("data"));
    let config = WorkflowConfig::from_yaml(&expected.to_string())
        .unwrap_or_else(|error| panic!("parse Jcode snapshot config: {error}"));
    let yaml = cruise::session_config::serialize_resolved_config(&config)
        .unwrap_or_else(|error| panic!("serialize Jcode snapshot: {error}"));

    for (index, reference) in [
        inline_snapshot_ref(),
        builtin_snapshot_ref(),
        repo_snapshot_ref(".cruise/review.yaml"),
    ]
    .into_iter()
    .enumerate()
    {
        let id = format!("2026102301{index:04}");
        write_state(&manager, &id, &state_value(&id, temp.path(), &reference));
        let snapshot = cruise::session_config::snapshot_path(&manager.sessions_dir(), &id);
        cruise::session_config::write_snapshot_atomically(&snapshot, yaml.as_bytes())
            .unwrap_or_else(|error| panic!("write Jcode snapshot: {error}"));
        let state = manager
            .load(&id)
            .unwrap_or_else(|error| panic!("load state: {error}"));
        let loaded = manager
            .load_config(&state)
            .unwrap_or_else(|error| panic!("load Jcode snapshot: {error}"));
        let actual = serde_json::to_value(&loaded)
            .unwrap_or_else(|error| panic!("serialize loaded snapshot: {error}"));
        for field in ["model", "plan_model"] {
            assert_eq!(
                actual[field], expected[field],
                "{field} lost candidates for {reference}"
            );
        }
        let saved_again = cruise::session_config::serialize_resolved_config(&loaded)
            .unwrap_or_else(|error| panic!("reserialize snapshot: {error}"));
        let reparsed: Value = serde_yaml::from_str(&saved_again)
            .unwrap_or_else(|error| panic!("parse reserialized snapshot: {error}"));
        for field in ["model", "plan_model"] {
            assert_eq!(
                reparsed[field], expected[field],
                "reserialized {field} lost candidate forms"
            );
        }
    }
}

#[test]
fn jcode_live_reload_preserves_updated_compiled_candidate_lists() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let _model = EnvGuard::remove("CRUISE_MODEL");
    let _plan_model = EnvGuard::remove("CRUISE_PLAN_MODEL");
    let _sdk = EnvGuard::remove("CRUISE_SDK");
    let _xdg_config = EnvGuard::set(
        "XDG_CONFIG_HOME",
        temp.path().join("user-config").as_os_str(),
    );
    let workflow = temp.path().join("workflow.yaml");
    let mut expected = jcode_config_value();
    fs::write(&workflow, expected.to_string())
        .unwrap_or_else(|error| panic!("write workflow: {error}"));
    let reloader = config_reloader_for_reference(
        &SessionConfigRef::File {
            path: workflow.clone(),
        },
        Some(temp.path().to_path_buf()),
        3,
        None,
    )
    .unwrap_or_else(|| panic!("expected live reloader"));
    assert!(
        reloader()
            .unwrap_or_else(|error| panic!("check initial live config: {error}"))
            .is_none()
    );
    for revision in 1..=2 {
        if revision == 1 {
            expected["model"][1] = json!("claude/claude-sonnet-5-5:low");
            expected["plan_model"][0] = json!("shared-model:low");
        } else {
            for field in ["model", "plan_model"] {
                expected[field]
                    .as_array_mut()
                    .unwrap_or_else(|| panic!("{field} fixture must be an array"))
                    .swap(0, 1);
            }
        }
        // Different lengths make detection deterministic even on coarse timestamp filesystems.
        fs::write(
            &workflow,
            format!("{}\n# revision {}\n", expected, "x".repeat(revision)),
        )
        .unwrap_or_else(|error| panic!("update live workflow: {error}"));
        let updated = reloader()
            .unwrap_or_else(|error| panic!("reload Jcode workflow: {error}"))
            .unwrap_or_else(|| panic!("candidate change did not trigger reload"));
        assert_eq!(
            serde_json::to_value(&updated.compiled.model)
                .unwrap_or_else(|error| panic!("serialize compiled model: {error}")),
            expected["model"]
        );
        assert_eq!(
            serde_json::to_value(&updated.compiled.plan_model)
                .unwrap_or_else(|error| panic!("serialize compiled plan_model: {error}")),
            expected["plan_model"]
        );
        assert!(
            reloader()
                .unwrap_or_else(|error| panic!("check unchanged live config: {error}"))
                .is_none(),
            "unchanged config must not reload twice"
        );
    }
}

#[test]
fn jcode_defaults_reload_propagates_complete_compiled_candidate_lists() {
    let _env_lock = ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = TempDir::new().unwrap_or_else(|error| panic!("tempdir: {error}"));
    let _model = EnvGuard::remove("CRUISE_MODEL");
    let _plan_model = EnvGuard::remove("CRUISE_PLAN_MODEL");
    let _sdk = EnvGuard::remove("CRUISE_SDK");
    let _xdg_config = EnvGuard::set(
        "XDG_CONFIG_HOME",
        temp.path().join("user-config").as_os_str(),
    );
    let defaults_dir = temp.path().join(".cruise");
    fs::create_dir_all(&defaults_dir)
        .unwrap_or_else(|error| panic!("create defaults directory: {error}"));
    let defaults_path = defaults_dir.join("default.yaml");
    fs::write(
        &defaults_path,
        "sdk: jcode\nmodel: before\nplan_model: before-plan\n",
    )
    .unwrap_or_else(|error| panic!("write initial defaults: {error}"));
    let workflow = temp.path().join("workflow.yaml");
    fs::write(
        &workflow,
        "steps:\n  shared:\n    prompt: preserve defaults\n",
    )
    .unwrap_or_else(|error| panic!("write defaults workflow: {error}"));
    let reloader = config_reloader_for_reference(
        &SessionConfigRef::File { path: workflow },
        Some(temp.path().to_path_buf()),
        3,
        None,
    )
    .unwrap_or_else(|| panic!("expected live reloader"));
    assert!(
        reloader()
            .unwrap_or_else(|error| panic!("check initial defaults config: {error}"))
            .is_none()
    );
    let mut expected = jcode_config_value();
    expected
        .as_object_mut()
        .unwrap_or_else(|| panic!("defaults fixture must be an object"))
        .remove("steps");
    fs::write(&defaults_path, expected.to_string())
        .unwrap_or_else(|error| panic!("write Jcode defaults: {error}"));
    let updated = reloader()
        .unwrap_or_else(|error| panic!("reload Jcode defaults: {error}"))
        .unwrap_or_else(|| panic!("defaults candidate change did not reload"));
    assert_eq!(
        serde_json::to_value(&updated.compiled.model)
            .unwrap_or_else(|error| panic!("serialize defaults compiled model: {error}")),
        expected["model"]
    );
    assert_eq!(
        serde_json::to_value(&updated.compiled.plan_model)
            .unwrap_or_else(|error| panic!("serialize defaults compiled plan_model: {error}")),
        expected["plan_model"]
    );
}
