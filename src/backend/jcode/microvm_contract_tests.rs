//! These fixtures call the backend directly. The hidden admission command
//! rejects before starting the SDK or worker.

use super::*;
use crate::microvm::host_release::HostRelease;
use crate::tool_policy::{RuleSource, ShellRule};
use serde::Deserialize;
use std::io::Write as _;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

const CHILD: &str = "backend::jcode::microvm_contract_tests::launch_fixture_child";
const SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/microvm_isolation/probe.py"
);
const GUEST_SCRIPT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/microvm_isolation/guest_contract.py"
);

pub(super) fn observe_launch(options: &LaunchOptions) {
    let Some(log) = std::env::var_os("MICROVM_TEST_LAUNCH_LOG") else {
        return;
    };
    let cwd = options
        .working_dir
        .as_ref()
        .unwrap_or_else(|| panic!("missing fixture cwd"));
    let entries = fs::read_dir(cwd)
        .and_then(|entries| {
            entries
                .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                .collect::<std::io::Result<Vec<_>>>()
        })
        .unwrap_or_else(|error| panic!("read fixture launch cwd: {error}"));
    let hooks: HashMap<_, _> = options
        .env
        .iter()
        .filter(|(key, _)| key.to_string_lossy().starts_with("JCODE_HOOK_"))
        .map(|(key, value)| (key.to_string_lossy(), value.is_empty()))
        .collect();
    let contains = |key: &str| {
        options.env.contains_key(std::ffi::OsStr::new(key)) || std::env::var_os(key).is_some()
    };
    let external_auth =
        std::env::var_os("MICROVM_TEST_EXTERNAL_AUTH").map(|_| observe_external_auth(options, cwd));
    let oauth_stores = options.jcode_home.as_ref().map(|home| {
        ["auth.json", "openai-auth.json", "gemini_oauth.json"]
            .into_iter()
            .filter(|name| match fs::symlink_metadata(home.join(name)) {
                Ok(_) => true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => panic!("inspect fixture OAuth store {name}: {error}"),
            })
            .collect::<Vec<_>>()
    });
    let record = serde_json::json!({
        "binary": options.binary,
        "cwd": cwd,
        "entries": entries,
        "home": options.jcode_home,
        "git_initialized": cwd.join(".git/HEAD").is_file(),
        "hooks": hooks,
        "workflow": contains("FIXTURE_WORKFLOW_MARKER"),
        "mode": contains("CRUISE_MICROVM_EXPERIMENTAL"),
        "external_auth": external_auth,
        "oauth_stores": oauth_stores,
    });
    let mut log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .unwrap_or_else(|error| panic!("open fixture launch log: {error}"));
    writeln!(log, "{record}").unwrap_or_else(|error| panic!("record fixture launch: {error}"));
    if let Some(source) = std::env::var_os("MICROVM_TEST_REPLACE_SOURCE") {
        let replacement = std::env::var_os("MICROVM_TEST_REPLACEMENT")
            .unwrap_or_else(|| panic!("missing fixture replacement file"));
        // Overwrite the fixture-owned source inode to catch both pathname
        // reuse and staging via links before the SDK opens the executable.
        fs::copy(replacement, source)
            .unwrap_or_else(|error| panic!("replace staged fixture source: {error}"));
    }
}

fn observe_external_auth(options: &LaunchOptions, cwd: &Path) -> serde_json::Value {
    let binary = options
        .binary
        .as_ref()
        .unwrap_or_else(|| panic!("missing pinned fixture binary"));
    let home = options
        .jcode_home
        .as_ref()
        .unwrap_or_else(|| panic!("missing private fixture home"));
    let hosts = home.join("external/.config/github-copilot/hosts.json");
    let apps = home.join("external/.config/github-copilot/apps.json");
    assert!(
        apps.is_file() && !apps.is_symlink(),
        "untrusted fixture credential was not materialized"
    );
    let expected = if hosts.is_file() {
        let hosts = fs::canonicalize(hosts)
            .unwrap_or_else(|error| panic!("resolve private Copilot file: {error}"));
        format!("copilot_hosts_json|{}", hosts.display()).to_ascii_lowercase()
    } else {
        String::new()
    };
    let output = Command::new(binary)
        .args(["--no-update", "--no-selfdev", "auth", "status", "--json"])
        .current_dir(cwd)
        .envs(&options.env)
        .env(JCODE_HOME_ENV, home)
        .output()
        .unwrap_or_else(|error| panic!("read pinned auth status: {error}"));
    assert!(
        output.status.success(),
        "pinned auth status failed: {}",
        output.status
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|error| panic!("parse pinned auth status: {error}"));
    let copilot = report["providers"]
        .as_array()
        .and_then(|providers| {
            providers
                .iter()
                .find(|provider| provider["id"] == "copilot")
        })
        .unwrap_or_else(|| panic!("pinned auth status omitted Copilot"));
    serde_json::json!({
        "exact_trust": options.env.get(std::ffi::OsStr::new("JCODE_TRUSTED_EXTERNAL_AUTH_SOURCES"))
            .is_some_and(|value| value == std::ffi::OsStr::new(&expected)),
        "copilot_status": copilot["status"],
    })
}

