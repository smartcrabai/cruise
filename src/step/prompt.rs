use std::collections::HashMap;

use command_group::{AsyncCommandGroup as _, AsyncGroupChild};
use jcode_fallback::is_rate_limited;
use opentelemetry::trace::FutureExt as OtelFutureExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::cancellation::CancellationToken;
use crate::error::{CruiseError, Result};
use crate::step::command::calculate_backoff;

/// Result of executing a prompt step.
#[derive(Debug, Clone)]
pub struct PromptResult {
    pub output: String,
    pub stderr: String,
}

enum PromptExecutionError {
    Cruise(CruiseError),
    CommandExit(CruiseError),
    Spawn(std::io::Error),
}
impl From<CruiseError> for PromptExecutionError {
    fn from(error: CruiseError) -> Self {
        Self::Cruise(error)
    }
}

/// Grouped callbacks for streaming LLM stdout/stderr output line by line.
pub struct StreamCallbacks<'a> {
    pub on_stdout: Option<&'a (dyn Fn(&str) + Send + Sync)>,
    pub on_stderr: Option<&'a (dyn Fn(&str) + Send + Sync)>,
}

/// Invoke the LLM command with optional rate-limit retry.
///
/// # Errors
///
/// Returns an error if the LLM process fails to spawn or returns a fatal error.
#[expect(clippy::too_many_arguments)]
pub(crate) async fn run_prompt_with_attempt_model<S: std::hash::BuildHasher, F: Fn(&str)>(
    command: &[String],
    model: Option<&str>,
    telemetry_model: Option<&str>,
    prompt: &str,
    max_retries: usize,
    env: &HashMap<String, String, S>,
    on_retry: Option<&F>,
    cancel_token: Option<&CancellationToken>,
    cwd: Option<&std::path::Path>,
    stream_callbacks: Option<&StreamCallbacks<'_>>,
) -> Result<PromptResult> {
    let mut attempts = 0;

    loop {
        let attempt =
            crate::telemetry::Operation::attempt(attempts + 1, "command", telemetry_model);
        let result = execute_prompt(
            command,
            model,
            prompt,
            env,
            cancel_token,
            cwd,
            stream_callbacks,
        )
        .with_context(attempt.context())
        .await;

        match result {
            Ok((output, stderr)) => {
                attempt.finish("success");
                return Ok(PromptResult { output, stderr });
            }
            Err(error) => {
                let (error, command_exit) = match error {
                    PromptExecutionError::Cruise(error) => (error, false),
                    PromptExecutionError::Spawn(error) => (
                        CruiseError::ProcessSpawnError(format!(
                            "failed to spawn '{}': {error}",
                            command[0]
                        )),
                        false,
                    ),
                    PromptExecutionError::CommandExit(error) => (error, true),
                };
                let err_msg = error.to_string();
                let rate_limited = is_rate_limited(&err_msg);
                if rate_limited && attempts < max_retries {
                    attempt.set_error_type("rate_limit");
                    attempts += 1;
                    let delay = calculate_backoff(attempts);
                    let msg = format!(
                        "Rate limit detected. Retrying in {:.1}s... ({}/{})",
                        delay.as_secs_f64(),
                        attempts,
                        max_retries
                    );
                    {
                        let _guard = attempt.context().attach();
                        crate::telemetry::record_retry(
                            "backoff",
                            "rate_limit",
                            attempts,
                            model,
                            model,
                        );
                    }
                    attempt.finish("error");
                    if let Some(cb) = on_retry {
                        cb(&msg);
                    } else {
                        crate::status_eprintln!("{msg}");
                    }
                    tokio::select! {
                        () = tokio::time::sleep(delay) => {}
                        () = maybe_cancelled(cancel_token) => return Err(CruiseError::Interrupted),
                    }
                } else {
                    if command_exit {
                        crate::telemetry::record_error_type("command_exit");
                    }
                    attempt.set_error_type(if rate_limited {
                        "rate_limit"
                    } else if command_exit {
                        "command_exit"
                    } else {
                        error.telemetry_type()
                    });
                    let failed: Result<PromptResult> = Err(error);
                    attempt.finish_result(&failed);
                    return failed;
                }
            }
        }
    }
}

