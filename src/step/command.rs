use std::collections::HashMap;
use std::time::{Duration, Instant};

use command_group::{AsyncCommandGroup as _, AsyncGroupChild};
use opentelemetry::trace::FutureExt as OtelFutureExt;
#[cfg(unix)]
use std::os::unix::process::ExitStatusExt;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::error::{CruiseError, Result};

pub(crate) type StepLogCallback<'a> = dyn Fn(&str, &str) + Send + Sync + 'a;

/// Result of executing a command step.
#[derive(Debug, Clone)]
pub struct CommandResult {
    pub success: bool,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

/// Execute commands sequentially, stopping on failure or cancellation.
pub(crate) async fn run_commands<S: std::hash::BuildHasher>(
    cmds: &[String],
    max_retries: usize,
    env: &HashMap<String, String, S>,
    cwd: Option<&std::path::Path>,
    timeout: Option<Duration>,
    on_step_log: Option<&StepLogCallback<'_>>,
    cancel_token: Option<&crate::cancellation::CancellationToken>,
) -> Result<CommandResult> {
    let mut last_result = CommandResult {
        success: true,
        stderr: String::new(),
        exit_code: None,
        signal: None,
    };
    for cmd in cmds {
        last_result = run_command(
            cmd,
            max_retries,
            env,
            cwd,
            timeout,
            on_step_log,
            cancel_token,
        )
        .await?;
        if !last_result.success {
            return Ok(last_result);
        }
    }
    Ok(last_result)
}

/// Execute one shell command with optional logging, retry, and cancellation.
async fn run_command<S: std::hash::BuildHasher>(
    cmd: &str,
    max_retries: usize,
    env: &HashMap<String, String, S>,
    cwd: Option<&std::path::Path>,
    timeout: Option<Duration>,
    on_step_log: Option<&StepLogCallback<'_>>,
    cancel_token: Option<&crate::cancellation::CancellationToken>,
) -> Result<CommandResult> {
    let mut attempts = 0;
    loop {
        let attempt_number = attempts + 1;
        let attempt = crate::telemetry::Operation::attempt(attempt_number, "command", None);
        let result = execute_command_cancel(cmd, env, cwd, timeout, on_step_log, cancel_token)
            .with_context(attempt.context())
            .await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let failed: Result<CommandResult> = Err(error);
                attempt.finish_result(&failed);
                return failed;
            }
        };
        if result.success {
            attempt.finish("success");
            return Ok(result);
        }
        let attempt_context = attempt.context();
        crate::telemetry::record_command_failure(
            &attempt_context,
            result.exit_code,
            result.signal,
            &result.stderr,
        );
        crate::telemetry::record_command_stderr_log(&attempt_context, &result.stderr);
        let rate_limited = result
            .stderr
            .lines()
            .filter(|line| {
                !line.starts_with("CRUISE_CI_DIAGNOSTIC_V")
                    && !line.starts_with("CRUISE_SYNC_BASE_DIAGNOSTIC_V1 ")
            })
            .any(is_rate_limited);
        if rate_limited && attempts < max_retries {
            attempt.set_error_type("rate_limit");
            attempts += 1;
            let delay = calculate_backoff(attempts);
            {
                let _guard = attempt.context().attach();
                crate::telemetry::record_retry("backoff", "rate_limit", attempts, None, None);
            }
            attempt.finish("error");
            crate::status_eprintln!(
                "Rate limit detected. Retrying in {:.1}s... ({}/{})",
                delay.as_secs_f64(),
                attempts,
                max_retries
            );
            tokio::select! {
                () = tokio::time::sleep(delay) => {}
                () = cancel_wait(cancel_token) => return Err(CruiseError::Interrupted),
            }
            continue;
        }
        attempt.set_error_type(if rate_limited {
            "rate_limit"
        } else {
            "command_exit"
        });
        crate::telemetry::record_command_failure(
            &opentelemetry::Context::current(),
            result.exit_code,
            result.signal,
            &result.stderr,
        );
        crate::telemetry::record_error_type("command_exit");
        attempt.finish("error");
        return Ok(result);
    }
}

