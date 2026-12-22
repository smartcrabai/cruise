#![cfg(unix)]

use serde_json::{Value, json};
use std::{
    fs,
    io::{BufReader, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use jcode_sdk::api::{
    API_VERSION_MAJOR, ApiEvent, ApiRequest, ClientFrame, ServerFrame, read_frame, write_frame,
};
use sha2::{Digest, Sha256};

#[path = "support/manager_images.rs"]
mod manager_images;

const FAKE_JCODE: &str = "CRUISE_TEST_MANAGER_FAKE_JCODE";
const VALID_PROPOSAL: &str = r#"{"objective":"Deliver goal","target_branch":"main","exclusions":[],"criteria":[{"id":"c","description":"Works"}],"checks":[{"id":"check","criterion_ids":["c"],"argv":["true"]}],"tasks":[{"id":"task","instructions":"Implement","dependencies":[]}]}"#;

fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
}

fn cruise(home: &Path, sdk: bool) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_cruise"));
    c.env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", home.join("bin").display()),
        )
        .env("JCODE_HOME", home.join("jcode"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
        .current_dir(home)
        .stdin(Stdio::null());
    if sdk {
        c.env("CRUISE_SDK", "jcode")
            .env("CRUISE_PLAN_MODEL", "fixture/model");
    } else {
        c.env(
            "CRUISE_COMMAND",
            serde_json::to_string(&[home.join("forbidden-command")])
                .unwrap_or_else(|error| panic!("test operation failed: {error}")),
        );
    }
    c
}

fn command(home: &Path, sdk: bool, args: &[&str]) -> Output {
    cruise(home, sdk)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("test operation failed: {error}"))
}

struct ManagerCli(Option<Child>);

impl ManagerCli {
    fn spawn(home: &Path, repo: &Path, args: &[&str], stdin: Option<&str>) -> Self {
        let mut child = Self(Some(
            cruise(home, true)
                .current_dir(repo)
                .arg("manager")
                .args(args)
                .stdin(if stdin.is_some() {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap_or_else(|error| panic!("spawn manager CLI: {error}")),
        ));
        if let Some(text) = stdin {
            child
                .child()
                .stdin
                .take()
                .unwrap_or_else(|| panic!("missing piped stdin"))
                .write_all(text.as_bytes())
                .unwrap_or_else(|error| panic!("write manager CLI stdin: {error}"));
        }
        child
    }

    fn child(&mut self) -> &mut Child {
        self.0
            .as_mut()
            .unwrap_or_else(|| panic!("missing manager CLI child"))
    }

    async fn finish(mut self) -> Output {
        // Drain the pipes while waiting: a CLI that prints more than a pipe buffer would block.
        let child = self.child();
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self
                .child()
                .try_wait()
                .unwrap_or_else(|error| panic!("poll manager CLI: {error}"))
            {
                break status;
            }
            assert!(Instant::now() < deadline, "manager CLI did not exit");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        self.0 = None;
        Output {
            status,
            stdout: join_drain(stdout),
            stderr: join_drain(stderr),
        }
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    let mut pipe = pipe.unwrap_or_else(|| panic!("missing manager CLI pipe"));
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)
            .unwrap_or_else(|error| panic!("read manager CLI output: {error}"));
        bytes
    })
}

fn join_drain(handle: std::thread::JoinHandle<Vec<u8>>) -> Vec<u8> {
    handle
        .join()
        .unwrap_or_else(|_| panic!("manager CLI output reader panicked"))
}

impl Drop for ManagerCli {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn cli_stdout(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "manager CLI exited {}: {stdout}{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    stdout.into_owned()
}

fn transcript(snapshot: &Value) -> &[Value] {
    snapshot["transcript"]
        .as_array()
        .unwrap_or_else(|| panic!("missing transcript array"))
}

fn daemon_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|error| panic!("build daemon client: {error}"))
}

struct Stop<'a>(&'a Path);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        let _ = command(self.0, true, &["daemon", "stop", "--force"]);
    }
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(repo)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap_or_else(|error| panic!("test operation failed: {error}"))
        .trim()
        .into()
}