/// Execute one command attempt without retrying a started child.
pub(crate) async fn run_prompt_once(
    command: &[String],
    model: Option<&str>,
    prompt: &str,
    env: &HashMap<String, String>,
    cancel_token: Option<&CancellationToken>,
    cwd: Option<&std::path::Path>,
    stream_callbacks: Option<&StreamCallbacks<'_>>,
) -> std::result::Result<PromptResult, crate::executor::PromptAttemptError> {
    match execute_prompt(
        command,
        model,
        prompt,
        env,
        cancel_token,
        cwd,
        stream_callbacks,
    )
    .await
    {
        Ok((output, stderr)) => Ok(PromptResult { output, stderr }),
        Err(PromptExecutionError::Spawn(error)) => {
            // On Windows, assigning/resuming the job can fail after spawn.
            let unstarted = cfg!(unix) && error.kind() == std::io::ErrorKind::WouldBlock;
            let error = CruiseError::ProcessSpawnError(format!("failed to spawn command: {error}"));
            if unstarted {
                Err(crate::executor::PromptAttemptError::Safe(error))
            } else {
                Err(crate::executor::PromptAttemptError::Stop(error))
            }
        }
        Err(PromptExecutionError::Cruise(error) | PromptExecutionError::CommandExit(error)) => {
            Err(crate::executor::PromptAttemptError::Stop(error))
        }
    }
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod once_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn does_not_retry_after_a_child_starts() {
        let _guard = crate::test_support::lock_process();
        let directory = tempfile::tempdir().expect("temporary directory");
        let counter = directory.path().join("runs");
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf x >> \"$1\"; exit 9".to_string(),
            "sh".to_string(),
            counter.to_string_lossy().into_owned(),
        ];

        let result =
            run_prompt_once(&command, None, "prompt", &HashMap::new(), None, None, None).await;

        assert!(matches!(
            result,
            Err(crate::executor::PromptAttemptError::Stop(_))
        ));
        assert_eq!(
            std::fs::read_to_string(counter).expect("child invocation marker"),
            "x"
        );
    }
}

/// Resolves when the token is cancelled, or waits forever if no token is provided.
async fn maybe_cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(t) => t.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Spawn the LLM process, write the prompt to stdin, and capture stdout and stderr.
fn spawn_prompt_command<S: std::hash::BuildHasher>(
    command: &[String],
    model: Option<&str>,
    env: &HashMap<String, String, S>,
    cwd: Option<&std::path::Path>,
) -> std::result::Result<AsyncGroupChild, PromptExecutionError> {
    if command.is_empty() {
        return Err(CruiseError::InvalidStepConfig("command list is empty".to_string()).into());
    }
    let mut cmd_args = command[1..].to_vec();
    if let Some(m) = model {
        cmd_args.push("--model".to_string());
        cmd_args.push(m.to_string());
    }
    crate::trust::check(cwd)?;
    let mut cmd = Command::new(&command[0]);
    cmd.args(&cmd_args)
        .envs(env)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.group_spawn().map_err(PromptExecutionError::Spawn)
}

async fn write_prompt(
    child: &mut AsyncGroupChild,
    prompt: &str,
    cancel_token: Option<&CancellationToken>,
) -> Result<()> {
    if let Some(mut stdin) = child.inner().stdin.take() {
        tokio::select! {
            result = stdin.write_all(prompt.as_bytes()) => match result {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(error) => return Err(CruiseError::IoError(error)),
            },
            () = maybe_cancelled(cancel_token) => {
                let _ = child.kill().await;
                return Err(CruiseError::Interrupted);
            }
        }
    }
    Ok(())
}

async fn drain_output<R: tokio::io::AsyncRead + Unpin>(
    pipe: Option<R>,
    callback: Option<&(dyn Fn(&str) + Send + Sync)>,
) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut reader = BufReader::new(pipe);
    let mut buf = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let has_newline = line.ends_with('\n');
                let trimmed = line.trim_end_matches('\n');
                if let Some(cb) = callback {
                    cb(trimmed);
                }
                buf.push_str(trimmed);
                if has_newline {
                    buf.push('\n');
                }
            }
        }
    }
    buf
}