#[derive(Deserialize)]
struct Fixture {
    binary: PathBuf,
    cwd: PathBuf,
    prompt: String,
    worker: String,
    guest_workdir: String,
    base_commit: String,
    branch: String,
    env: HashMap<String, String>,
    mcp_servers: crate::config::McpServers,
    #[serde(default)]
    permission: crate::config::PermissionMode,
    #[serde(default)]
    shell_rule: bool,
    #[serde(default)]
    without_tools: bool,
    keep_session_home: bool,
    resume: Option<String>,
}

#[test]
#[ignore = "child of the explicit MicroVM backend fixture"]
fn launch_fixture_child() {
    let manifest = std::env::var_os("MICROVM_TEST_MANIFEST")
        .unwrap_or_else(|| panic!("missing fixture manifest path"));
    let json = fs::read(manifest).unwrap_or_else(|error| panic!("read fixture manifest: {error}"));
    let fixture: Fixture = serde_json::from_slice(&json)
        .unwrap_or_else(|error| panic!("parse fixture manifest: {error}"));
    let custom = CruiseTool::new(
        "cruise_fixture",
        "Deterministic tool registered by Cruise",
        serde_json::json!({"type": "object", "properties": {}}),
        Arc::new(|_| Ok("MICROVM_CRUISE_TOOL_OK".into())),
    );
    let config = JcodeRunnerConfig {
        cwd: Some(fixture.cwd),
        provider: Some("microvm-local".into()),
        model: Some("microvm-fixture".into()),
        permission: fixture.permission,
        env: fixture.env,
        mcp_servers: fixture.mcp_servers,
        keep_session_home: fixture.keep_session_home,
        resume_session_id: fixture.resume,
        tools: vec![custom],
        tool_policy: crate::tool_policy::ToolPolicy {
            shell_rules: if fixture.shell_rule {
                vec![ShellRule {
                    prefix: "fixture_disallowed_shell_command".into(),
                    source: RuleSource::DisallowedTools,
                }]
            } else {
                Vec::new()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let guest = if fixture.without_tools {
        microvm::Guest::without_tools(HostRelease::pinned(fixture.binary))
    } else {
        microvm::Guest {
            release: HostRelease::pinned(fixture.binary),
            worker_command: fixture.worker,
            workdir: fixture.guest_workdir,
            base: Some(microvm::Base {
                commit: fixture.base_commit,
                branch: fixture.branch,
            }),
            end: None,
        }
    };
    let events = match stream_attempt(config, fixture.prompt, LaunchMode::MicroVm(guest)) {
        Ok(events) => events,
        Err(
            crate::executor::PromptAttemptError::Safe(error)
            | crate::executor::PromptAttemptError::Stop(error),
        ) => {
            println!("FIXTURE_ERROR {error}");
            return;
        }
    };
    loop {
        match events
            .recv_timeout(Duration::from_secs(90))
            .unwrap_or_else(|error| panic!("receive fixture event: {error}"))
        {
            StreamChunk::SessionReady { ready, .. } => ready
                .send(true)
                .unwrap_or_else(|error| panic!("acknowledge fixture session: {error}")),
            StreamChunk::Session(id) => println!("FIXTURE_SESSION {id}"),
            StreamChunk::Delta(text) => print!("{text}"),
            StreamChunk::Done(text) => {
                println!("\nFIXTURE_DONE {text}");
                return;
            }
            StreamChunk::Error(error) | StreamChunk::Unstarted(error) => {
                println!("FIXTURE_ERROR {error}");
                return;
            }
            _ => {}
        }
    }
}

fn verify(case: &str) {
    let binary = std::env::current_exe().unwrap_or_else(|error| panic!("fixture binary: {error}"));
    let status = Command::new("python3")
        .args(["-EB", SCRIPT, case])
        .arg(binary)
        .arg(CHILD)
        .status()
        .unwrap_or_else(|error| panic!("start the MicroVM backend fixture: {error}"));
    assert!(status.success(), "MicroVM {case} contract failed: {status}");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_extensions_are_inert_through_a_symlink() {
    verify("microvm-extensions");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_isolates_session_cwds_and_reuses_them_on_resume() {
    verify("microvm-resume");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_only_explicit_base_blob_reaches_user_prompt() {
    verify("microvm-base-agents");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_ignores_base_agents_symlinks() {
    verify("microvm-symlink-agents");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_bounds_agents_blob_bytes() {
    verify("microvm-oversize-agents");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_process_hooks_are_inert() {
    verify("microvm-process-env");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_workflow_env_cannot_change_runtime_selection_or_tools() {
    verify("microvm-workflow-env");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_rejects_workflow_mcp_before_launch() {
    verify("microvm-workflow-mcp");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_rejects_shell_rules_before_launch() {
    verify("microvm-shell-rule");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_rejects_relative_host_binary_before_launch() {
    verify("microvm-relative-host");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_rejects_unpinned_host_artifacts_before_launch() {
    verify("microvm-host-pin");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_rejects_invalid_source_toml_before_launch() {
    verify("microvm-invalid-source-toml");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_routes_tools_without_host_credentials_or_workflow_env() {
    verify("microvm-routing");
    verify("microvm-configured-routing");
    verify("microvm-dotfile-routing");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_rejects_explicit_forbidden_tool_requests() {
    verify("microvm-forbidden-tools");
}

/// The mode that writes a pull request's text from guest-made content.
#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_without_tools_offers_and_runs_only_the_requests_own_tool() {
    verify("microvm-without-tools");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_enforces_permission_denials_directly_and_in_batch() {
    verify("microvm-permissions");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_recognizes_only_explicitly_trusted_external_copies() {
    verify("microvm-external-trust");
}

/// Compares the SDK's tool events with the bridge's records by `tool_call_id`.
/// This detects a bypass after the tool ran, it does not prevent one.
#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_fails_a_step_whose_routed_tool_has_no_bridge_record() {
    verify("microvm-unrecorded-tool");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_fails_a_step_whose_bash_ran_in_the_background() {
    verify("microvm-background-bash");
}

#[test]
#[ignore = "requires pinned jcode; run scripts/check_microvm_isolation.sh"]
fn microvm_worker_start_failure_has_no_host_effect() {
    verify("microvm-worker-failure");
}

/// The launches above use a recording worker. This one runs the tools in a
/// Docker guest behind the real bridge and resumes the session in a second one.
#[test]
#[ignore = "requires Docker and pinned jcode; run scripts/check_microvm_isolation.sh"]
fn docker_launch_runs_and_resumes_a_step_in_the_guest() {
    let binary = std::env::current_exe().unwrap_or_else(|error| panic!("fixture binary: {error}"));
    let mut command = Command::new("python3");
    command
        .args(["-EB", GUEST_SCRIPT, "--launch-test"])
        .arg(binary)
        .arg(CHILD);
    for (option, name) in [
        ("--host", "MICROVM_JCODE_HOST"),
        ("--guest", "MICROVM_JCODE_GUEST"),
        ("--runtime", "MICROVM_CRUISE_RUNTIME"),
        ("--guest-runtime", "CRUISE_MICROVM_GUEST_RUNTIME"),
        ("--image", "MICROVM_GUEST_IMAGE"),
        ("--platform", "MICROVM_GUEST_PLATFORM"),
    ] {
        let value = std::env::var_os(name).unwrap_or_else(|| {
            panic!("BLOCKED: {name} is not set; run scripts/check_microvm_isolation.sh")
        });
        command.arg(option).arg(value);
    }
    let status = command
        .status()
        .unwrap_or_else(|error| panic!("start the Docker launch fixture: {error}"));
    assert!(
        status.success(),
        "MicroVM Docker launch contract failed: {status}"
    );
}
