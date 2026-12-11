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
        Self { root, repo }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn run(&self, workflow: &str, scenario: &Value) -> (bool, String) {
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
            .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
            .env("CRUISE_UI_LANGUAGE", "en")
            .env("GIT_CONFIG_COUNT", "0")
            .env(SCENARIO_ENV, scenario.to_string())
            .env(LOG_ENV, self.path("frames"))
            .args([
                "exec",
                "--rate-limit-retries",
                "0",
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