/// Spawn the LLM process, write the prompt to stdin, and capture stdout and stderr.
async fn execute_prompt<S: std::hash::BuildHasher>(
    command: &[String],
    model: Option<&str>,
    prompt: &str,
    env: &HashMap<String, String, S>,
    cancel_token: Option<&CancellationToken>,
    cwd: Option<&std::path::Path>,
    stream_callbacks: Option<&StreamCallbacks<'_>>,
) -> std::result::Result<(String, String), PromptExecutionError> {
    let mut child = spawn_prompt_command(command, model, env, cwd)?;
    write_prompt(&mut child, prompt, cancel_token).await?;
    let stdout_pipe = child.inner().stdout.take();
    let stderr_pipe = child.inner().stderr.take();
    let drain_stdout = drain_output(
        stdout_pipe,
        stream_callbacks.and_then(|callbacks| callbacks.on_stdout),
    );
    let drain_stderr = drain_output(
        stderr_pipe,
        stream_callbacks.and_then(|callbacks| callbacks.on_stderr),
    );

    let status;
    let stdout_buf;
    let stderr_buf;

    tokio::select! {
        (s, (o, e)) = async {
            tokio::join!(
                child.inner().wait(),
                async { tokio::join!(drain_stdout, drain_stderr) },
            )
        } => {
            status = s;
            stdout_buf = o;
            stderr_buf = e;
        }
        () = maybe_cancelled(cancel_token) => {
            let _ = child.kill().await;
            return Err(CruiseError::Interrupted.into());
        }
    }

    let status = status.map_err(|e| CruiseError::CommandError(e.to_string()))?;

    if !status.success() {
        let stderr_for_err = stderr_buf.clone();
        let error_msg = if stderr_for_err.is_empty() {
            format!("command failed (exit code: {:?})", status.code())
        } else {
            stderr_for_err
        };
        return Err(PromptExecutionError::CommandExit(
            CruiseError::CommandError(error_msg),
        ));
    }

    Ok((stdout_buf, stderr_buf))
}

/// Build the full argument list for the LLM command (test helper).
#[cfg(test)]
pub(crate) fn build_command_args(command: &[String], model: Option<&str>) -> Vec<String> {
    let mut args = command.to_vec();

    if let Some(m) = model {
        args.push("--model".to_string());
        args.push(m.to_string());
    }

    args
}

