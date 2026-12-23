//! End-to-end lifecycle checks against the real CLI, with an isolated state directory.
#[path = "support/environment.rs"]
mod environment;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use cruise::session::{SessionManager, SessionPhase, SessionState};
use cruise::session_config::SessionConfigRef;
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Harness {
    home: TempDir,
}

impl Harness {
    fn new() -> TestResult<Self> {
        Ok(Self {
            home: TempDir::new()?,
        })
    }

    fn command(&self) -> Command {
        let home = self.home.path();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_cruise"));
        cmd.current_dir(home)
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_STATE_HOME", home.join("state"))
            .env("GIT_CONFIG_COUNT", "0")
            .env("CRUISE_DISABLE_NOTIFICATIONS", "1")
            .env_remove("HERDR_ENV")
            .env_remove("CRUISE_CONFIG")
            .env_remove("CRUISE_MODEL")
            .env_remove("CRUISE_PLAN_MODEL")
            .env_remove("CRUISE_SDK")
            .env_remove("CRUISE_LANGUAGE_PR")
            .env_remove("CRUISE_LANGUAGE_PLAN")
            .env_remove("CRUISE_CLEANUP_AFTER_PR")
            .env_remove("CRUISE_INTERACTIVE_PLANNING")
            .env_remove("CRUISE_FORCE_EXEC")
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> std::io::Result<Output> {
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut child = self
            .command()
            .args(args)
            .stdout(Stdio::from(stdout.try_clone()?))
            .stderr(Stdio::from(stderr.try_clone()?))
            .spawn()?;
        let status = wait_for_child(&mut child, &format!("cruise {args:?}"))?;
        stdout.seek(SeekFrom::Start(0))?;
        stderr.seek(SeekFrom::Start(0))?;
        let mut stdout_bytes = Vec::new();
        let mut stderr_bytes = Vec::new();
        stdout.read_to_end(&mut stdout_bytes)?;
        stderr.read_to_end(&mut stderr_bytes)?;
        Ok(Output {
            status,
            stdout: stdout_bytes,
            stderr: stderr_bytes,
        })
    }

    fn success(&self, args: &[&str]) -> TestResult<Output> {
        let output = self.run(args)?;
        assert!(
            output.status.success(),
            "{args:?}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output)
    }

    fn record_path(&self) -> PathBuf {
        self.home.path().join("state/cruise/daemon/instance.json")
    }

    fn record(&self) -> TestResult<Value> {
        Ok(serde_json::from_slice(&std::fs::read(self.record_path())?)?)
    }

    fn start(&self) -> TestResult<(Value, String)> {
        self.success(&["daemon", "start", "--port", "0"])?;
        Ok((self.record()?, self.login_url()?))
    }

    fn login_url(&self) -> TestResult<String> {
        let output = self.success(&["webui"])?;
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn log(&self) -> TestResult<String> {
        Ok(std::fs::read_to_string(
            self.record_path().with_file_name("daemon.log"),
        )?)
    }

    fn status(&self) -> TestResult<Value> {
        let output = self.success(&["daemon", "status", "--json"])?;
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

fn wait_for_child(
    child: &mut Child,
    description: &str,
) -> std::io::Result<std::process::ExitStatus> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let timeout = std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{description} did not exit within 30 seconds"),
            );
            if let Err(kill_error) = child.kill()
                && child.try_wait()?.is_none()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("{timeout}; failed to kill child: {kill_error}"),
                ));
            }
            let kill_deadline = Instant::now() + Duration::from_secs(5);
            while child.try_wait()?.is_none() {
                if Instant::now() >= kill_deadline {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        format!("{timeout}; child did not exit after being killed"),
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            return Err(timeout);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        // Stop even when an assertion panics, so a detached daemon does not leak.
        let _ = self.run(&["daemon", "stop", "--force"]);
    }
}

fn request(port: u16, path: &str, cookie: Option<&str>) -> TestResult<String> {
    let mut socket = TcpStream::connect(("127.0.0.1", port))?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let cookie = cookie.map_or_else(String::new, |cookie| format!("Cookie: {cookie}\r\n"));
    write!(
        socket,
        "GET {path} HTTP/1.1\r\nHost: localhost\r\n{cookie}Connection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    socket.read_to_string(&mut response)?;
    Ok(response)
}

fn login(port: u16, login_url: &str) -> TestResult<String> {
    let path = login_url
        .split_once("://")
        .and_then(|(_, authority_and_path)| {
            authority_and_path
                .find('/')
                .map(|index| &authority_and_path[index..])
        })
        .ok_or("invalid daemon login URL")?;
    assert!(path.starts_with("/login?nonce="), "{path}");
    let response = request(port, path, None)?;
    assert_eq!(response_status(&response)?, 303, "{response}");
    let cookie_header = response
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("set-cookie:"))
        .ok_or("WebUI login did not set a cookie")?;
    let cookie = cookie_header
        .split_once(':')
        .ok_or("invalid Set-Cookie header")?
        .1
        .trim()
        .split(';')
        .next()
        .ok_or("empty Set-Cookie header")?;
    assert!(cookie.starts_with("cruise_webui="), "{cookie_header}");
    Ok(cookie.to_string())
}

fn response_status(response: &str) -> TestResult<u16> {
    Ok(response
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or("missing HTTP status")?
        .parse()?)
}

#[test]
fn start_status_stop_round_trip() -> TestResult {
    let h = Harness::new()?;
    let (record, login_url) = h.start()?;
    let port = u16::try_from(record["port"].as_u64().ok_or("missing port")?)?;
    let cookie = login(port, &login_url)?;
    let session_id = cookie
        .strip_prefix("cruise_webui=")
        .ok_or("invalid WebUI session cookie")?;
    let token = record["token"].as_str().ok_or("missing API token")?;
    assert_ne!(session_id, token);
    let response = request(port, "/", Some(&cookie))?;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response
            .to_ascii_lowercase()
            .contains("cache-control: no-store"),
        "{response}"
    );
    let status = h.status()?;
    assert_eq!(status["running"], true);
    assert_eq!(status["mode"], "daemon");
    assert_eq!(status["pid"], record["pid"]);
    assert!(h.record_path().exists());
    h.success(&["daemon", "stop"])?;
    assert!(!h.record_path().exists());
    assert_eq!(h.run(&["daemon", "status"])?.status.code(), Some(1));
    assert!(
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(1)).is_err()
    );
    Ok(())
}