fn start(home: &Path, sdk: bool) -> (String, String) {
    let out = command(home, sdk, &["daemon", "start", "--port", "0"]);
    assert!(
        out.status.success(),
        "start: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(
        &fs::read(home.join("state/cruise/daemon/instance.json"))
            .unwrap_or_else(|error| panic!("test operation failed: {error}")),
    )
    .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    (
        v["origin"]
            .as_str()
            .unwrap_or_else(|| panic!("expected string"))
            .into(),
        v["token"]
            .as_str()
            .unwrap_or_else(|| panic!("expected string"))
            .into(),
    )
}

async fn snapshot(client: &reqwest::Client, origin: &str, token: &str, repo: &Path) -> Value {
    let mut url = reqwest::Url::parse(&format!("{origin}api/manager/snapshot"))
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    url.query_pairs_mut().append_pair(
        "cwd",
        repo.to_str()
            .unwrap_or_else(|| panic!("expected UTF-8 path")),
    );
    client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap_or_else(|error| panic!("test operation failed: {error}"))
        .error_for_status()
        .unwrap_or_else(|error| panic!("test operation failed: {error}"))
        .json()
        .await
        .unwrap_or_else(|error| panic!("test operation failed: {error}"))
}

async fn action(
    client: &reqwest::Client,
    origin: &str,
    token: &str,
    repo: &Path,
    action: Value,
) -> Value {
    let response = client
        .post(format!("{origin}api/manager/action"))
        .bearer_auth(token)
        .json(&json!({"cwd":repo,"action":action}))
        .send()
        .await
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let status = response.status();
    let body = response
        .text()
        .await
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    assert_eq!(status, reqwest::StatusCode::ACCEPTED, "action: {body}");
    serde_json::from_str(&body).unwrap_or_else(|error| panic!("test operation failed: {error}"))
}

async fn wait_for(
    client: &reqwest::Client,
    origin: &str,
    token: &str,
    repo: &Path,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = snapshot(client, origin, token, repo).await;
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "snapshot timeout: {snapshot}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn no_children(home: &Path, snapshot: &Value) {
    assert!(
        snapshot["goals"]
            .as_array()
            .unwrap_or_else(|| panic!("expected array"))
            .is_empty(),
        "unexpected goals: {snapshot}"
    );
    let dir = home.join("data/cruise/sessions");
    assert!(
        !dir.exists()
            || fs::read_dir(dir)
                .unwrap_or_else(|error| panic!("test operation failed: {error}"))
                .next()
                .is_none(),
        "unauthorized child session"
    );
}

fn install_jcode(home: &Path) {
    fs::create_dir(home.join("bin"))
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let jcode = home.join("bin/jcode");
    let executable = std::env::current_exe().unwrap_or_else(|error| panic!("{error}"));
    let log = home.join("fake-jcode.log");
    fs::write(
        &jcode,
        format!(
            "#!/bin/sh\n[ \"$1\" = --no-update ] && [ \"$2\" = api-bridge ] && [ \"$3\" = --api-socket ] || exit 91\nexport {FAKE_JCODE}=1\nexport CRUISE_TEST_SOCKET=\"$4\"\nexport CRUISE_TEST_RELEASE_FILE={}\nexec {} --ignored --exact manager_fake_jcode_runtime --nocapture > {} 2>&1\n",
            shell_quote(&home.join("release-jcode")),
            shell_quote(&executable),
            shell_quote(&log)
        )
    )
    .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    fs::set_permissions(&jcode, fs::Permissions::from_mode(0o700))
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
}

fn setup_repo(home: &Path) -> std::path::PathBuf {
    let repo = home.join("repo");
    fs::create_dir(&repo).unwrap_or_else(|error| panic!("test operation failed: {error}"));
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.test"]);
    fs::write(repo.join("file"), "base\n")
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    git(&repo, &["add", "file"]);
    git(&repo, &["commit", "-qm", "base"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &sha]);
    git(
        &repo,
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example/project.git",
        ],
    );
    repo
}

fn event(value: Value) -> ApiEvent {
    serde_json::from_value(value).unwrap_or_else(|error| panic!("{error}"))
}

fn cli_fixture() -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempfile::Builder::new()
        .prefix("cm-")
        .tempdir()
        .unwrap_or_else(|error| panic!("create isolated manager CLI home: {error}"));
    install_jcode(root.path());
    let repo = setup_repo(root.path());
    (root, repo)
}

