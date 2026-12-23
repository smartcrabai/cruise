#![cfg(unix)]

//! CLI-to-ACP contracts for `sdk: devin`. The only `devin` on PATH is a stub
//! that re-executes this test binary as a scripted ACP agent; the Cruise tool
//! bridge it connects to is the real `cruise internal acp-tools` process.
use std::fs::{self, File};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cruise::test_support::fake_acp::{self, LOG_ENV, SCENARIO_ENV};
use cruise::test_support::init_git_repo;
use serde_json::{Value, json};
use tempfile::TempDir;

struct Fixture {
    root: TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("cda-")
            .tempdir()
            .unwrap_or_else(|error| panic!("{error}"));
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo).unwrap_or_else(|error| panic!("{error}"));
        init_git_repo(&repo);
        let bin = root.path().join("bin");
        fs::create_dir_all(&bin).unwrap_or_else(|error| panic!("{error}"));
        let _stub = fake_acp::write_devin_stub(
            &bin,
            &std::env::current_exe().unwrap_or_else(|error| panic!("{error}")),
            "fake_devin_agent",
        );
        // Catch unexpected PATH invocations, including auth/device commands.
        cruise::test_support::write_executable_script(
            &bin.join("jcode"),
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"${0%/*}/../jcode-calls\"\nexit 99\n",
        );
        Self { root, repo }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn run(&self, workflow: &str, scenario: &Value) -> (bool, String) {
        self.run_with_retries(workflow, scenario, "0")
    }

    fn run_with_retries(&self, workflow: &str, scenario: &Value, retries: &str) -> (bool, String) {
        fs::write(self.repo.join("workflow.yaml"), workflow)
            .unwrap_or_else(|error| panic!("{error}"));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cruise"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if ["CRUISE_", "JCODE_", "DEVIN_", "WINDSURF_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                cmd.env_remove(key);
            }
        }
        let mut paths = vec![self.path("bin")];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let stdout = File::create(self.path("stdout")).unwrap_or_else(|error| panic!("{error}"));
        let stderr = File::create(self.path("stderr")).unwrap_or_else(|error| panic!("{error}"));
        let mut child = cmd
            .current_dir(&self.repo)
            .env(
                "PATH",
                std::env::join_paths(paths).unwrap_or_else(|error| panic!("{error}")),
            )
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("CRUISE_JCODE_CLI_PATH", self.path("missing-jcode"))
            .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
            .env("CRUISE_UI_LANGUAGE", "en")
            .env("GIT_CONFIG_COUNT", "0")
            .env(SCENARIO_ENV, scenario.to_string())
            .env(LOG_ENV, self.path("frames"))
            .args([
                "exec",
                "--rate-limit-retries",
                retries,
                "--config",
                "workflow.yaml",
                "DEVIN_REQUEST",
            ])
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr)
            .spawn()
            .unwrap_or_else(|error| panic!("{error}"));
        let deadline = Instant::now() + Duration::from_secs(60);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap_or_else(|error| panic!("{error}")) {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "CLI timed out: {}",
                    fs::read_to_string(self.path("stderr")).unwrap_or_default()
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let output = format!(
            "{}{}",
            fs::read_to_string(self.path("stdout")).unwrap_or_default(),
            fs::read_to_string(self.path("stderr")).unwrap_or_default()
        );
        (status.success(), output)
    }

    fn frames(&self) -> Vec<Value> {
        fake_acp::frames(&self.path("frames"))
    }

    fn prompt_count(&self) -> usize {
        self.frames()
            .iter()
            .filter(|frame| frame["method"] == "session/prompt")
            .count()
    }
}