#[test]
fn daemon_process_cwd_is_outside_home_and_data_dirs() -> TestResult {
    let h = Harness::new()?;
    let (record, _) = h.start()?;
    let working_dir = PathBuf::from(
        record["working_dir"]
            .as_str()
            .ok_or("daemon record is missing working_dir")?,
    );
    assert!(working_dir.is_absolute());
    assert!(
        !working_dir.starts_with(h.home.path()),
        "daemon cwd must not remain inside HOME: {}",
        working_dir.display()
    );
    assert!(
        !working_dir.starts_with(h.home.path().join("data")),
        "daemon cwd must not remain inside XDG_DATA_HOME: {}",
        working_dir.display()
    );
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_detached_daemon_survives_start_command_exit() -> TestResult {
    let h = Harness::new()?;
    let (started, login_url) = h.start()?;
    let status = h.status()?;
    assert_eq!(status["running"], true);
    assert_eq!(status["pid"], started["pid"]);
    let port = u16::try_from(started["port"].as_u64().ok_or("missing port")?)?;
    let cookie = login(port, &login_url)?;
    assert!(request(port, "/", Some(&cookie))?.starts_with("HTTP/1.1 200"));
    h.success(&["daemon", "stop"])?;
    Ok(())
}

#[cfg(windows)]
#[test]
fn windows_start_closes_captured_output_while_daemon_remains_running() -> TestResult {
    let h = Harness::new()?;
    let mut command = h.command();
    command.args(["daemon", "start", "--port", "0"]);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(command.output());
    });
    let output = match rx.recv_timeout(Duration::from_secs(30)) {
        Ok(output) => output?,
        Err(_) => {
            let _ = h.run(&["daemon", "stop", "--force"]);
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "daemon start did not close captured output within 30 seconds",
            )
            .into());
        }
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("daemon started in background"));
    assert_eq!(h.status()?["running"], true);
    h.success(&["daemon", "stop"])?;
    Ok(())
}

