#![cfg(unix)]

//! Directory trust gate through the built `cruise` binary and its daemon.
//! `claude`, `jcode` and `devin` are stubs that only record that they ran, so a
//! non-empty marker file means a program was started in the directory.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use cruise::test_support::{init_git_repo, write_executable_script};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const BLOCKED: &str = "cruise trust";
const TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug)]
enum Backend {
    Command,
    Jcode,
    Devin,
}

impl Backend {
    const ALL: [Self; 3] = [Self::Command, Self::Jcode, Self::Devin];

    fn workflow(self) -> &'static str {
        match self {
            Self::Command => "command: [claude, -p]\n",
            Self::Jcode => "sdk: jcode\nmodel: claude/claude-sonnet-4-5\n",
            Self::Devin => "sdk: devin\n",
        }
    }
}

struct Fixture {
    root: TempDir,
    repo: PathBuf,
}

impl Fixture {
    fn new(backend: Backend) -> Self {
        let root = tempfile::Builder::new()
            .prefix("ctg-")
            .tempdir()
            .unwrap_or_else(|e| panic!("{e}"));
        let base = root.path().canonicalize().unwrap_or_else(|e| panic!("{e}"));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap_or_else(|e| panic!("{e}"));
        init_git_repo(&repo);
        write(&repo.join(".mcp.json"), "{\"mcpServers\":{}}\n");
        git(&repo, &["add", ".mcp.json"]);
        git(&repo, &["commit", "-qm", "ai settings"]);
        fs::create_dir_all(base.join("bin")).unwrap_or_else(|e| panic!("{e}"));
        for name in ["claude", "jcode", "devin"] {
            write_executable_script(
                &base.join("bin").join(name),
                &format!(
                    "#!/bin/sh\necho '{name}' >> '{}'\nexit 1\n",
                    base.join("marker").display()
                ),
            );
        }
        write(
            &base.join("config/cruise/default.yaml"),
            "check_base_ci: false\n",
        );
        write(
            &base.join("workflow.yaml"),
            &format!(
                "{}create_pr: false\nsteps:\n  work:\n    prompt: 'do {{input}}'\n",
                backend.workflow()
            ),
        );
        Self { root, repo }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root
            .path()
            .canonicalize()
            .unwrap_or_else(|e| panic!("{e}"))
            .join(name)
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cruise"));
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy();
            if ["CRUISE_", "JCODE_", "DEVIN_", "WINDSURF_"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
            {
                command.env_remove(key);
            }
        }
        let mut paths = vec![self.path("bin")];
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        command
            .current_dir(cwd)
            .env(
                "PATH",
                std::env::join_paths(paths).unwrap_or_else(|e| panic!("{e}")),
            )
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("CRUISE_JCODE_CLI_PATH", self.path("bin/jcode"))
            .env("CRUISE_DEVIN_CLI_PATH", self.path("bin/devin"))
            .env("CRUISE_CONFIG", self.path("workflow.yaml"))
            .env("CRUISE_DAEMON_PORT", "0")
            .env("CRUISE_SKIP_AGENT_AUTH_CHECK", "1")
            .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
            .env("CRUISE_UI_LANGUAGE", "en")
            .stdin(Stdio::null())
            .args(args);
        command
    }

    fn cruise(&self, args: &[&str]) -> (bool, String) {
        let Output {
            status,
            stdout,
            stderr,
        } = self
            .command(&self.repo, args)
            .output()
            .unwrap_or_else(|e| panic!("{e}"));
        (
            status.success(),
            format!(
                "{}{}",
                String::from_utf8_lossy(&stdout),
                String::from_utf8_lossy(&stderr)
            ),
        )
    }

    fn marker(&self) -> String {
        fs::read_to_string(self.path("marker")).unwrap_or_default()
    }

    fn clear_marker(&self) {
        let _ = fs::remove_file(self.path("marker"));
    }

    /// The entry reported the gate and started nothing.
    #[track_caller]
    fn assert_blocked(&self, entry: &str, (success, output): (bool, String)) {
        assert_eq!(self.marker(), "", "{entry} started a program: {output}");
        assert!(!success, "{entry} succeeded: {output}");
        assert!(output.contains(BLOCKED), "{entry}: {output}");
        assert!(output.contains(".mcp.json"), "{entry}: {output}");
    }

    /// The same entry reaches the program once the directory is trusted.
    #[track_caller]
    fn assert_started(&self, entry: &str, (_, output): (bool, String)) {
        assert_ne!(self.marker(), "", "{entry} started nothing: {output}");
        self.clear_marker();
    }