#[cfg(test)]
#[expect(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn test_build_command_args_minimal() {
        let command = vec!["claude".to_string(), "-p".to_string()];
        let args = build_command_args(&command, None);
        assert_eq!(args, vec!["claude", "-p"]);
    }

    #[test]
    fn test_build_command_args_with_model() {
        let command = vec!["claude".to_string(), "-p".to_string()];
        let args = build_command_args(&command, Some("claude-opus-4-5"));
        assert_eq!(args, vec!["claude", "-p", "--model", "claude-opus-4-5"]);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn timed_out_windows_prompt_kills_process_tree() {
        let _guard = crate::test_support::lock_process();
        let command = vec![
            "cmd.exe".to_string(),
            "/C".to_string(),
            "start /b cmd /c ping -n 30 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul".to_string(),
        ];
        // Prompt execution has no timeout, so the tree is stopped via cancellation.
        let token = CancellationToken::new();
        let canceller = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            canceller.cancel();
        });
        let started = std::time::Instant::now();
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "prompt",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            Some(&token),
            None,
            None,
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::Interrupted)),
            "{result:?}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(15));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_with_echo() {
        let _guard = crate::test_support::lock_process();
        // Use `cat` to echo back stdin as a stand-in for a real LLM.
        let command = vec!["cat".to_string()];
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "test prompt",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.output.trim_end(), "test prompt");
    }

    #[tokio::test]
    async fn test_run_prompt_empty_command() {
        let result = run_prompt_with_attempt_model(
            &[],
            None,
            None,
            "prompt",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await;
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_with_env() {
        let _guard = crate::test_support::lock_process();
        // cat echoes stdin regardless of env; verify env does not break execution.
        let command = vec!["cat".to_string()];
        let mut env = HashMap::new();
        env.insert("SOME_VAR".to_string(), "some_value".to_string());
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "prompt text",
            0,
            &env,
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.output.trim_end(), "prompt text");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_with_model_arg() {
        let _guard = crate::test_support::lock_process();
        // "sh -c cat" ignores extra positional args (--model test-model become $0/$1 in sh).
        let command = vec!["sh".to_string(), "-c".to_string(), "cat".to_string()];
        let result = run_prompt_with_attempt_model(
            &command,
            Some("test-model"),
            Some("test-model"),
            "hello model",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.output.trim_end(), "hello model");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_accepts_a_successful_command_that_closes_stdin_early() {
        let _guard = crate::test_support::lock_process();
        // A command that does not read stdin can exit while a large prompt is
        // still being written.  A successful exit remains a valid result.
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "printf output".to_string(),
        ];
        let prompt = "x".repeat(1024 * 1024);
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            &prompt,
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        assert_eq!(result.output, "output");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_captures_stderr() {
        let _guard = crate::test_support::lock_process();
        // Given: a command that writes to both stdout and stderr
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo out_text; echo err_text >&2".to_string(),
        ];
        // When prompt execution is called with an empty prompt (stdin ignored by the script)
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        // Then: stdout is in output and stderr is captured in stderr field
        assert_eq!(result.output.trim(), "out_text");
        assert_eq!(result.stderr.trim(), "err_text");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_stderr_empty_when_no_stderr() {
        let _guard = crate::test_support::lock_process();
        // Given: a command that writes only to stdout (cat echoes stdin)
        let command = vec!["cat".to_string()];
        // When the prompt runner is called
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "only stdout",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            None,
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        // Then: stderr field is empty, output contains stdin content
        assert_eq!(result.output.trim_end(), "only stdout");
        assert_eq!(result.stderr, "");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_invokes_on_stdout_per_line() {
        let _guard = crate::test_support::lock_process();
        // Given: a command that writes two lines to stdout
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo line1; echo line2".to_string(),
        ];
        let lines: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let on_stdout = |line: &str| {
            lines.lock().expect("lock poisoned").push(line.to_string());
        };
        // When the prompt runner is called with an on_stdout callback
        let stream_callbacks = StreamCallbacks {
            on_stdout: Some(&on_stdout as &(dyn Fn(&str) + Send + Sync)),
            on_stderr: None,
        };
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            Some(&stream_callbacks),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        // Then: callback received lines in order and output contains both lines
        let collected = lines.lock().expect("lock poisoned");
        assert_eq!(*collected, vec!["line1".to_string(), "line2".to_string()]);
        assert_eq!(result.output.trim_end(), "line1\nline2");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_invokes_on_stderr_per_line() {
        let _guard = crate::test_support::lock_process();
        // Given: a command that writes two lines to stderr
        let command = vec![
            "sh".to_string(),
            "-c".to_string(),
            "echo err1 >&2; echo err2 >&2".to_string(),
        ];
        let lines: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
        let on_stderr = |line: &str| {
            lines.lock().expect("lock poisoned").push(line.to_string());
        };
        // When the prompt runner is called with an on_stderr callback
        let stream_callbacks = StreamCallbacks {
            on_stdout: None,
            on_stderr: Some(&on_stderr as &(dyn Fn(&str) + Send + Sync)),
        };
        let result = run_prompt_with_attempt_model(
            &command,
            None,
            None,
            "",
            0,
            &HashMap::new(),
            None::<&fn(&str)>,
            None,
            None,
            Some(&stream_callbacks),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));
        // Then: callback received stderr lines in order
        let collected = lines.lock().expect("lock poisoned");
        assert_eq!(*collected, vec!["err1".to_string(), "err2".to_string()]);
        assert_eq!(result.stderr.trim_end(), "err1\nerr2");
    }
}