#[tokio::test]
async fn say_no_wait_prints_the_running_turn_id_and_rejects_busy() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = daemon_client();

    let accepted = ManagerCli::spawn(home, &repo, &["say", "First goal", "--no-wait"], None)
        .finish()
        .await;
    let stdout = cli_stdout(&accepted);
    let running = snapshot(&client, &origin, &token, &repo).await;
    let [turn] = transcript(&running) else {
        panic!("expected exactly one running turn: {running}");
    };
    assert_eq!(turn["role"], "user");
    assert_eq!(turn["text"], "First goal");
    assert_eq!(turn["status"], "running");
    let id = turn["id"]
        .as_str()
        .unwrap_or_else(|| panic!("missing turn ID"));
    assert!(
        !id.is_empty() && stdout.contains(id),
        "missing {id} in {stdout}"
    );

    let busy = ManagerCli::spawn(home, &repo, &["say", "Second goal", "--no-wait"], None)
        .finish()
        .await;
    let stderr = String::from_utf8_lossy(&busy.stderr);
    assert!(
        !busy.status.success() && stderr.contains("a manager conversation turn is already running"),
        "expected Busy failure, got {}: {stderr}",
        busy.status
    );
    let still_running = snapshot(&client, &origin, &token, &repo).await;
    assert_eq!(transcript(&still_running), transcript(&running));
    no_children(home, &still_running);

    fs::write(home.join("release-jcode"), "release")
        .unwrap_or_else(|error| panic!("release fake provider: {error}"));
    wait_for(&client, &origin, &token, &repo, |state| {
        transcript(state)
            .iter()
            .any(|turn| turn["id"] == id && turn["status"] == "completed")
    })
    .await;
}

#[tokio::test]
async fn say_reads_stdin_and_waits_for_the_assistant_reply() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = daemon_client();
    let mut say = ManagerCli::spawn(home, &repo, &["say"], Some("hello\n"));
    let pending = wait_for(&client, &origin, &token, &repo, |state| {
        !transcript(state).is_empty()
            || say
                .child()
                .try_wait()
                .unwrap_or_else(|error| panic!("poll say: {error}"))
                .is_some()
    })
    .await;
    if transcript(&pending).is_empty() {
        let output = say.finish().await;
        panic!("say exited before submitting stdin: {output:?}");
    }
    let [turn] = transcript(&pending) else {
        panic!("expected just the pending user turn: {pending}");
    };
    assert_eq!(turn["role"], "user");
    assert_eq!(turn["text"], "hello");
    assert_eq!(turn["status"], "running");

    // Keep the provider blocked across the planned one-second snapshot polling interval.
    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert!(
        say.child()
            .try_wait()
            .unwrap_or_else(|error| panic!("poll say: {error}"))
            .is_none(),
        "say exited while its turn was running"
    );
    fs::write(home.join("release-jcode"), "release")
        .unwrap_or_else(|error| panic!("release fake provider: {error}"));
    let stdout = cli_stdout(&say.finish().await);
    assert!(
        stdout.contains("Discussed goal"),
        "missing assistant reply: {stdout}"
    );
    let completed = snapshot(&client, &origin, &token, &repo).await;
    let [user, assistant] = transcript(&completed) else {
        panic!("expected user and assistant turns: {completed}");
    };
    assert_eq!(user["id"], turn["id"]);
    assert_eq!(user["status"], "completed");
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["text"], "Discussed goal");
    no_children(home, &completed);
}