#[test]
fn observed_effect_free_refusal_switches_to_command_after_devin_exits() {
    let fixture = Fixture::new();
    // This is the real substitute command. Refuse to run if the ACP child
    // that received the prompt is still alive, including an unreaped child.
    cruise::test_support::write_executable_script(
        &fixture.path("bin/fallback"),
        r#"#!/bin/sh
set -eu
printf 'called\n' >> fallback-calls
pid=$(/usr/bin/sed -n '1s/[^0-9]//gp' "${0%/*}/../frames")
test -n "$pid"
if kill -0 "$pid" 2>/dev/null; then
    echo 'fallback started before Devin was reaped' >&2
    exit 1
fi
/bin/cat > fallback-prompt
printf 'FALLBACK_RESPONSE\n'
"#,
    );
    let mut scenario =
        fake_acp::observed_usage_limit("Your limit will reset in 36 seconds (at 09:56 UTC).");
    scenario["sessionModel"] = json!("observed-devin");
    let (ok, output) = fixture.run_with_retries(
        "model:\n  - {model: observed-devin, sdk: devin}\n  - {model: observed-spare, command: [fallback, '{model}']}\nsteps:\n  answer:\n    prompt: '{input}'\n    allow_commit: true\n",
        &scenario,
        "1",
    );
    assert!(
        ok,
        "effect-free refusal should switch without opt-in: {output}"
    );
    assert_eq!(fixture.prompt_count(), 1, "{output}");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("fallback-calls"))
            .as_deref()
            .ok(),
        Some("called\n"),
        "{output}"
    );
    assert!(
        fs::read_to_string(fixture.repo.join("fallback-prompt"))
            .is_ok_and(|prompt| prompt.contains("DEVIN_REQUEST")),
        "{output}"
    );
    let stdout =
        fs::read_to_string(fixture.path("stdout")).unwrap_or_else(|error| panic!("{error}"));
    let stderr =
        fs::read_to_string(fixture.path("stderr")).unwrap_or_else(|error| panic!("{error}"));
    assert!(output.contains("FALLBACK_RESPONSE"), "{output}");
    assert!(!stdout.contains("Fallback:"), "{output}");
    assert!(
        stderr.lines().any(|line| {
            line.contains("Fallback:")
                && line.contains("observed-devin")
                && line.contains("observed-spare")
                && line.contains("36")
                && line.contains("30 min")
        }),
        "{output}"
    );
    assert!(!output.contains("Retrying in"), "{output}");
}

#[test]
fn devin_yaml_retries_the_same_model_after_reset_without_a_permitted_fallback() {
    let fallback_disabled =
        "retry:\n  model_fallback: false\n  base_delay_ms: 1\n  max_delay_ms: 40\n";
    for (models, retry) in [
        ("sdk: devin\nmodel: yaml-primary\n", ""),
        (
            "sdk: devin\nmodel: [yaml-primary, yaml-spare]\n",
            fallback_disabled,
        ),
        (
            "model:\n  - {model: yaml-primary, sdk: devin}\n  - {model: yaml-spare, sdk: devin}\n",
            fallback_disabled,
        ),
    ] {
        let fixture = Fixture::new();
        let workflow = format!("{models}{retry}steps:\n  answer:\n    prompt: '{{input}}'\n");
        let mut scenario = fake_acp::observed_usage_limit("Retry-After-Ms: 40");
        scenario["sessionModel"] = json!("yaml-primary");
        scenario["refuseOnce"] = json!(true);
        scenario["chunksAfterRefusal"] = json!(["RESET_RETRY_DONE"]);
        let (ok, output) = fixture.run_with_retries(&workflow, &scenario, "1");
        assert!(ok, "{models}\n{output}");
        assert_eq!(fixture.prompt_count(), 2, "{output}");
        assert_eq!(
            fixture
                .frames()
                .iter()
                .filter(|frame| frame["method"] == "session/new")
                .count(),
            2,
            "{output}"
        );
        let argv = fake_acp::argv(&fixture.path("frames"));
        assert_eq!(argv.last().map(String::as_str), Some("yaml-primary"));
        assert!(output.contains("Retrying in 40ms"), "{output}");
        assert!(output.contains("RESET_RETRY_DONE"), "{output}");
        assert!(!output.contains("Fallback:"), "{output}");
    }
}

#[test]
fn devin_yaml_stops_without_an_allowed_reset_retry() {
    let array = "sdk: devin\nmodel: [yaml-primary, yaml-spare]\nretry:\n  model_fallback: false\n  base_delay_ms: 1\n  max_delay_ms: 40\nsteps:\n  answer:\n    prompt: '{input}'\n";
    let scalar = "sdk: devin\nmodel: yaml-primary\nsteps:\n  answer:\n    prompt: '{input}'\n";
    for (workflow, hint, budget, reason) in [
        (
            array,
            "Retry-After-Ms: 41",
            "1",
            "reset exceeds maximum delay",
        ),
        (array, "", "1", "no usable reset hint"),
        (array, "Retry-After-Ms: 40", "0", "retry budget exhausted"),
        (scalar, "Retry-After-Ms: 40", "0", "retry budget exhausted"),
    ] {
        let fixture = Fixture::new();
        let mut scenario = fake_acp::observed_usage_limit(hint);
        scenario["sessionModel"] = json!("yaml-primary");
        scenario["refuseOnce"] = json!(true);
        let (ok, output) = fixture.run_with_retries(workflow, &scenario, budget);
        assert!(!ok, "{hint} with retry budget {budget}: {output}");
        assert_eq!(fixture.prompt_count(), 1, "{output}");
        assert!(output.contains("Reached free model rate limit"), "{output}");
        assert!(output.contains(reason), "{output}");
        assert!(!output.contains("Retrying in"), "{output}");
        assert!(!output.contains("Fallback:"), "{output}");
    }
}