#[test]
fn repeated_start_and_foreground_exclusivity() -> TestResult {
    let h = Harness::new()?;
    let (original, _) = h.start()?;
    let again = h.success(&["daemon", "start"])?;
    assert!(String::from_utf8_lossy(&again.stdout).contains(&original["pid"].to_string()));
    assert_eq!(h.record()?["pid"], original["pid"]);
    let foreground = h.run(&["daemon", "serve", "--port", "0"])?;
    assert!(!foreground.status.success());
    assert!(
        String::from_utf8_lossy(&foreground.stderr)
            .to_ascii_lowercase()
            .contains("already running")
    );
    let conflict = h.run(&["daemon", "start", "--port", "1"])?;
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("restart"));
    assert_eq!(h.record()?["pid"], original["pid"]);
    Ok(())
}

#[test]
fn invalid_live_record_blocks_new_servers() -> TestResult {
    let h = Harness::new()?;
    let (original, _) = h.start()?;
    let original_bytes = std::fs::read(h.record_path())?;
    // Reserve a port for the refused attempts. Probing it with a connect
    // afterwards would race any other test that binds an ephemeral port in
    // between, so the record and exit status below carry the evidence.
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut unsupported = original.clone();
    unsupported["schema_version"] = 999.into();
    for invalid in [b"{broken".to_vec(), unsupported.to_string().into_bytes()] {
        std::fs::write(h.record_path(), &invalid)?;
        let daemon = h.run(&["daemon", "start", "--port", &port.to_string()])?;
        let after_daemon = std::fs::read(h.record_path())?;
        let foreground = h.run(&["daemon", "serve", "--port", &port.to_string()])?;
        let after_foreground = std::fs::read(h.record_path())?;
        std::fs::write(h.record_path(), &original_bytes)?;
        for output in [daemon, foreground] {
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("verify no daemon is running")
            );
        }
        assert_eq!(after_daemon, invalid);
        assert_eq!(after_foreground, invalid);
        assert_eq!(h.status()?["pid"], original["pid"]);
    }
    Ok(())
}

#[test]
fn restart_replaces_process_and_reuses_port() -> TestResult {
    let h = Harness::new()?;
    let (before, _) = h.start()?;
    h.success(&["daemon", "restart"])?;
    let after = h.record()?;
    assert_ne!(before["pid"], after["pid"]);
    assert_eq!(before["port"], after["port"]);
    assert_eq!(h.status()?["pid"], after["pid"]);
    Ok(())
}

/// Checks that the daemon got the environment of `launcher` without the agent host's markers.
fn assert_environment_without_session_markers(h: &Harness, launcher: &Command) -> TestResult {
    let pid = u32::try_from(h.record()?["pid"].as_u64().ok_or("missing pid")?)?;
    let environ = environment::of_process(pid)?;
    for marker in ["ORCA_PROVIDER_TREE=", "ORCA_AGENT_SESSION_"] {
        assert!(
            !environ.iter().any(|entry| entry.starts_with(marker)),
            "the daemon inherited {marker}"
        );
    }
    let mut expected: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    for (name, value) in launcher.get_envs() {
        match value {
            Some(value) => expected.insert(name.to_owned(), value.to_owned()),
            None => expected.remove(name),
        };
    }
    for (name, value) in expected {
        let name = name.to_string_lossy();
        // Windows keeps the current directory of each drive in variables like `=C:`.
        if name == "ORCA_PROVIDER_TREE"
            || name.starts_with("ORCA_AGENT_SESSION_")
            || name.starts_with('=')
        {
            continue;
        }
        assert!(
            environ.contains(&format!("{name}={}", value.to_string_lossy())),
            "the daemon did not get {name} unchanged"
        );
    }
    Ok(())
}