#[tokio::test]
async fn say_ctrl_c_stops_waiting_but_the_daemon_completes_the_same_turn() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = daemon_client();
    let mut say = ManagerCli::spawn(home, &repo, &["say", "Keep working"], None);
    let pending = wait_for(&client, &origin, &token, &repo, |state| {
        !transcript(state).is_empty()
            || say
                .child()
                .try_wait()
                .unwrap_or_else(|error| panic!("poll say: {error}"))
                .is_some()
    })
    .await;
    if transcript(&pending).is_empty() {
        let output = say.finish().await;
        panic!(
            "say exited before submitting the turn: {}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let [turn] = transcript(&pending) else {
        panic!("expected one pending turn before SIGINT: {pending}");
    };
    assert_eq!(turn["role"], "user");
    assert_eq!(turn["text"], "Keep working");
    assert_eq!(turn["status"], "running");

    // Let say enter its snapshot wait loop before sending the signal.
    tokio::time::sleep(Duration::from_millis(1250)).await;
    assert!(
        say.child()
            .try_wait()
            .unwrap_or_else(|error| panic!("poll say: {error}"))
            .is_none(),
        "say exited before SIGINT"
    );
    let signal = Command::new("/bin/kill")
        .args(["-s", "INT", &say.child().id().to_string()])
        .status()
        .unwrap_or_else(|error| panic!("send SIGINT to say: {error}"));
    assert!(signal.success(), "failed to signal say: {signal}");
    let output = say.finish().await;
    let diagnostic = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.status.code().is_some(),
        "say died from SIGINT: {output:?}"
    );
    let diagnostic = diagnostic.to_ascii_lowercase();
    assert!(
        diagnostic.lines().any(|line| line.contains("turn")
            && ["continu", "running", "not cancel"]
                .iter()
                .any(|fragment| line.contains(fragment))),
        "say did not report that the turn continues: {output:?}"
    );

    let running = snapshot(&client, &origin, &token, &repo).await;
    let [user] = transcript(&running) else {
        panic!("expected one running turn after SIGINT: {running}");
    };
    assert_eq!(user["id"], turn["id"]);
    assert_eq!(user["status"], "running");

    fs::write(home.join("release-jcode"), "release")
        .unwrap_or_else(|error| panic!("release fake provider: {error}"));
    let completed = wait_for(&client, &origin, &token, &repo, |state| {
        transcript(state).len() >= 2
    })
    .await;
    let [user, assistant] = transcript(&completed) else {
        panic!("expected user and assistant turns: {completed}");
    };
    assert_eq!(user["id"], turn["id"]);
    assert_eq!(user["status"], "completed");
    assert_eq!(assistant["role"], "assistant");
    assert_eq!(assistant["text"], "Discussed goal");
}

#[tokio::test]
async fn say_stops_waiting_when_the_daemon_marks_the_turn_interrupted() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    // The daemon rejects command providers before invoking them, after accepting the turn.
    let (origin, token) = start(home, false);
    let client = daemon_client();

    let output = ManagerCli::spawn(home, &repo, &["say", "Interrupted goal"], None)
        .finish()
        .await;
    let interrupted = snapshot(&client, &origin, &token, &repo).await;
    let [user, assistant] = transcript(&interrupted) else {
        panic!("expected interrupted user and assistant turns: {interrupted}; CLI: {output:?}");
    };
    assert_eq!(user["text"], "Interrupted goal");
    assert_eq!(user["status"], "interrupted");
    assert_eq!(assistant["status"], "interrupted");
    let diagnostic = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // An interrupted turn must fail normally and show the assistant diagnostic.
    assert!(
        output.status.code().is_some_and(|code| code != 0) && diagnostic.contains("not command"),
        "missing interruption diagnostic: {output:?}"
    );
    no_children(home, &interrupted);
}

#[tokio::test]
async fn propose_prints_preview_and_revision_bound_approval_command_without_approving() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = daemon_client();
    fs::write(home.join("release-jcode"), "release")
        .unwrap_or_else(|error| panic!("release fake provider: {error}"));

    let stdout = cli_stdout(
        &ManagerCli::spawn(home, &repo, &["propose"], None)
            .finish()
            .await,
    );
    let proposed = snapshot(&client, &origin, &token, &repo).await;
    let proposal = &proposed["proposal"];
    assert_eq!(proposal["objective"], "Deliver goal");
    assert_eq!(proposal["id"], transcript(&proposed)[0]["id"]);
    assert!(stdout.contains("Non-interactive approval requires both --yes and --revision."));
    let revision = proposal["revision"]
        .as_u64()
        .unwrap_or_else(|| panic!("missing proposal revision"));
    assert!(
        stdout.contains("Deliver goal"),
        "missing proposal preview: {stdout}"
    );
    assert!(
        stdout.contains(&format!("cruise manager approve --revision {revision}")),
        "missing revision-bound approval command: {stdout}"
    );
    no_children(home, &proposed);
    cli_stdout(
        &ManagerCli::spawn(home, &repo, &["say", "/make-goal"], None)
            .finish()
            .await,
    );
    let after_say = snapshot(&client, &origin, &token, &repo).await;
    assert_eq!(&after_say["proposal"], proposal);
}