const MIXED_MODELS: &str =
    "model:\n  - {model: yaml-primary, sdk: devin}\n  - {model: openai/yaml-spare, sdk: jcode}\n";
const ANSWER_STEP: &str = "steps:\n  answer:\n    prompt: '{input}'\n";

fn mixed_yaml_rate_limit() -> Value {
    let mut scenario = fake_acp::observed_usage_limit("Retry-After-Ms: 1000");
    scenario["sessionModel"] = json!("yaml-primary");
    scenario["refuseOnce"] = json!(true);
    scenario["chunksAfterRefusal"] = json!(["RESET_RETRY_DONE"]);
    scenario
}

#[test]
fn mixed_devin_jcode_yaml_false_waits_for_devin_reset_without_selecting_jcode() {
    let fixture = Fixture::new();
    let workflow = format!(
        "{MIXED_MODELS}retry:\n  model_fallback: false\n  max_delay_ms: 1000\n{ANSWER_STEP}"
    );
    let start = Instant::now();
    let (ok, output) = fixture.run_with_retries(&workflow, &mixed_yaml_rate_limit(), "1");
    assert!(ok, "{output}");
    assert!(start.elapsed() >= Duration::from_secs(1), "{output}");
    assert_eq!(fixture.prompt_count(), 2, "{output}");
    let argv = fake_acp::argv(&fixture.path("frames"));
    assert_eq!(argv.last().map(String::as_str), Some("yaml-primary"));
    assert!(output.contains("Retrying in 1s"), "{output}");
    assert!(output.contains("RESET_RETRY_DONE"), "{output}");
    assert!(!output.contains("Fallback:"), "{output}");
    assert!(!output.contains("yaml-spare"), "{output}");
    assert!(!output.contains("missing-jcode"), "{output}");
    assert!(!fixture.path("jcode-calls").exists(), "{output}");
}

#[test]
fn mixed_devin_jcode_yaml_true_or_omitted_selects_jcode_before_waiting() {
    for retry in [
        "retry:\n  model_fallback: true\n  max_delay_ms: 1000\n",
        "retry:\n  max_delay_ms: 1000\n",
    ] {
        let fixture = Fixture::new();
        let workflow = format!("{MIXED_MODELS}{retry}{ANSWER_STEP}");
        let (ok, output) = fixture.run_with_retries(&workflow, &mixed_yaml_rate_limit(), "1");
        assert!(!ok, "{retry}{output}");
        assert_eq!(fixture.prompt_count(), 1, "{retry}{output}");
        assert!(
            output.lines().any(|line| {
                line.contains("Fallback:")
                    && line.contains("yaml-primary")
                    && line.contains("openai/yaml-spare")
            }),
            "{retry}{output}"
        );
        assert!(output.contains("CRUISE_JCODE_CLI_PATH"), "{retry}{output}");
        assert!(output.contains("missing-jcode"), "{retry}{output}");
        assert!(!output.contains("Retrying in"), "{retry}{output}");
        assert!(!fixture.path("jcode-calls").exists(), "{retry}{output}");
    }
}

#[test]
fn mixed_devin_jcode_yaml_false_still_skips_a_disabled_startup_model() {
    let fixture = Fixture::new();
    let workflow = format!(
        "model:\n  - {{model: openai/yaml-disabled, sdk: jcode, disabled_during: ['00:00-24:00']}}\n  - {{model: yaml-primary, sdk: devin}}\nretry:\n  model_fallback: false\n{ANSWER_STEP}"
    );
    let (ok, output) = fixture.run(
        &workflow,
        &json!({"sessionModel": "yaml-primary", "chunks": ["STARTUP_SKIP_DONE"]}),
    );
    assert!(ok, "{output}");
    assert_eq!(fixture.prompt_count(), 1, "{output}");
    let argv = fake_acp::argv(&fixture.path("frames"));
    assert_eq!(argv.last().map(String::as_str), Some("yaml-primary"));
    assert!(
        output.lines().any(|line| {
            line.contains("Fallback:")
                && line.contains("openai/yaml-disabled")
                && line.contains("yaml-primary")
                && line.contains("disabled during `00:00-24:00`")
        }),
        "{output}"
    );
    assert!(output.contains("STARTUP_SKIP_DONE"), "{output}");
    assert!(!output.contains("missing-jcode"), "{output}");
    assert!(!fixture.path("jcode-calls").exists(), "{output}");
}