    /// A planned session made without launching anything.
    fn planned_session(&self) -> String {
        let before = self.sessions();
        let mut command = self.command(&self.repo, &["--plan", "stdin", "--skip-planning"]);
        command.stdin(Stdio::piped());
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("{e}"));
        std::io::Write::write_all(
            &mut child.stdin.take().unwrap_or_else(|| panic!("no stdin")),
            b"# Plan\n\nwork\n",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let output = child.wait_with_output().unwrap_or_else(|e| panic!("{e}"));
        self.sessions()
            .into_iter()
            .find(|id| !before.contains(id))
            .unwrap_or_else(|| panic!("no session: {}", String::from_utf8_lossy(&output.stderr)))
    }

    fn sessions(&self) -> Vec<String> {
        let (_, output) = self.cruise(&["list", "--json"]);
        let start = output.find('[').unwrap_or(0);
        let end = output.rfind(']').map_or(0, |end| end + 1);
        serde_json::from_str::<Vec<Value>>(&output[start..end])
            .unwrap_or_default()
            .iter()
            .filter_map(|session| session["id"].as_str().map(str::to_owned))
            .collect()
    }

    fn daemon(&self) -> (String, String) {
        let (success, output) = self.cruise(&["daemon", "start"]);
        assert!(success || output.contains("already running"), "{output}");
        let instance: Value = serde_json::from_slice(
            &fs::read(self.path("state/cruise/daemon/instance.json"))
                .unwrap_or_else(|e| panic!("{e}")),
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let field = |name: &str| {
            instance[name]
                .as_str()
                .unwrap_or_else(|| panic!("no {name}: {instance}"))
                .to_owned()
        };
        (field("origin"), field("token"))
    }

    async fn wait_for_marker(&self) {
        let deadline = Instant::now() + TIMEOUT;
        while self.marker().is_empty() {
            assert!(
                Instant::now() < deadline,
                "nothing started: {}",
                fs::read_to_string(self.path("state/cruise/daemon/daemon.log")).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.cruise(&["daemon", "stop", "--force"]);
    }
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{e}"));
    }
    fs::write(path, text).unwrap_or_else(|e| panic!("{e}"));
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.test")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.test")
        .output()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn cli_entries(backend: Backend) {
    let fixture = Fixture::new(backend);
    let session = fixture.planned_session();
    fixture.assert_blocked("exec", fixture.cruise(&["exec", "task"]));
    fixture.assert_blocked("plan", fixture.cruise(&["plan", "task"]));
    fixture.assert_blocked("run", fixture.cruise(&["run", &session]));
    // A batch reports each failed session and still exits zero.
    let (_, output) = fixture.cruise(&["run", "--all"]);
    fixture.assert_blocked("run --all", (false, output));

    let (success, output) = fixture.cruise(&["trust"]);
    assert!(success, "{output}");
    assert!(output.contains(".mcp.json"), "{output}");
    fixture.assert_started("exec", fixture.cruise(&["exec", "task"]));
    fixture.assert_started("plan", fixture.cruise(&["plan", "task"]));
    let session = fixture.planned_session();
    fixture.clear_marker();
    fixture.assert_started("run", fixture.cruise(&["run", &session]));
    fixture.planned_session();
    fixture.clear_marker();
    fixture.assert_started("run --all", fixture.cruise(&["run", "--all"]));

    // Content changes never ask again.
    write(
        &fixture.repo.join(".claude/settings.json"),
        "{\"hooks\":{}}\n",
    );
    fixture.assert_started("exec after a change", fixture.cruise(&["exec", "task"]));

    let (success, output) = fixture.cruise(&["trust", "--untrust"]);
    assert!(success, "{output}");
    fixture.assert_blocked("exec after untrust", fixture.cruise(&["exec", "task"]));
}

#[test]
fn command_backend_cli_entries_are_gated() {
    cli_entries(Backend::Command);
}

#[test]
fn jcode_cli_entries_are_gated() {
    cli_entries(Backend::Jcode);
}

#[test]
fn devin_cli_entries_are_gated() {
    cli_entries(Backend::Devin);
}

#[tokio::test]
async fn daemon_api_entries_are_gated() {
    for backend in Backend::ALL {
        let fixture = Fixture::new(backend);
        let (origin, token) = fixture.daemon();
        let session = fixture.planned_session();
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_else(|e| panic!("{e}"));
        let post = |path: String, body: Value| {
            let request = client
                .post(format!("{origin}api/v1/{path}"))
                .bearer_auth(&token)
                .json(&body);
            async move { request.send().await.unwrap_or_else(|e| panic!("{e}")) }
        };
        let exec = json!({
            "configYaml": fs::read_to_string(fixture.path("workflow.yaml"))
                .unwrap_or_else(|e| panic!("{e}")),
            "configSource": {"kind": "inline_snapshot"},
            "input": "task",
            "context": {"cwd": fixture.repo, "configEnv": {}},
        });
        for (path, body) in [
            (format!("sessions/{session}/run"), json!({})),
            (
                format!("sessions/{session}/plan/fix"),
                json!({"feedback": "x"}),
            ),
            ("exec".to_owned(), exec),
        ] {
            let response = post(path.clone(), body).await;
            let status = response.status();
            let body: Value = response.json().await.unwrap_or_default();
            assert_eq!(fixture.marker(), "", "{backend:?} {path}: {body}");
            assert_eq!(status, reqwest::StatusCode::CONFLICT, "{path}: {body}");
            assert_eq!(body["trust"]["path"], json!(fixture.repo), "{body}");
            assert_eq!(body["trust"]["files"], json!([".mcp.json"]), "{body}");
        }

        assert!(fixture.cruise(&["trust"]).0);
        let response = post(format!("sessions/{session}/run"), json!({})).await;
        assert!(response.status().is_success(), "{}", response.status());
        fixture.wait_for_marker().await;
    }
}

#[tokio::test]
async fn webui_shows_a_notice_whose_button_trusts_the_directory() {
    let fixture = Fixture::new(Backend::Command);
    let (origin, token) = fixture.daemon();
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|e| panic!("{e}"));
    let nonce: Value = client
        .post(format!("{origin}api/v1/login-nonce"))
        .bearer_auth(&token)
        .json(&Value::Null)
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}"))
        .json()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let login = client
        .get(nonce["url"].as_str().unwrap_or_else(|| panic!("{nonce}")))
        .send()
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let cookie = login.headers()[reqwest::header::SET_COOKIE]
        .to_str()
        .unwrap_or_else(|e| panic!("{e}"))
        .split(';')
        .next()
        .unwrap_or_default()
        .to_owned();
    let repo = fixture.repo.to_string_lossy().into_owned();
    let get = |query: String| {
        let request = client
            .get(format!("{origin}{query}"))
            .header(reqwest::header::COOKIE, &cookie);
        async move {
            request
                .send()
                .await
                .unwrap_or_else(|e| panic!("{e}"))
                .text()
                .await
                .unwrap_or_else(|e| panic!("{e}"))
        }
    };
    let post = |path: &str, form: Vec<(&'static str, String)>| {
        let encoded = reqwest::Url::parse_with_params("http://form/", &form)
            .unwrap_or_else(|e| panic!("{e}"));
        let request = client
            .post(format!("{origin}{path}"))
            .header(reqwest::header::COOKIE, &cookie)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(encoded.query().unwrap_or_default().to_owned());
        async move { request.send().await.unwrap_or_else(|e| panic!("{e}")) }
    };
    let exec_form = || {
        vec![
            ("sourceMode", "directory".to_owned()),
            ("baseDir", repo.clone()),
            (
                "configPath",
                fixture.path("workflow.yaml").to_string_lossy().into_owned(),
            ),
            ("input", "task".to_owned()),
        ]
    };