async fn cancel_wait(token: Option<&crate::cancellation::CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

fn spawn_command<S: std::hash::BuildHasher>(
    cmd: &str,
    env: &HashMap<String, String, S>,
    cwd: Option<&std::path::Path>,
    quiet: bool,
) -> Result<AsyncGroupChild> {
    crate::trust::check(cwd)?;
    let (shell, flag) = crate::platform::shell_command();
    let mut builder = Command::new(shell);
    builder
        .arg(flag)
        .arg(cmd)
        .envs(env)
        .stdin(if quiet {
            std::process::Stdio::null()
        } else {
            std::process::Stdio::inherit()
        })
        .stdout(if quiet {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::inherit()
        })
        .stderr(std::process::Stdio::piped());
    match std::env::var_os("CRUISE_CI_VERIFY_SCRIPT") {
        Some(value) => {
            builder.env("CRUISE_CI_VERIFY_SCRIPT", value);
        }
        None => {
            builder.env_remove("CRUISE_CI_VERIFY_SCRIPT");
        }
    }
    if let Some(dir) = cwd {
        builder.current_dir(dir);
    }
    builder
        .group_spawn()
        .map_err(|e| CruiseError::ProcessSpawnError(e.to_string()))
}

async fn execute_command_cancel<S: std::hash::BuildHasher>(
    cmd: &str,
    env: &HashMap<String, String, S>,
    cwd: Option<&std::path::Path>,
    timeout: Option<Duration>,
    on_step_log: Option<&StepLogCallback<'_>>,
    cancel_token: Option<&crate::cancellation::CancellationToken>,
) -> Result<CommandResult> {
    // Parallel children supply a log callback even outside the dashboard;
    // capture their streams and close stdin so siblings cannot compete for it.
    let quiet = crate::console_mode::is_quiet() || on_step_log.is_some();
    let mut child = spawn_command(cmd, env, cwd, quiet)?;

    let stdout_pipe = child.inner().stdout.take();
    let stderr_pipe = child.inner().stderr.take();
    let command_started = Instant::now();

    let stdout_task = quiet.then(|| {
        tokio::spawn(async move {
            match stdout_pipe {
                Some(mut pipe) => read_output_bounded(&mut pipe).await,
                None => String::new(),
            }
        })
    });
    let stderr_task = tokio::spawn(async move {
        match stderr_pipe {
            Some(mut pipe) => read_output_bounded(&mut pipe).await,
            None => String::new(),
        }
    });

    let result = tokio::select! {
        result = async {
            if let Some(duration) = timeout {
                tokio::time::timeout(duration, child.inner().wait())
                    .await
                    .map_err(|_| CruiseError::StepTimeout {
                        step: cmd.to_string(),
                        after_secs: duration.as_secs(),
                    })?
            } else {
                child.inner().wait().await
            }
            .map_err(|error| CruiseError::CommandError(error.to_string()))
        } => match result {
            Ok(status) => {
                let deadline = timeout.map_or_else(
                    || Instant::now() + Duration::from_secs(5),
                    |duration| command_started + duration,
                );
                let (stdout, stderr) = collect_command_output(
                    stdout_task,
                    stderr_task,
                    deadline,
                    &mut child,
                    cancel_token,
                )
                .await?;
                Ok((status, stdout, stderr))
            }
            Err(error) => {
                let _ = child.kill().await;
                abort_output_task(stdout_task);
                abort_output_task(Some(stderr_task));
                Err(error)
            }
        },
        () = cancel_wait(cancel_token) => {
            let _ = child.kill().await;
            abort_output_task(stdout_task);
            abort_output_task(Some(stderr_task));
            Err(CruiseError::Interrupted)
        },
    };
    let (status, stdout, stderr) = match result {
        Ok(output) => output,
        Err(error) => {
            if let CruiseError::StepTimeout { after_secs, .. } = &error {
                crate::status_eprintln!("  step timed out after {after_secs}s");
            }
            return Err(error);
        }
    };

    if quiet && let Some(log) = on_step_log {
        for line in stdout.lines() {
            log("stdout", line);
        }
        for line in stderr.lines() {
            log("stderr", line);
        }
    }

    if !quiet && !stderr.is_empty() {
        eprint!("{stderr}");
    }
    Ok(CommandResult {
        success: status.success(),
        stderr,
        exit_code: status.code(),
        signal: {
            #[cfg(unix)]
            {
                status.signal()
            }
            #[cfg(not(unix))]
            {
                None
            }
        },
    })
}

pub(crate) struct GateCommandOutput {
    pub result: Option<CommandResult>,
    pub stdout: String,
    pub stderr: String,
}

pub(crate) async fn run_gate_command<S: std::hash::BuildHasher>(
    cmd: &str,
    env: &HashMap<String, String, S>,
    cwd: Option<&std::path::Path>,
    timeout: Option<Duration>,
    cancel: Option<&crate::cancellation::CancellationToken>,
) -> Result<GateCommandOutput> {
    let mut child = spawn_command(cmd, env, cwd, true)?;
    let stdout = child
        .inner()
        .stdout
        .take()
        .map(|mut pipe| tokio::spawn(async move { read_gate_output(&mut pipe).await }));
    let stderr_pipe = child.inner().stderr.take();
    let stderr = tokio::spawn(async move {
        match stderr_pipe {
            Some(mut pipe) => read_gate_output(&mut pipe).await,
            None => String::new(),
        }
    });
    let status = tokio::select! {
        result = async {
            match timeout {
                Some(duration) => tokio::time::timeout(duration, child.inner().wait()).await.ok(),
                None => Some(child.inner().wait().await),
            }
        } => result,
        () = cancel_wait(cancel) => {
            let _ = child.kill().await;
            abort_output_task(stdout);
            abort_output_task(Some(stderr));
            return Err(CruiseError::Interrupted);
        }
    };
    let status = match status {
        Some(Ok(status)) => Some(status),
        Some(Err(error)) => {
            let _ = child.kill().await;
            abort_output_task(stdout);
            abort_output_task(Some(stderr));
            return Err(CruiseError::CommandError(error.to_string()));
        }
        None => {
            let _ = child.kill().await;
            None
        }
    };
    let mut stdout = stdout;
    let mut stderr = stderr;
    let ((stdout, stdout_timed_out), (stderr, stderr_timed_out)) = if status.is_some() {
        let (stdout, stderr) = collect_gate_output(stdout, stderr, &mut child, cancel).await?;
        ((stdout, false), (stderr, false))
    } else {
        let deadline = Instant::now() + Duration::from_secs(5);
        tokio::select! {
            output = async {
                tokio::join!(
                    async {
                        match stdout.as_mut() {
                            Some(task) => collect_output(task, deadline).await,
                            None => (String::new(), false),
                        }
                    },
                    collect_output(&mut stderr, deadline),
                )
            } => output,
            () = cancel_wait(cancel) => {
                let _ = child.start_kill();
                abort_output_task(stdout);
                abort_output_task(Some(stderr));
                return Err(CruiseError::Interrupted);
            }
        }
    };
    let output_timed_out = stdout_timed_out || stderr_timed_out;
    if output_timed_out {
        let _ = child.start_kill();
    }
    let status = if output_timed_out && timeout.is_some() {
        None
    } else {
        status
    };
    let result = status.map(|status| CommandResult {
        success: status.success(),
        stderr: String::new(),
        exit_code: status.code(),
        signal: {
            #[cfg(unix)]
            {
                status.signal()
            }
            #[cfg(not(unix))]
            {
                None
            }
        },
    });
    Ok(GateCommandOutput {
        result,
        stdout,
        stderr,
    })
}
const GATE_OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(5);
// Sanitizing a multi-megabyte single line can take over 30s on loaded CI runners.
const GATE_OUTPUT_FINISH_TIMEOUT: Duration = Duration::from_secs(60);

async fn collect_gate_output(
    mut stdout: Option<tokio::task::JoinHandle<String>>,
    mut stderr: tokio::task::JoinHandle<String>,
    child: &mut AsyncGroupChild,
    cancel: Option<&crate::cancellation::CancellationToken>,
) -> Result<(String, String)> {
    enum Drain {
        Complete((String, String)),
        GraceExpired,
        Cancelled,
    }

    enum Finish {
        Complete((String, String)),
        TimedOut,
        Cancelled,
    }

    let mut stdout_result = None;
    let mut stderr_result = None;
    let wait = {
        let output = join_gate_output(
            &mut stdout,
            &mut stderr,
            &mut stdout_result,
            &mut stderr_result,
        );
        tokio::pin!(output);
        tokio::select! {
            output = &mut output => Drain::Complete(output),
            () = tokio::time::sleep(GATE_OUTPUT_DRAIN_GRACE) => Drain::GraceExpired,
            () = cancel_wait(cancel) => Drain::Cancelled,
        }
    };
    match wait {
        Drain::Complete(output) => Ok(output),
        Drain::Cancelled => {
            let _ = child.start_kill();
            abort_output_task(stdout);
            abort_output_task(Some(stderr));
            Err(CruiseError::Interrupted)
        }
        Drain::GraceExpired => {
            // Large-line sanitization can outlast the initial pipe-drain grace.
            let _ = child.start_kill();
            let finished = {
                let output = join_gate_output(
                    &mut stdout,
                    &mut stderr,
                    &mut stdout_result,
                    &mut stderr_result,
                );
                tokio::pin!(output);
                tokio::select! {
                    output = &mut output => Finish::Complete(output),
                    () = tokio::time::sleep(GATE_OUTPUT_FINISH_TIMEOUT) => Finish::TimedOut,
                    () = cancel_wait(cancel) => Finish::Cancelled,
                }
            };
            match finished {
                Finish::Complete(output) => Ok(output),
                Finish::TimedOut => {
                    abort_output_task(stdout);
                    abort_output_task(Some(stderr));
                    Ok((
                        stdout_result.take().unwrap_or_default(),
                        stderr_result.take().unwrap_or_default(),
                    ))
                }
                Finish::Cancelled => {
                    abort_output_task(stdout);
                    abort_output_task(Some(stderr));
                    Err(CruiseError::Interrupted)
                }
            }
        }
    }
}

async fn join_gate_output(
    stdout: &mut Option<tokio::task::JoinHandle<String>>,
    stderr: &mut tokio::task::JoinHandle<String>,
    stdout_result: &mut Option<String>,
    stderr_result: &mut Option<String>,
) -> (String, String) {
    tokio::join!(
        collect_gate_task(stdout.as_mut(), stdout_result),
        collect_gate_task(Some(stderr), stderr_result),
    );
    (
        stdout_result.take().unwrap_or_default(),
        stderr_result.take().unwrap_or_default(),
    )
}

async fn collect_gate_task(
    task: Option<&mut tokio::task::JoinHandle<String>>,
    result: &mut Option<String>,
) {
    if result.is_some() {
        return;
    }
    *result = Some(match task {
        Some(task) => task.await.unwrap_or_default(),
        None => String::new(),
    });
}

const MAX_CAPTURED_OUTPUT: usize = 4 * 1024 * 1024;

async fn read_gate_output<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> String {
    let mut sanitizer = crate::telemetry::stderr::StreamSanitizer::new(MAX_CAPTURED_OUTPUT);
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => sanitizer.push(&buffer[..read]),
        }
    }
    sanitizer.finish()
}