#[tokio::test]
async fn propose_logs_only_response_shape_when_json_parsing_fails() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = daemon_client();
    let release = home.join("release-jcode");
    let daemon_log = home.join("state/cruise/daemon/daemon.log");
    let marker = "invalid JSON response shape: ";

    fs::write(&release, "release").unwrap_or_else(|error| panic!("release fake provider: {error}"));
    cli_stdout(
        &ManagerCli::spawn(home, &repo, &["propose"], None)
            .finish()
            .await,
    );
    let proposed = snapshot(&client, &origin, &token, &repo).await;
    assert_eq!(proposed["proposal"]["objective"], "Deliver goal");

    let mut expected_shapes = Vec::new();
    for (fixture, expected_error, expected_shape) in [
        ("missing-branch", "invalid proposal target branch", None),
        (
            "prose",
            "invalid Manager proposal JSON",
            Some("bytes=17 start=text end=object_close fence_marker=false"),
        ),
        (
            "fenced",
            "invalid Manager proposal JSON",
            Some("bytes=35 start=fence end=fence fence_marker=true"),
        ),
        (
            "two-messages",
            "invalid Manager proposal JSON",
            // Both messages and the blank line that joins them.
            Some("bytes=44 start=text end=text fence_marker=false"),
        ),
    ] {
        fs::write(&release, fixture).unwrap_or_else(|error| panic!("set fake response: {error}"));
        let output = ManagerCli::spawn(home, &repo, &["propose"], None)
            .finish()
            .await;
        assert!(output.status.code().is_some_and(|code| code != 0));
        let cli = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(cli.contains(expected_error), "{fixture}: {cli}");
        let failed = snapshot(&client, &origin, &token, &repo).await;
        assert_eq!(failed["proposal"], proposed["proposal"]);
        assert_eq!(
            transcript(&failed).last().map(|t| &t["status"]),
            Some(&json!("interrupted"))
        );
        no_children(home, &failed);

        expected_shapes.extend(expected_shape);
        let log = fs::read_to_string(&daemon_log)
            .unwrap_or_else(|error| panic!("read isolated daemon log: {error}"));
        let shapes: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once(marker).map(|(_, shape)| shape))
            .collect();
        assert_eq!(shapes, expected_shapes, "{fixture}");
        let persisted = failed.to_string();
        assert!(!cli.contains(marker) && !persisted.contains(marker));
        for sentinel in [
            "FixturePreface",
            "FixtureFence",
            "FixtureEarlierProposal",
            "FixtureTrailingReply",
        ] {
            assert!(!log.contains(sentinel), "{fixture}: daemon log leaked text");
            assert!(!cli.contains(sentinel), "{fixture}: CLI leaked text");
            assert!(
                !persisted.contains(sentinel),
                "{fixture}: snapshot leaked text"
            );
        }
    }

    // A closing message after the proposal does not lose the proposal.
    fs::write(&release, "proposal-then-closing")
        .unwrap_or_else(|error| panic!("set fake response: {error}"));
    cli_stdout(
        &ManagerCli::spawn(home, &repo, &["propose"], None)
            .finish()
            .await,
    );
    let accepted = snapshot(&client, &origin, &token, &repo).await;
    assert_eq!(accepted["proposal"]["objective"], "FixtureEarlierProposal");
}

const PROJECTION_SECRET: &str = "fixture-secret-not-for-provider";

fn seed_projection_fixture(
    home: &Path,
    repo: &Path,
) -> (std::path::PathBuf, cruise::manager::Snapshot) {
    use std::fmt::Write as _;

    let common = repo
        .join(".git")
        .canonicalize()
        .unwrap_or_else(|error| panic!("canonical Git directory: {error}"));
    let dir = home.join("data/cruise/manager");
    fs::create_dir_all(&dir)
        .unwrap_or_else(|error| panic!("create fixture record directory: {error}"));
    let mut key = String::with_capacity(64);
    for byte in Sha256::digest(common.to_string_lossy().as_bytes()) {
        write!(key, "{byte:02x}").unwrap_or_else(|error| panic!("hash formatting: {error}"));
    }
    let record = dir.join(format!("{key}.json"));
    let mut proposal: Value = serde_json::from_str(VALID_PROPOSAL)
        .unwrap_or_else(|error| panic!("fixture proposal: {error}"));
    proposal["id"] = json!("previous-proposal");
    proposal["revision"] = json!(1);
    proposal["target_sha"] = json!(git(repo, &["rev-parse", "HEAD"]));
    proposal["workflow"] = json!("builtin:tdd");
    proposal["contract"] = json!({"anchor":repo,"origin":PROJECTION_SECRET,"forge_kind":"GitHub",
        "forge_host":"github.com","forge_repository":"example/project","workflow":{"steps":{}}});
    let goals: Vec<_> = [
        "completed",
        "paused",
        "blocked",
        "verifying",
        "awaiting_merge",
    ]
    .into_iter()
    .map(|status| {
        let mut proposal = proposal.clone();
        if status == "completed" {
            proposal["tasks"][0]["instructions"] = json!("Archived task detail. ".repeat(120));
        }
        json!({"id":status,"proposal":proposal,"status":status,"reason":"fixture history",
                "execution":{"origin":PROJECTION_SECRET,"workflow":{"steps":{}}}})
    })
    .collect();
    let stored: cruise::manager::Snapshot = serde_json::from_value(
        json!({"repository":common,"transcript":[],"proposal":proposal,"goals":goals}),
    )
    .unwrap_or_else(|error| panic!("valid Manager fixture: {error}"));
    fs::write(
        &record,
        serde_json::to_vec(&stored).unwrap_or_else(|error| panic!("serialize fixture: {error}")),
    )
    .unwrap_or_else(|error| panic!("save fixture: {error}"));
    (record, stored)
}