    let notice = get(format!("webui/trust?sourceMode=directory&baseDir={repo}")).await;
    for expected in [
        "data-trust-notice",
        ".mcp.json",
        BLOCKED,
        "hx-post=\"/webui/trust\"",
    ] {
        assert!(notice.contains(expected), "{expected}: {notice}");
    }
    assert!(!notice.contains("<dialog"), "{notice}");

    let response = post("webui/sessions/exec", exec_form()).await;
    let body = response.text().await.unwrap_or_default();
    assert_eq!(fixture.marker(), "", "{body}");
    assert!(body.contains(BLOCKED), "{body}");
    let session = fixture
        .sessions()
        .pop()
        .unwrap_or_else(|| panic!("the exec session is kept"));
    let page = get(format!("sessions/{session}")).await;
    assert!(page.contains("data-trust-notice"), "{page}");

    let response = post("webui/trust", vec![("path", repo.clone())]).await;
    assert!(response.status().is_success(), "{}", response.status());
    let notice = get(format!("webui/trust?sourceMode=directory&baseDir={repo}")).await;
    assert!(!notice.contains("data-trust-notice"), "{notice}");
    let response = post("webui/sessions/exec", exec_form()).await;
    assert!(response.status().is_success(), "{}", response.status());
    fixture.wait_for_marker().await;
}