async fn read_output_bounded<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> String {
    const MARKER: &[u8] = b"\n[... output omitted ...]\n";
    const HEAD: usize = (MAX_CAPTURED_OUTPUT - MARKER.len()) / 2;
    const TAIL: usize = MAX_CAPTURED_OUTPUT - MARKER.len() - HEAD;
    let mut head = Vec::new();
    let mut tail = std::collections::VecDeque::new();
    let mut total = 0usize;
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                total = total.saturating_add(read);
                let count = read.min(HEAD.saturating_sub(head.len()));
                head.extend_from_slice(&buffer[..count]);
                for &byte in &buffer[count..read] {
                    if tail.len() == TAIL {
                        tail.pop_front();
                    }
                    tail.push_back(byte);
                }
            }
        }
    }
    if total > HEAD + TAIL {
        head.extend_from_slice(MARKER);
    }
    head.extend(tail);
    String::from_utf8_lossy(&head).into_owned()
}

fn abort_output_task(task: Option<tokio::task::JoinHandle<String>>) {
    let Some(task) = task else {
        return;
    };
    task.abort();
}

async fn collect_output(
    task: &mut tokio::task::JoinHandle<String>,
    deadline: Instant,
) -> (String, bool) {
    let remaining = deadline.saturating_duration_since(Instant::now());
    tokio::select! {
        result = &mut *task => (result.unwrap_or_default(), false),
        () = tokio::time::sleep(remaining) => {
            task.abort();
            (String::new(), true)
        }
    }
}