#[tokio::test]
async fn completed_goals_are_summarized_only_in_provider_context() {
    let (root, repo) = cli_fixture();
    let home = root.path();
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = daemon_client();
    let (record, stored) = seed_projection_fixture(home, &repo);
    fs::write(home.join("release-jcode"), "capture-context")
        .unwrap_or_else(|error| panic!("configure provider: {error}"));
    cli_stdout(
        &ManagerCli::spawn(home, &repo, &["say", "Review the Goals"], None)
            .finish()
            .await,
    );
    let after = snapshot(&client, &origin, &token, &repo).await;
    let disk: Value = serde_json::from_slice(
        &fs::read(record).unwrap_or_else(|error| panic!("read stored record: {error}")),
    )
    .unwrap_or_else(|error| panic!("parse stored record: {error}"));
    assert_eq!(disk["goals"], json!(stored.goals));
    assert_eq!(after["goals"], disk["goals"]);
    let cli: Value = serde_json::from_str(&cli_stdout(
        &ManagerCli::spawn(home, &repo, &["status", "--json"], None)
            .finish()
            .await,
    ))
    .unwrap_or_else(|error| panic!("parse CLI status: {error}"));
    assert_eq!(cli["goals"], disk["goals"]);

    let captured = fs::read_to_string(home.join("provider-context.json"))
        .unwrap_or_else(|error| panic!("read provider JSON: {error}"));
    let data: Value = serde_json::from_str(&captured)
        .unwrap_or_else(|error| panic!("parse provider JSON: {error}"));
    assert!(!captured.contains(PROJECTION_SECRET));
    assert_eq!(
        data["goals"][0],
        json!({"id":"completed","objective":"Deliver goal","status":"completed"})
    );
    let mut old = disk;
    old["transcript"] = data["transcript"].clone();
    old["proposal"]["contract"] = Value::Null;
    for goal in old["goals"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("stored goals"))
    {
        goal["proposal"]["contract"] = Value::Null;
        goal["execution"]["origin"] = Value::Null;
        goal["execution"]["workflow"] = Value::Null;
    }
    assert_eq!(
        &data["goals"]
            .as_array()
            .unwrap_or_else(|| panic!("provider goals"))[1..],
        &old["goals"]
            .as_array()
            .unwrap_or_else(|| panic!("old provider goals"))[1..]
    );
    assert_eq!(data["proposal"], old["proposal"]);
    println!(
        "completed Goal JSON: {} -> {} bytes; full provider STATE JSON: {} -> {} bytes",
        old["goals"][0].to_string().len(),
        data["goals"][0].to_string().len(),
        old.to_string().len(),
        captured.len()
    );
}