#[test]
fn daemon_environment_lacks_only_the_agent_session_markers() -> TestResult {
    let h = Harness::new()?;
    let run = |args: &[&str]| -> TestResult {
        let mut launcher = h.command();
        launcher.args(args).envs([
            ("ORCA_PROVIDER_TREE", "tree"),
            ("ORCA_AGENT_SESSION_ID", "session"),
            ("ORCA_AGENT_SESSION_TOKEN", "token"),
            // Everything below must reach the daemon.
            ("ORCA_AGENT_SESSION", "not a marker"),
            ("ORCA_TERMINAL_HANDLE", "terminal"),
            ("CRUISE_DAEMON_PORT", "0"),
            ("CRUISE_COMMIT_COAUTHOR_NAME", "Co Author"),
            ("ANTHROPIC_API_KEY", "test-key"),
            ("OTEL_SERVICE_NAME", "cruise-test"),
        ]);
        let output = launcher.output()?;
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_environment_without_session_markers(&h, &launcher)
    };
    run(&["daemon", "start"])?;
    let started = h.record()?;
    run(&["daemon", "restart"])?;
    assert_ne!(h.record()?["instance_id"], started["instance_id"]);
    h.success(&["daemon", "stop"])?;
    // A client command starts the daemon by itself.
    run(&["list", "--json"])
}

/// `2026-12-22T01:02:03Z [PID 42] cruise daemon ...`
fn is_stamped(line: &str) -> bool {
    let Some((time, rest)) = line.split_once(" [PID ") else {
        return false;
    };
    time.len() == 20
        && time.ends_with('Z')
        && rest
            .split_once("] cruise daemon")
            .is_some_and(|(pid, _)| pid.parse::<u32>().is_ok())
}

fn assert_points_to_webui(output: &Output) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Run `cruise webui` to show the WebUI login URL."),
        "{stdout}"
    );
    assert!(!stdout.contains("nonce"), "{stdout}");
    assert!(!stderr.contains("nonce"), "{stderr}");
}

#[test]
fn start_and_restart_point_to_webui_instead_of_printing_the_login_url() -> TestResult {
    let h = Harness::new()?;
    for args in [
        &["daemon", "start", "--port", "0"][..],
        &["daemon", "start"], // already running
        &["daemon", "restart"],
    ] {
        assert_points_to_webui(&h.success(args)?);
    }
    let port = u16::try_from(h.record()?["port"].as_u64().ok_or("missing port")?)?;
    login(port, &h.login_url()?)?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn start_with_open_passes_a_working_login_url_only_to_the_browser() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let h = Harness::new()?;
    let bin = h.home.path().join("bin");
    let opened = h.home.path().join("opened.html");
    std::fs::create_dir(&bin)?;
    let xdg_open = bin.join("xdg-open");
    std::fs::write(
        &xdg_open,
        "#!/bin/sh\ncp \"$1\" \"$HOME/opened.tmp\" && rm \"$1\" && mv \"$HOME/opened.tmp\" \"$HOME/opened.html\"\n",
    )?;
    std::fs::set_permissions(&xdg_open, std::fs::Permissions::from_mode(0o755))?;
    let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;
    let output = h
        .command()
        .env("PATH", path)
        .args(["daemon", "start", "--port", "0", "--open"])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    assert_points_to_webui(&output);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !opened.exists() {
        assert!(Instant::now() < deadline, "the browser was not opened");
        std::thread::sleep(Duration::from_millis(20));
    }
    let html = std::fs::read_to_string(opened)?;
    let login_url = html
        .split_once("url=")
        .and_then(|(_, rest)| rest.split_once('"'))
        .ok_or("the browser got no login URL")?
        .0;
    let port = u16::try_from(h.record()?["port"].as_u64().ok_or("missing port")?)?;
    login(port, login_url)?;
    Ok(())
}