async fn collect_command_output(
    mut stdout_task: Option<tokio::task::JoinHandle<String>>,
    mut stderr_task: tokio::task::JoinHandle<String>,
    deadline: Instant,
    child: &mut AsyncGroupChild,
    cancel_token: Option<&crate::cancellation::CancellationToken>,
) -> Result<(String, String)> {
    let output = tokio::select! {
        output = async {
            tokio::join!(
                async {
                    match stdout_task.as_mut() {
                        Some(task) => collect_output(task, deadline).await,
                        None => (String::new(), false),
                    }
                },
                collect_output(&mut stderr_task, deadline),
            )
        } => output,
        () = cancel_wait(cancel_token) => {
            let _ = child.start_kill();
            abort_output_task(stdout_task);
            abort_output_task(Some(stderr_task));
            return Err(CruiseError::Interrupted);
        }
    };
    let ((stdout, stdout_timed_out), (stderr, stderr_timed_out)) = output;
    if stdout_timed_out || stderr_timed_out {
        let _ = child.start_kill();
    }
    Ok((stdout, stderr))
}

/// Run one external process with null stdin and cancellation-aware process
/// group cleanup. This is shared by git/gh helpers so they cannot strand a
/// network child while an operation is being canceled.
pub(crate) async fn run_process_output_cancelled(
    program: &str,
    args: &[&str],
    cwd: Option<&std::path::Path>,
    cancel_token: Option<&crate::cancellation::CancellationToken>,
) -> Result<std::process::Output> {
    run_process_output_cancelled_with_env(program, args, cwd, cancel_token, &[]).await
}