fn send_fake_reply(socket: &mut UnixStream, session_id: &str, fixture: &str, proposal: bool) {
    if proposal && let Some(draft) = manager_images::fake_proposal(fixture, VALID_PROPOSAL) {
        send_fake_text(socket, session_id, &[&draft]);
        return;
    }
    let alternate = match fixture {
        "missing-branch" => {
            VALID_PROPOSAL.replace(r#""target_branch":"main""#, r#""target_branch":"""#)
        }
        "proposal-then-closing" => VALID_PROPOSAL.replace("Deliver goal", "FixtureEarlierProposal"),
        _ => String::new(),
    };
    let invalid_target = [alternate.as_str()];
    let then_closing = [alternate.as_str(), "FixtureTrailingReply"];
    let outputs: &[&str] = if proposal {
        match fixture {
            "missing-branch" => &invalid_target,
            "prose" => &[" \nFixturePreface\n{}\r\n "],
            "fenced" => &["```json\n{\"note\":\"FixtureFence\"}\n```"],
            "two-messages" => &["FixtureEarlierProposal", "FixtureTrailingReply"],
            "proposal-then-closing" => &then_closing,
            _ => &[VALID_PROPOSAL],
        }
    } else {
        &["Discussed goal"]
    };
    send_fake_text(socket, session_id, outputs);
}

fn send_fake_text(socket: &mut UnixStream, session_id: &str, outputs: &[&str]) {
    let events = std::iter::once(json!({"ev":"message_accepted","session_id":session_id}))
        .chain(outputs.iter().flat_map(|output| {
            [
                json!({"ev":"text_delta","session_id":session_id,"text":output}),
                json!({"ev":"text_done","session_id":session_id}),
            ]
        }))
        .chain(std::iter::once(
            json!({"ev":"turn_done","session_id":session_id}),
        ));
    for value in events {
        write_frame(
            socket,
            &ServerFrame {
                v: API_VERSION_MAJOR,
                reply_to: None,
                event: event(value),
            },
        )
        .unwrap_or_else(|error| panic!("write fake Jcode event: {error}"));
    }
}

#[test]
#[ignore = "subprocess-only fake jcode runtime"]
fn manager_fake_jcode_runtime() {
    if std::env::var(FAKE_JCODE).as_deref() != Ok("1") {
        return;
    }
    let listener = UnixListener::bind(
        std::env::var_os("CRUISE_TEST_SOCKET").unwrap_or_else(|| panic!("missing API socket")),
    )
    .unwrap_or_else(|error| panic!("bind fake Jcode socket: {error}"));
    listener
        .set_nonblocking(false)
        .unwrap_or_else(|error| panic!("configure fake Jcode socket: {error}"));
    let (mut socket, _) = listener
        .accept()
        .unwrap_or_else(|error| panic!("accept fake Jcode connection: {error}"));
    socket
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap_or_else(|error| panic!("set fake Jcode read timeout: {error}"));
    socket
        .set_write_timeout(Some(Duration::from_secs(15)))
        .unwrap_or_else(|error| panic!("set fake Jcode write timeout: {error}"));
    let mut reader = BufReader::new(
        socket
            .try_clone()
            .unwrap_or_else(|error| panic!("clone fake Jcode socket: {error}")),
    );
    while let Ok(frame) = read_frame::<_, ClientFrame>(&mut reader) {
        let serialized = serde_json::to_string(&frame.request)
            .unwrap_or_else(|error| panic!("serialize fake Jcode request: {error}"));
        if let ApiRequest::SendMessage { session_id, .. } = &frame.request {
            let release_file = std::env::var_os("CRUISE_TEST_RELEASE_FILE")
                .unwrap_or_else(|| panic!("missing fake Jcode release file"));
            let release_path = Path::new(&release_file);
            let deadline = Instant::now() + Duration::from_secs(15);
            while !release_path.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                release_path.exists(),
                "timed out waiting to release fake Jcode"
            );
            let fixture = fs::read_to_string(release_path)
                .unwrap_or_else(|error| panic!("read fake response fixture: {error}"));
            if fixture == "capture-context" {
                let request: Value = serde_json::from_str(&serialized)
                    .unwrap_or_else(|error| panic!("parse SDK request: {error}"));
                let text = request
                    .as_object()
                    .unwrap_or_else(|| panic!("SDK request map"))
                    .values()
                    .filter_map(Value::as_str)
                    .find_map(|value| value.split_once("\n\nSTATE JSON:\n"))
                    .unwrap_or_else(|| panic!("SDK received Manager state"))
                    .1;
                let (context, _) = text
                    .split_once("\n\n")
                    .unwrap_or_else(|| panic!("state before instruction"));
                fs::write(
                    release_path.with_file_name("provider-context.json"),
                    context,
                )
                .unwrap_or_else(|error| panic!("save fake provider evidence: {error}"));
            } else if fixture == "capture-image" {
                manager_images::capture_image(release_path, &serialized);
            }
            let proposal = serialized.contains("Create a proposal for human review");
            send_fake_reply(&mut socket, session_id, &fixture, proposal);
            continue;
        }
        let reply = match &frame.request {
            ApiRequest::Ping => ApiEvent::Pong,
            ApiRequest::Hello { .. } => event(json!({
                "ev":"hello_ok",
                "version":API_VERSION_MAJOR,
                "server":"fake-jcode/0.99.0",
                "capabilities":["sessions","session_tools","runtime_commands"]
            })),
            ApiRequest::CreateSession { .. } => event(json!({
                "ev":"attached",
                "session":{"session_id":"manager-fixture","status":"idle","saved":false,"user_connected":false,"archived":false}
            })),
            ApiRequest::GetRuntimeInfo { session_id } => event(json!({
                "ev":"runtime_info",
                "session_id":session_id,
                "routes":[{"model":"model","provider":"fixture","api_method":"openai-compatible:fixture-route","available":true,"detail":"test route"}]
            })),
            ApiRequest::ConfigureTools { .. }
            | ApiRequest::SetModel { .. }
            | ApiRequest::SetReasoningEffort { .. } => ApiEvent::Ok,
            other => panic!("unexpected fake Jcode request: {other:?}"),
        };
        write_frame(
            &mut socket,
            &ServerFrame {
                v: API_VERSION_MAJOR,
                reply_to: Some(frame.id),
                event: reply,
            },
        )
        .unwrap_or_else(|error| panic!("write fake Jcode response: {error}"));
    }
}