#[test]
fn detached_daemon_log_never_contains_the_login_url() -> TestResult {
    let h = Harness::new()?;
    let (record, login_url) = h.start()?;
    let port = u16::try_from(record["port"].as_u64().ok_or("missing port")?)?;
    login(port, &login_url)?;
    h.success(&["daemon", "stop"])?;
    // The log is complete once the daemon has stopped.
    let log = h.log()?;
    assert!(log.contains("listening on"), "{log}");
    assert!(log.contains("stopped"), "{log}");
    assert!(!log.contains("login?nonce="), "{log}");
    Ok(())
}

#[test]
fn log_lines_of_a_regular_stop_have_time_pid_and_cause() -> TestResult {
    let h = Harness::new()?;
    let (record, _) = h.start()?;
    h.success(&["daemon", "stop"])?;
    let log = h.log()?;
    let pid = format!("[PID {}]", record["pid"]);
    for text in [
        "listening on",
        "shutting down after an API request",
        "stopped",
    ] {
        assert!(
            log.lines()
                .any(|line| is_stamped(line) && line.contains(&pid) && line.contains(text)),
            "{text}: {log}"
        );
    }
    assert!(
        !log.contains("ended without completing its shutdown"),
        "{log}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn hangup_and_quit_signals_shut_down_and_are_logged() -> TestResult {
    for signal in ["HUP", "QUIT"] {
        let h = Harness::new()?;
        let (record, _) = h.start()?;
        let sent = Command::new("kill")
            .args([&format!("-{signal}"), &record["pid"].to_string()])
            .status()?;
        assert!(sent.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        while h.record_path().exists() {
            assert!(Instant::now() < deadline, "SIG{signal} did not shut down");
            std::thread::sleep(Duration::from_millis(20));
        }
        let log = h.log()?;
        let cause = format!("shutting down after SIG{signal}");
        assert!(
            log.lines()
                .any(|line| is_stamped(line) && line.contains(&cause)),
            "{log}"
        );
    }
    Ok(())
}

/// Start a run that lasts until the daemon stops, and wait until its step executes.
#[cfg(unix)]
fn start_long_run(h: &Harness) -> TestResult<Child> {
    let marker = h.home.path().join("running");
    let repo = h.home.path().join("repo");
    std::fs::create_dir(&repo)?;
    for args in [
        &["init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "base",
        ][..],
    ] {
        assert!(
            Command::new("git")
                .current_dir(&repo)
                .args(args)
                .status()?
                .success()
        );
    }
    std::fs::write(
        repo.join("long.yaml"),
        format!(
            "command: [cat]\nsteps:\n  long:\n    command: \"touch '{}'; exec sleep 120\"\n",
            marker.display()
        ),
    )?;
    let client = h
        .command()
        .current_dir(&repo)
        .args(["exec", "--config", "long.yaml"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "the step did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(client)
}

#[cfg(unix)]
#[test]
fn restart_refuses_to_interrupt_work_without_force() -> TestResult {
    let h = Harness::new()?;
    let (before, _) = h.start()?;
    let mut client = start_long_run(&h)?;

    let output = h.run(&["daemon", "restart"])?;
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{output:?}");
    let session = SessionManager::new(h.home.path().join("data/cruise"))
        .list()?
        .first()
        .ok_or("missing session")?
        .id
        .clone();
    for text in [&format!("run {session}"), "cruise daemon restart --force"] {
        assert!(error.contains(text), "{text}: {error}");
    }
    assert_eq!(h.record()?, before);
    assert_eq!(h.status()?["pid"], before["pid"]);
    assert!(client.try_wait()?.is_none(), "the run was interrupted");

    h.success(&["daemon", "restart", "--force"])?;
    assert_ne!(h.record()?["pid"], before["pid"]);
    wait_for_child(&mut client, "interrupted exec client")?;
    Ok(())
}

#[test]
fn restart_refuses_when_the_live_daemon_status_is_unreadable() -> TestResult {
    let h = Harness::new()?;
    let (before, _) = h.start()?;
    // The daemon rejects this token, so its work cannot be determined.
    let mut unreadable = before.clone();
    unreadable["token"] = Value::from("not-the-token");
    std::fs::write(h.record_path(), serde_json::to_vec(&unreadable)?)?;
    let output = h.run(&["daemon", "restart"])?;
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        error.contains("status") && error.contains("cruise daemon restart --force"),
        "{error}"
    );
    std::fs::write(h.record_path(), serde_json::to_vec(&before)?)?;
    assert_eq!(h.status()?["pid"], before["pid"]);
    assert_eq!(h.log()?.matches("shutting down").count(), 0);
    Ok(())
}

/// Several clients that lost the same daemon ask for a restart at the same moment.
#[test]
fn concurrent_restarts_replace_the_daemon_once() -> TestResult {
    use fs2::FileExt as _;
    for flags in [&[][..], &["--force"][..]] {
        let h = Harness::new()?;
        let (before, _) = h.start()?;
        // A daemon that has been running for a while, not one a command just started.
        let mut aged = before.clone();
        aged["started_at"] = Value::from(before["started_at"].as_u64().ok_or("start")? - 3600);
        std::fs::write(h.record_path(), serde_json::to_vec(&aged)?)?;
        let lock = std::fs::File::open(h.record_path().with_file_name("instance.lock"))?;
        lock.lock_exclusive()?;
        let mut clients = Vec::new();
        for _ in 0..3 {
            let client = h
                .command()
                .args(["daemon", "restart"])
                .args(flags)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            clients.push(client);
        }
        std::thread::sleep(Duration::from_secs(2));
        fs2::FileExt::unlock(&lock)?;
        let mut started = 0;
        for client in clients {
            let output = client.wait_with_output()?;
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            if text.contains("started in background") {
                started += 1;
            } else {
                assert!(text.contains("not restarting it again"), "{text}");
            }
        }
        assert_eq!(started, 1);
        assert_ne!(h.record()?["pid"], before["pid"]);
        assert_eq!(h.status()?["running"], true);
        assert_eq!(h.log()?.matches("shutting down").count(), 1);
    }
    Ok(())
}

/// The other command published its daemon already but has not finished yet.
#[test]
fn restart_keeps_a_daemon_that_the_lock_holder_just_started() -> TestResult {
    use fs2::FileExt as _;
    let h = Harness::new()?;
    let (before, _) = h.start()?;
    let lock = std::fs::File::open(h.record_path().with_file_name("instance.lock"))?;
    lock.lock_exclusive()?;
    let client = h
        .command()
        .args(["daemon", "restart"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    std::thread::sleep(Duration::from_secs(2));
    fs2::FileExt::unlock(&lock)?;
    let output = client.wait_with_output()?;
    assert!(output.status.success(), "{output:?}");
    assert_eq!(h.record()?["pid"], before["pid"]);
    Ok(())
}

#[test]
fn occupied_port_fails_without_publishing_record() -> TestResult {
    let h = Harness::new()?;
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let port = listener.local_addr()?.port().to_string();
    let output = h.run(&["daemon", "start", "--port", &port])?;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("failed to bind"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!h.record_path().exists());
    Ok(())
}

#[test]
fn stop_when_not_running_is_successful() -> TestResult {
    let h = Harness::new()?;
    let output = h.success(&["daemon", "stop"])?;
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .to_ascii_lowercase()
            .contains("not running")
    );
    assert_eq!(h.run(&["daemon", "status"])?.status.code(), Some(1));
    Ok(())
}

#[cfg(unix)]
#[test]
fn killed_daemon_is_reported_stale_and_replaced() -> TestResult {
    let h = Harness::new()?;
    let (original, _) = h.start()?;
    let pid = original["pid"].as_u64().ok_or("missing pid")?.to_string();
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid])
            .status()?
            .success()
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let output = h.run(&["daemon", "status", "--json"])?;
        if !output.status.success() {
            let status: Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(status["running"], false);
            assert_eq!(status["stale"], true);
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "killed daemon remained live"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        h.record_path().exists(),
        "status must not remove stale records"
    );
    h.success(&["daemon", "start", "--port", "0"])?;
    assert_ne!(h.record()?["instance_id"], original["instance_id"]);
    // The killed process could not log anything, so its successor does.
    let log = h.log()?;
    assert!(
        log.lines().any(|line| is_stamped(line)
            && line.contains(&format!("PID {pid}"))
            && line.contains("ended without completing its shutdown")),
        "{log}"
    );
    Ok(())
}

#[test]
fn stale_record_is_replaced_by_start() -> TestResult {
    let h = Harness::new()?;
    let mut exited = Command::new(env!("CARGO_BIN_EXE_cruise"))
        .arg("--version")
        .stdout(Stdio::null())
        .spawn()?;
    let dead_pid = exited.id();
    wait_for_child(&mut exited, "cruise --version")?;
    let dir = h
        .record_path()
        .parent()
        .ok_or("record path has no parent")?
        .to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let stale = serde_json::json!({
        "schema_version": 1,
        "instance_id": "stale-instance",
        "mode": "daemon",
        "pid": dead_pid,
        "process_started_at": 1_767_000_000u64,
        "host": "127.0.0.1",
        "port": 8484,
        "origin": "http://127.0.0.1:8484/",
        "token": "0".repeat(64),
        "version": "0.0.0",
        "executable": "/nonexistent/cruise",
        "working_dir": "/",
        "log_path": null,
        "started_at": 1_767_000_000u64,
    });
    std::fs::write(h.record_path(), stale.to_string())?;
    let status = h.run(&["daemon", "status"])?;
    assert_eq!(status.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&status.stdout).contains("stale"),
        "{}",
        String::from_utf8_lossy(&status.stdout)
    );
    let (record, _) = h.start()?;
    assert_ne!(record["instance_id"], "stale-instance");
    assert_ne!(
        record["pid"].as_u64().ok_or("missing pid")?,
        u64::from(dead_pid)
    );
    assert_eq!(h.status()?["running"], true);
    // On Windows the process object stays openable while this handle is held,
    // even though wait() has confirmed that the process exited.
    drop(exited);
    Ok(())
}

#[test]
fn start_and_stop_leave_planned_sessions_untouched() -> TestResult {
    let h = Harness::new()?;
    let manager = SessionManager::new(h.home.path().join("data/cruise"));
    let mut session = SessionState::new(
        "20261105000000".into(),
        h.home.path().to_path_buf(),
        SessionConfigRef::File {
            path: h.home.path().join("workflow.yaml"),
        },
        "planned task".into(),
    );
    session.phase = SessionPhase::Planned;
    manager.create(&session)?;
    h.start()?;
    h.success(&["daemon", "restart"])?;
    let restarted = manager.load("20261105000000")?;
    assert_eq!(restarted.phase, SessionPhase::Planned);
    assert_eq!(restarted.runner_pid, None);
    assert_eq!(restarted.runner_started_at, None);
    h.success(&["daemon", "stop"])?;
    let loaded = manager.load("20261105000000")?;
    assert_eq!(loaded.phase, SessionPhase::Planned);
    assert_eq!(loaded.runner_pid, None);
    assert_eq!(loaded.runner_started_at, None);
    Ok(())
}