pub(crate) async fn run_process_output_cancelled_with_env(
    program: &str,
    args: &[&str],
    cwd: Option<&std::path::Path>,
    cancel_token: Option<&crate::cancellation::CancellationToken>,
    env: &[(&str, &str)],
) -> Result<std::process::Output> {
    let mut builder = Command::new(program);
    builder
        .args(args)
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(cwd) = cwd {
        builder.current_dir(cwd);
    }
    let mut child = builder
        .group_spawn()
        .map_err(|e| CruiseError::ProcessSpawnError(e.to_string()))?;
    let stdout = child
        .inner()
        .stdout
        .take()
        .map(|mut pipe| tokio::spawn(async move { read_output_bounded(&mut pipe).await }));
    let stderr = child
        .inner()
        .stderr
        .take()
        .map(|mut pipe| tokio::spawn(async move { read_output_bounded(&mut pipe).await }));
    let status = tokio::select! {
        result = child.inner().wait() => result,
        () = cancel_wait(cancel_token) => {
            let _ = child.kill().await;
            abort_output_task(stdout);
            abort_output_task(stderr);
            return Err(CruiseError::Interrupted);
        }
    }
    .map_err(|e| CruiseError::CommandError(e.to_string()))?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let stdout = match stdout {
        Some(mut task) => collect_output(&mut task, deadline).await,
        None => (String::new(), false),
    };
    let stderr = match stderr {
        Some(mut task) => collect_output(&mut task, deadline).await,
        None => (String::new(), false),
    };
    if stdout.1 || stderr.1 {
        let _ = child.start_kill();
    }
    Ok(std::process::Output {
        status,
        stdout: stdout.0.into_bytes(),
        stderr: stderr.0.into_bytes(),
    })
}