#[tokio::test]
async fn conversation_and_preview_survive_disconnect_and_restart_and_command_is_rejected() {
    let root = tempfile::Builder::new()
        .prefix("cm-")
        .tempdir()
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let home = root.path();
    install_jcode(home);
    let repo = setup_repo(home);
    let forbidden = home.join("forbidden-command");
    fs::write(&forbidden, "#!/bin/sh\ntouch \"$HOME/command-ran\"\n")
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    fs::set_permissions(&forbidden, fs::Permissions::from_mode(0o700))
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let _stop = Stop(home);
    let (origin, token) = start(home, true);
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let turn = action(
        &client,
        &origin,
        &token,
        &repo,
        json!({"type":"message","text":"Plan a goal"}),
    )
    .await;
    drop(client);
    fs::write(home.join("release-jcode"), "release")
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap_or_else(|error| panic!("test operation failed: {error}"));
    let completed_snapshot = wait_for(&client, &origin, &token, &repo, |snapshot| {
        snapshot["transcript"]
            .as_array()
            .unwrap_or_else(|| panic!("expected array"))
            .iter()
            .any(|turn| turn["text"] == "Discussed goal")
    })
    .await;
    assert!(
        completed_snapshot["transcript"]
            .as_array()
            .unwrap_or_else(|| panic!("expected array"))
            .iter()
            .any(|entry| entry["id"] == turn["id"] && entry["status"] == "completed")
    );
    no_children(home, &completed_snapshot);
    action(&client, &origin, &token, &repo, json!({"type":"propose"})).await;
    let proposed_snapshot = wait_for(&client, &origin, &token, &repo, |snapshot| {
        snapshot["proposal"].is_object()
    })
    .await;
    let proposal = proposed_snapshot["proposal"].clone();
    no_children(home, &proposed_snapshot);
    let out = command(home, true, &["daemon", "stop", "--force"]);
    assert!(
        out.status.success(),
        "stop: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (origin, token) = start(home, false);
    let snapshot = snapshot(&client, &origin, &token, &repo).await;
    assert_eq!(snapshot["proposal"], proposal);
    assert!(
        snapshot["transcript"]
            .as_array()
            .unwrap_or_else(|| panic!("expected array"))
            .iter()
            .any(|entry| entry["id"] == turn["id"] && entry["status"] == "completed")
    );
    no_children(home, &snapshot);
    action(
        &client,
        &origin,
        &token,
        &repo,
        json!({"type":"message","text":"Must not execute command"}),
    )
    .await;
    let snapshot = wait_for(&client, &origin, &token, &repo, |snapshot| {
        snapshot["transcript"]
            .as_array()
            .unwrap_or_else(|| panic!("expected array"))
            .iter()
            .any(|turn| turn["text"].as_str().unwrap_or("").contains("not command"))
    })
    .await;
    assert_eq!(snapshot["proposal"], proposal);
    no_children(home, &snapshot);
    assert!(!home.join("command-ran").exists());
}