#[test]
fn a_devin_step_runs_one_gated_prompt_and_reports_its_text() {
    let fixture = Fixture::new();
    let (ok, output) = fixture.run(
        "sdk: devin\nmodel: swe-2-1-max\nsteps:\n  answer:\n    prompt: '{input}'\n",
        &json!({
            "chunks": ["DEVIN_E2E_DONE"],
            "configOptions": fake_acp::observed_config_options("swe-2-1-medium", "max", "standard"),
        }),
    );
    assert!(ok, "{output}");
    let methods = fake_acp::methods(&fixture.path("frames"));
    assert_eq!(
        methods,
        ["initialize", "session/new", "session/prompt"],
        "{output}"
    );
    let frames = fixture.frames();
    let prompt = frames
        .iter()
        .find(|frame| frame["method"] == "session/prompt")
        .unwrap_or_else(|| panic!("{output}"));
    assert!(
        prompt["params"]["prompt"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("DEVIN_REQUEST")),
        "{prompt}"
    );
    let argv = fake_acp::argv(&fixture.path("frames"));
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
}

#[test]
fn skip_step_reaches_cruise_through_the_real_tool_bridge() {
    let fixture = Fixture::new();
    let (ok, output) = fixture.run(
        "sdk: devin\nsteps:\n  inspect:\n    prompt: '{input}'\n    if:\n      no-file-changes: failed\n",
        &json!({
            "mcpClient": true,
            // The order Devin 3000.17.16 used: no tools/list before the prompt.
            "mcpSequence": ["discover", "initialize", "initialized"],
            "toolCalls": [{"name": "skip_step", "arguments": {"reason": "fixture says nothing to change"}}],
            "chunks": ["inspected"]
        }),
    );
    assert!(ok, "{output}");
    assert!(
        output.contains("intentional no-changes declared: fixture says nothing to change"),
        "{output}"
    );
    let frames = fixture.frames();
    let new = frames
        .iter()
        .find(|frame| frame["method"] == "session/new")
        .unwrap_or_else(|| panic!("{output}"));
    let bridge = &new["params"]["mcpServers"][0];
    assert_eq!(bridge["args"], json!(["internal", "acp-tools"]));
    assert!(
        frames
            .iter()
            .any(|frame| frame["toolResult"]["isError"] == json!(false)),
        "{frames:?}"
    );
}

/// Observed on Devin 3000.17.16 in `ask` mode: the bridge became ready and
/// `skip_step` was listed, but no `tools/call` arrived. The optional step still
/// finishes through the text marker, which is not a tool result, and the
/// session stays in `ask`.
#[test]
fn read_only_skip_only_step_uses_the_marker_when_listed_tools_are_not_called() {
    let fixture = Fixture::new();
    let (ok, output) = fixture.run(
        "sdk: devin\npermission: read-only\nsteps:\n  inspect:\n    prompt: '{input}'\n    if:\n      no-file-changes: failed\n",
        &json!({
            "mcpClient": true,
            "mcpSequence": ["discover", "initialize", "initialized", "list"],
            "chunks": ["NO_CHANGES_INTENTIONAL: nothing to change in a read-only look"]
        }),
    );
    assert!(ok, "{output}");
    assert!(
        output.contains("intentional no-changes declared: nothing to change in a read-only look"),
        "{output}"
    );
    let frames = fixture.frames();
    assert!(
        !frames.iter().any(|frame| frame.get("toolResult").is_some()),
        "{frames:?}"
    );
    let modes: Vec<_> = frames
        .iter()
        .filter(|frame| frame["method"] == "session/set_mode")
        .map(|frame| frame["params"]["modeId"].clone())
        .collect();
    assert_eq!(modes, [json!("ask")], "{output}");
}

#[test]
fn capability_errors_stop_before_any_prompt() {
    let fixture = Fixture::new();
    let (ok, output) = fixture.run(
        "sdk: devin\npermission: read-only\nsteps:\n  look:\n    prompt: '{input}'\n",
        &json!({"modes": ["accept-edits", "bypass"]}),
    );
    assert!(!ok, "{output}");
    assert!(
        output.contains("Devin capability missing: session mode `ask`"),
        "{output}"
    );
    assert!(!fake_acp::methods(&fixture.path("frames")).contains(&"session/prompt".to_owned()));
}

#[test]
#[ignore = "scripted ACP agent; runs only when re-executed by the devin stub"]
fn fake_devin_agent() {
    fake_acp::serve(&fake_acp::spawn_connector);
}