#[test]
fn run_all_fails_only_the_untrusted_session() {
    let fixture = Fixture::new(Backend::Command);
    let other = fixture.path("other");
    fs::create_dir_all(&other).unwrap_or_else(|e| panic!("{e}"));
    init_git_repo(&other);
    let blocked = fixture.planned_session();
    let trusted_fixture_repo = fixture.repo.clone();
    let mut command = fixture.command(&other, &["--plan", "stdin", "--skip-planning"]);
    command.stdin(Stdio::null());
    let output = fixture
        .command(&other, &["--plan", "# Plan\n\nother\n", "--skip-planning"])
        .output()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(
        fixture.sessions().len() >= 2,
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let (_, output) = fixture.cruise(&["run", "--all"]);
    // The other directory has no AI settings, so its step ran the backend.
    assert_eq!(fixture.marker(), "claude\n", "{output}");
    assert!(output.contains(BLOCKED), "{output}");
    assert!(
        fixture.sessions().contains(&blocked),
        "{trusted_fixture_repo:?}"
    );
}

#[test]
fn trust_workspace_is_one_shot_and_an_unsafe_record_blocks_everything() {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = Fixture::new(Backend::Command);
    fixture.assert_started(
        "exec --trust-workspace",
        fixture.cruise(&["exec", "--trust-workspace", "task"]),
    );
    assert!(!fixture.path("state/cruise/trust.json").exists());
    fixture.assert_blocked("the next exec", fixture.cruise(&["exec", "task"]));

    assert!(fixture.cruise(&["trust"]).0);
    let record = fixture.path("state/cruise/trust.json");
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644))
        .unwrap_or_else(|e| panic!("{e}"));
    fixture.assert_blocked("a 0644 record", fixture.cruise(&["exec", "task"]));
}

#[tokio::test]
async fn manager_child_waits_for_trust_and_resumes_after_it() {
    let fixture = Fixture::new(Backend::Command);
    let repo = fixture.repo.clone();
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["update-ref", "refs/heads/cruise/goal/g", &sha]);
    let origin = "https://github.com/example/project.git";
    git(&repo, &["remote", "add", "origin", origin]);
    let common = repo.join(".git");
    let workflow: cruise::config::WorkflowConfig = serde_json::from_value(json!({
        "create_pr": false, "cleanup_after_pr": false, "force_exec": false,
        "command": ["claude", "-p"],
        "steps": {"work": {"command": format!("echo step >> '{}'", fixture.path("marker").display())}}
    }))
    .unwrap_or_else(|e| panic!("{e}"));
    let proposal = json!({"id":"p", "revision":1, "objective":"goal", "target_branch":"main",
        "target_sha":sha, "exclusions":[], "criteria":[{"id":"c","description":"works"}],
        "checks":[{"id":"check","criterion_ids":["c"],"argv":["true"]}],
        "tasks":[{"id":"task","instructions":"work","dependencies":[]}], "workflow":"builtin:tdd",
        "contract":{"anchor":repo,"origin":origin,"forge_kind":"GitHub","forge_host":"github.com",
            "forge_repository":"example/project","workflow":workflow}});
    let goal = json!({"id":"g","proposal":proposal,"status":"active","reason":null,
        "execution":{"anchor":repo,"origin":origin,"workflow":workflow,"integrated_tip":sha,
            "attempts":[],"paused_from":null,"paused_reason":null,"publication":null,
            "publication_history":[]}});
    let key = Sha256::digest(common.to_string_lossy().as_bytes())
        .iter()
        .fold(String::new(), |mut key, byte| {
            std::fmt::Write::write_fmt(&mut key, format_args!("{byte:02x}"))
                .unwrap_or_else(|e| panic!("{e}"));
            key
        });
    let record = fixture.path(&format!("data/cruise/manager/{key}.json"));
    write(
        &record,
        &json!({"repository":common,"transcript":[],"proposal":null,"goals":[goal]}).to_string(),
    );
    let stored_goal = || -> Value {
        serde_json::from_slice::<Value>(&fs::read(&record).unwrap_or_else(|e| panic!("{e}")))
            .unwrap_or_else(|e| panic!("{e}"))["goals"][0]
            .clone()
    };
    fixture.daemon();
    let deadline = Instant::now() + TIMEOUT;
    while stored_goal()["status"] != "blocked" {
        assert!(Instant::now() < deadline, "{}", stored_goal());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let reason = stored_goal()["reason"].to_string();
    assert!(reason.contains(BLOCKED), "{reason}");
    assert_eq!(fixture.marker(), "");

    // Resuming before trust reports it and leaves the Goal blocked.
    let (success, output) = fixture.cruise(&["manager", "resume", "g"]);
    assert!(!success && output.contains(BLOCKED), "{output}");
    assert_eq!(stored_goal()["status"], "blocked");

    assert!(fixture.cruise(&["trust"]).0);
    // The reason was saved in English; a daemon in another language must still
    // recognize why the Goal is blocked.
    assert!(fixture.cruise(&["daemon", "stop", "--force"]).0);
    let japanese = fixture
        .command(&repo, &["daemon", "start"])
        .env("CRUISE_UI_LANGUAGE", "ja")
        .status()
        .unwrap_or_else(|e| panic!("{e}"));
    assert!(japanese.success());
    let (success, output) = fixture.cruise(&["manager", "resume", "g"]);
    assert!(success, "{output}");
    fixture.wait_for_marker().await;
}