/// Return true if `stderr` indicates a rate-limit error.
#[must_use]
pub fn is_rate_limited(stderr: &str) -> bool {
    let lower = stderr.to_lowercase();
    lower.contains("rate limit")
        || lower
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|word| word == "429")
        || lower.contains("too many requests")
        || lower.contains("ratelimit")
}

/// Exponential backoff: 2s base, 60s cap.
#[must_use]
pub fn calculate_backoff(attempt: usize) -> Duration {
    // Five doublings already exceed the cap; many more would overflow.
    let doublings = attempt.saturating_sub(1).min(5);
    Duration::from_secs((2u64 << doublings).min(60))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct QuietModeGuard;

    impl Drop for QuietModeGuard {
        fn drop(&mut self) {
            crate::console_mode::set_quiet(false);
        }
    }

    #[test]
    fn test_is_rate_limited_rate_limit() {
        assert!(is_rate_limited("Error: rate limit exceeded"));
    }

    #[test]
    fn test_is_rate_limited_429() {
        assert!(is_rate_limited("HTTP 429 Too Many Requests"));
    }

    #[test]
    fn test_is_rate_limited_too_many_requests() {
        assert!(is_rate_limited("too many requests"));
    }

    #[test]
    fn test_is_rate_limited_ratelimit() {
        assert!(is_rate_limited("RateLimit exceeded"));
    }

    #[test]
    fn test_is_not_rate_limited() {
        assert!(!is_rate_limited("Normal error message"));
        assert!(!is_rate_limited(""));
        assert!(!is_rate_limited("compilation error"));
        assert!(!is_rate_limited(
            "GitHub CI failed for expected HEAD 0123456789abcdef429abcdef0123456789abcd"
        ));
    }

    #[tokio::test]
    async fn ci_diagnostic_name_does_not_trigger_rate_limit_retry() {
        let root = tempfile::tempdir()
            .unwrap_or_else(|error| panic!("create invocation-count temp directory: {error}"));
        let count = root.path().join("invocations");
        #[cfg(unix)]
        let command = "printf 'x\\n' >> invocations; printf '%s\\n' 'CRUISE_CI_DIAGNOSTIC_V4 github graphql_error PENDING true 429 502 {\"checks\":[],\"truncated\":false}' 'CRUISE_CI_DIAGNOSTIC_V4 github ci_failed FAILURE true 1 unknown {\"checks\":[{\"name\":\"429 rate limit\",\"state\":\"FAILURE\"}],\"truncated\":false}' 'CRUISE_SYNC_BASE_DIAGNOSTIC_V1 fetch_failed 429' >&2; exit 1";
        #[cfg(windows)]
        let command = "echo x>>invocations & echo CRUISE_CI_DIAGNOSTIC_V4 github graphql_error PENDING true 429 502 {\"checks\":[],\"truncated\":false} 1>&2 & echo CRUISE_CI_DIAGNOSTIC_V4 github ci_failed FAILURE true 1 unknown {\"checks\":[{\"name\":\"429 rate limit\",\"state\":\"FAILURE\"}],\"truncated\":false} 1>&2 & echo CRUISE_SYNC_BASE_DIAGNOSTIC_V1 fetch_failed 429 1>&2 & exit /b 1";
        let result = run_command(
            command,
            1,
            &HashMap::new(),
            Some(root.path()),
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("run command for CI diagnostic count: {error:?}"));
        assert!(!result.success);
        let invocations = std::fs::read_to_string(count)
            .unwrap_or_else(|error| panic!("read command invocation count: {error}"));
        assert_eq!(invocations.lines().count(), 1, "{invocations:?}");
    }

    #[test]
    fn test_calculate_backoff() {
        assert_eq!(calculate_backoff(1), Duration::from_secs(2));
        assert_eq!(calculate_backoff(2), Duration::from_secs(4));
        assert_eq!(calculate_backoff(3), Duration::from_secs(8));
        assert_eq!(calculate_backoff(4), Duration::from_secs(16));
        assert_eq!(calculate_backoff(5), Duration::from_secs(32));
        // capped at 1 minute
        assert_eq!(calculate_backoff(10), Duration::from_mins(1));
        for attempt in [6, 63, 64, 65, 100, usize::MAX] {
            assert_eq!(calculate_backoff(attempt), Duration::from_mins(1));
        }
    }

    #[tokio::test]
    async fn test_run_successful_command() {
        let result = run_command("echo hello", 0, &HashMap::new(), None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
    }

    #[tokio::test]
    async fn test_run_failing_command() {
        let result = run_command("exit 1", 0, &HashMap::new(), None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!result.success);
    }

    #[tokio::test]
    async fn test_run_commands_sequential() {
        let cmds = vec!["echo a".to_string(), "echo b".to_string()];
        let result = run_commands(&cmds, 0, &HashMap::new(), None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
    }

    #[tokio::test]
    async fn test_run_commands_stops_on_failure() {
        // Second command would succeed but shouldn't run because first fails.
        let cmds = vec!["exit 1".to_string(), "echo ok".to_string()];
        let result = run_commands(&cmds, 0, &HashMap::new(), None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!result.success);
    }

    #[tokio::test]
    async fn test_run_commands_empty() {
        let result = run_commands(&[], 0, &HashMap::new(), None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn successful_windows_child_preserves_stdout_stderr_and_status() {
        let _lock = crate::test_support::lock_process();
        crate::console_mode::set_quiet(true);
        let _quiet = QuietModeGuard;
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logs_for_callback = std::sync::Arc::clone(&logs);
        let on_step_log = move |stream: &str, line: &str| {
            logs_for_callback
                .lock()
                .unwrap_or_else(|e| panic!("{e}"))
                .push((stream.to_string(), line.to_string()));
        };
        let result = run_commands(
            // cmd's echo keeps the space before a redirection, so write stderr without one.
            &["echo stdout&echo stderr>&2".to_string()],
            0,
            &HashMap::new(),
            None,
            None,
            Some(&on_step_log),
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
        let logs = logs.lock().unwrap_or_else(|e| panic!("{e}"));
        assert!(logs.contains(&("stdout".to_string(), "stdout".to_string())));
        assert!(logs.contains(&("stderr".to_string(), "stderr".to_string())));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_command_runs_cruise_bin_style_path_with_spaces() {
        let root = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let dir = root.path().join("a b");
        std::fs::create_dir(&dir).unwrap_or_else(|e| panic!("{e}"));
        let tool = dir.join("tool.cmd");
        std::fs::write(&tool, "@echo %~1>\"%~dp0out.txt\"\r\n").unwrap_or_else(|e| panic!("{e}"));
        let word = crate::platform::shell_word(&tool).unwrap_or_else(|e| panic!("{e:?}"));
        let result = run_command(
            &format!("{word} x"),
            0,
            &HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success, "{}", result.stderr);
        let out = std::fs::read_to_string(dir.join("out.txt")).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.trim_end(), "x");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cancelled_windows_command_kills_descendants_and_closes_pipes() {
        let _lock = crate::test_support::lock_process();
        crate::console_mode::set_quiet(true);
        let _quiet = QuietModeGuard;
        let token = crate::cancellation::CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            canceller.cancel();
        });
        let started = Instant::now();
        // The descendant `cmd` inherits the pipes and outlives the parent.
        let result = run_command(
            "start /b cmd /c ping -n 30 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul",
            0,
            &HashMap::new(),
            None,
            None,
            None,
            Some(&token),
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(15));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_quiet_commands_capture_both_streams_for_step_logging() {
        let _lock = crate::test_support::lock_process();
        crate::console_mode::set_quiet(true);
        let _quiet = QuietModeGuard;
        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let logs_for_callback = std::sync::Arc::clone(&logs);
        let on_step_log = move |stream: &str, line: &str| {
            logs_for_callback
                .lock()
                .unwrap_or_else(|e| panic!("{e}"))
                .push((stream.to_string(), line.to_string()));
        };

        let result = run_commands(
            &["printf stdout; printf stderr >&2".to_string()],
            0,
            &HashMap::new(),
            None,
            None,
            Some(&on_step_log),
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        assert!(result.success);
        assert_eq!(
            *logs.lock().unwrap_or_else(|e| panic!("{e}")),
            vec![
                ("stdout".to_string(), "stdout".to_string()),
                ("stderr".to_string(), "stderr".to_string()),
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_quiet_command_does_not_wait_for_descendant_holding_stdout() {
        let _lock = crate::test_support::lock_process();
        crate::console_mode::set_quiet(true);
        let _quiet = QuietModeGuard;
        let started = Instant::now();

        let result = run_command(
            "sleep 2 2>/dev/null & echo done",
            0,
            &HashMap::new(),
            None,
            Some(Duration::from_secs(1)),
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        assert!(result.success);
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_command_captures_stderr() {
        let result = run_command(
            "echo 'error msg' >&2; exit 1",
            0,
            &HashMap::new(),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!result.success);
        assert!(result.stderr.contains("error msg"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_command_with_env() {
        let mut env = HashMap::new();
        env.insert("CRUISE_TEST_VAR".to_string(), "hello_env".to_string());
        // The command echoes the env var; success means env was passed correctly.
        let result = run_command(
            "test \"$CRUISE_TEST_VAR\" = hello_env",
            0,
            &env,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ci_verifier_environment_comes_only_from_daemon() {
        let _lock = crate::test_support::lock_process();
        let _daemon_value =
            crate::test_support::EnvGuard::set("CRUISE_CI_VERIFY_SCRIPT", "daemon-verifier");
        let mut workflow_env = HashMap::new();
        workflow_env.insert(
            "CRUISE_CI_VERIFY_SCRIPT".to_string(),
            "workflow-verifier".to_string(),
        );
        let result = run_command(
            "test \"$CRUISE_CI_VERIFY_SCRIPT\" = daemon-verifier",
            0,
            &workflow_env,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert!(result.success, "workflow env must not replace daemon value");

        let _removed_daemon_value =
            crate::test_support::EnvGuard::remove("CRUISE_CI_VERIFY_SCRIPT");
        let result = run_command(
            "test -z \"${CRUISE_CI_VERIFY_SCRIPT+x}\"",
            0,
            &workflow_env,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));
        assert!(
            result.success,
            "workflow env must not restore missing daemon value"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_commands_partial_failure_stderr() {
        // Second command fails with a message written to stderr.
        let cmds = vec![
            "echo step1".to_string(),
            "echo 'err_msg' >&2; exit 1".to_string(),
        ];
        let result = run_commands(&cmds, 0, &HashMap::new(), None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(!result.success);
        assert!(result.stderr.contains("err_msg"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_command_multiple_env_vars() {
        let mut env = HashMap::new();
        env.insert("VAR_A".to_string(), "alpha".to_string());
        env.insert("VAR_B".to_string(), "beta".to_string());
        let result = run_command(
            r#"test "$VAR_A" = alpha && test "$VAR_B" = beta"#,
            0,
            &env,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_command_env_in_echo() {
        let mut env = HashMap::new();
        env.insert("GREETING".to_string(), "hello".to_string());
        // stdout is inherited (not captured), but success means the command ran.
        let result = run_command("echo $GREETING", 0, &env, None, None, None, None)
            .await
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert!(result.success);
    }
}

#[cfg(kani)]
mod verification {
    use super::calculate_backoff;

    #[kani::proof]
    fn backoff_never_overflows_or_shrinks() {
        let attempt: usize = kani::any();
        kani::assume(attempt >= 1);
        let delay = calculate_backoff(attempt).as_secs();
        assert!((2..=60).contains(&delay));
        if let Some(next) = attempt.checked_add(1) {
            assert!(calculate_backoff(next).as_secs() >= delay);
        }
    }
}
