//! The engine running command steps and file/HEAD conditions against a fake guest.
//!
//! The fake has no shell. Commands are a tiny script: `write:<path>=<text>`
//! changes its files, `commit:<id>` moves its HEAD, `fail` exits non-zero, and
//! anything else is a no-op. Every command it receives is recorded in order.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;

use super::*;
use crate::cancellation::CancellationToken;
use crate::option_handler::NoOpOptionHandler;
use crate::step::command::CommandResult;
use crate::step_workspace::{GuestCommand, GuestWorkspace};
use tempfile::TempDir;

#[derive(Debug, Default)]
struct FakeGuest {
    state: Mutex<FakeState>,
}

#[derive(Debug, Default)]
struct FakeState {
    files: BTreeMap<String, String>,
    head: Option<String>,
    commands: Vec<String>,
    envs: Vec<HashMap<String, String>>,
    timeouts: Vec<Option<Duration>>,
}

impl FakeGuest {
    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(|e| panic!("{e:?}"))
    }

    fn commands(&self) -> Vec<String> {
        self.lock().commands.clone()
    }
}

impl GuestWorkspace for FakeGuest {
    fn run_command<'a>(
        &'a self,
        request: GuestCommand<'a>,
    ) -> BoxFuture<'a, Result<CommandResult>> {
        Box::pin(async move {
            let mut state = self.lock();
            state.commands.push(request.command.to_owned());
            state.envs.push(request.env.clone());
            state.timeouts.push(request.timeout);
            if request
                .cancel_token
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(CruiseError::Interrupted);
            }
            let (success, stderr) = if let Some(rest) = request.command.strip_prefix("write:") {
                let (path, text) = rest.split_once('=').unwrap_or_else(|| panic!("{rest}"));
                state.files.insert(path.to_owned(), text.to_owned());
                (true, String::new())
            } else if let Some(id) = request.command.strip_prefix("commit:") {
                state.head = Some(id.to_owned());
                (true, String::new())
            } else if request.command == "fail" {
                (false, "boom".to_owned())
            } else {
                (true, String::new())
            };
            if let Some(on_step_log) = request.on_step_log {
                on_step_log("stdout", request.command);
            }
            // A command that outlives its limit has no exit code of its own.
            if request.command == "hang" {
                std::thread::sleep(request.timeout.unwrap_or_default());
                return Ok(CommandResult {
                    success: false,
                    stderr: String::new(),
                    exit_code: None,
                    signal: None,
                });
            }
            Ok(CommandResult {
                success,
                stderr,
                exit_code: Some(i32::from(!success)),
                signal: None,
            })
        })
    }

    fn head(&self) -> BoxFuture<'_, Result<Option<String>>> {
        Box::pin(async move { Ok(self.lock().head.clone()) })
    }

    fn tree_id(&self) -> BoxFuture<'_, Result<String>> {
        // The fake's files are its whole tree, so their debug form identifies it.
        Box::pin(async move { Ok(format!("{:?}", self.lock().files)) })
    }
}

async fn run_on_guest(
    yaml: &str,
    guest: &Arc<FakeGuest>,
    local_dir: &std::path::Path,
    exec: bool,
) -> Result<ExecutionResult> {
    let _guard = crate::test_support::lock_process();
    let compiled = crate::workflow::compile(make_config(yaml))?;
    let mut graph = crate::dag::build_dag(&compiled, 10)?;
    let start = graph.start.clone();
    let mut vars = VariableStore::new(String::new());
    let mut tracker =
        FileTracker::with_workspace(local_dir.to_path_buf(), Workspace::Guest(guest.clone()));
    let ctx = ExecutionContext {
        instructions: None,
        usage_session_id: None,
        compiled: &compiled,
        max_retries: 10,
        rate_limit_retries: 0,
        on_step_start: &|_| Ok(()),
        cancel_token: None,
        option_handler: &NoOpOptionHandler,
        ask_handler: None,
        config_reloader: None,
        working_dir: Some(local_dir),
        skipped_steps: &[],
        flags: &crate::flags::NO_FLAGS,
        on_step_log: None,
    };
    if exec {
        execute_steps_with_graph_mode(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut graph,
            &|_cp, _graph| Ok(()),
            true,
        )
        .await
    } else {
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut graph,
            &start,
            &|_cp, _graph| Ok(()),
        )
        .await
    }
}

fn make_config(yaml: &str) -> WorkflowConfig {
    WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"))
}

fn local_dir() -> TempDir {
    TempDir::new().unwrap_or_else(|e| panic!("{e:?}"))
}

fn expect_refusal(result: Result<ExecutionResult>, needle: &str) {
    let Err(CruiseError::InvalidStepConfig(message)) = result else {
        panic!("expected InvalidStepConfig refusal, got {result:?}");
    };
    assert!(message.contains(needle), "{message}");
}

#[tokio::test]
async fn command_steps_run_in_the_guest_and_not_on_the_host() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  first:
    command: "write:a.txt=1"
  second:
    command: "write:b.txt=2"
"#;
    let result = run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(result.run, 2);
    assert_eq!(result.failed, 0);
    assert_eq!(guest.commands(), ["write:a.txt=1", "write:b.txt=2"]);
    assert!(
        std::fs::read_dir(dir.path())
            .unwrap_or_else(|e| panic!("{e:?}"))
            .next()
            .is_none()
    );
}

#[tokio::test]
async fn guest_command_failure_is_recorded_and_the_workflow_continues() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  broken:
    command: "fail"
  after:
    command: "write:after=1"
"#;
    let result = run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(result.failed, 1);
    assert_eq!(guest.commands(), ["fail", "write:after=1"]);
}

#[tokio::test]
async fn guest_file_changed_jumps_when_the_guest_tree_changed() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  edit:
    command: "write:a.txt=1"
    if:
      file-changed: done
  skipped:
    command: "write:bad=1"
  done:
    command: "noop"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(guest.commands(), ["write:a.txt=1", "noop"]);
}

#[tokio::test]
async fn guest_file_changed_falls_through_when_the_guest_tree_is_unchanged() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  check:
    command: "noop"
    if:
      file-changed: done
  next:
    command: "write:b.txt=1"
  done:
    command: "noop"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(guest.commands(), ["noop", "write:b.txt=1", "noop"]);
}

#[tokio::test]
async fn guest_head_changed_jumps_after_a_commit_in_the_guest() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  commit:
    command: "commit:abc"
    if:
      head-changed: after
  middle:
    command: "write:mid=1"
  after:
    command: "noop"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(guest.commands(), ["commit:abc", "noop"]);
}

#[tokio::test]
async fn guest_head_unchanged_does_not_jump() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  check:
    command: "write:x=1"
    if:
      head-changed: after
  middle:
    command: "noop"
  after:
    command: "noop"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(guest.commands(), ["write:x=1", "noop", "noop"]);
}

#[tokio::test]
async fn guest_no_file_changes_failed_when_the_guest_tree_is_unchanged() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  implement:
    command: "noop"
    if:
      no-file-changes: failed
  next:
    command: "write:never=1"
"#;
    let error = run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .err()
        .unwrap_or_else(|| panic!("expected StepMadeNoFileChanges"));

    assert!(
        matches!(&error, CruiseError::StepMadeNoFileChanges(step) if step == "implement"),
        "{error:?}"
    );
    assert_eq!(guest.commands(), ["noop"]);
}

#[tokio::test]
async fn guest_no_file_changes_passes_when_the_guest_tree_changed() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  implement:
    command: "write:made=1"
    if:
      no-file-changes: failed
"#;
    let result = run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(result.failed, 0);
    assert_eq!(guest.commands(), ["write:made=1"]);
}

#[tokio::test]
async fn guest_parallel_children_run_their_commands_in_the_guest() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  fan:
    parallel:
      left:
        command: "write:left=1"
      right:
        command: "write:right=1"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    let mut commands = guest.commands();
    commands.sort();
    assert_eq!(commands, ["write:left=1", "write:right=1"]);
}

#[tokio::test]
async fn guest_command_receives_the_step_timeout() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  slow:
    command: "noop"
    timeout: "7"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(guest.lock().timeouts, [Some(Duration::from_secs(7))]);
}

#[tokio::test]
async fn guest_run_passes_workflow_env_to_each_command() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
env:
  GREETING: hello
steps:
  say:
    command: "noop"
"#;
    run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

    let envs = guest.lock().envs.clone();
    assert_eq!(envs.len(), 1);
    assert_eq!(envs[0].get("GREETING").map(String::as_str), Some("hello"));
}

#[tokio::test]
async fn guest_refuses_after_pr_before_any_command_starts() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  first:
    command: "write:a=1"
after-pr:
  publish:
    command: "noop"
"#;
    expect_refusal(
        run_on_guest(yaml, &guest, dir.path(), false).await,
        "after-pr",
    );
    assert_eq!(guest.commands(), Vec::<String>::new());
}

#[tokio::test]
async fn guest_refuses_exec_mode_before_any_command_starts() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  first:
    command: "write:a=1"
"#;
    expect_refusal(run_on_guest(yaml, &guest, dir.path(), true).await, "exec");
    assert_eq!(guest.commands(), Vec::<String>::new());
}

#[tokio::test]
async fn guest_refuses_prompt_steps_before_any_command_starts() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  first:
    command: "write:a=1"
  plan:
    prompt: "write a plan"
"#;
    expect_refusal(
        run_on_guest(yaml, &guest, dir.path(), false).await,
        "prompt",
    );
    assert_eq!(guest.commands(), Vec::<String>::new());
}

#[tokio::test]
async fn guest_refuses_when_exists_before_any_command_starts() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  first:
    command: "write:a=1"
  second:
    command: "noop"
    when:
      exists: "*.rs"
"#;
    expect_refusal(
        run_on_guest(yaml, &guest, dir.path(), false).await,
        "when.exists",
    );
    assert_eq!(guest.commands(), Vec::<String>::new());
}

#[tokio::test]
async fn guest_refuses_prompt_inside_a_parallel_block() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = r#"
command: [echo]
steps:
  fan:
    parallel:
      left:
        command: "write:left=1"
      right:
        prompt: "write"
"#;
    expect_refusal(
        run_on_guest(yaml, &guest, dir.path(), false).await,
        "prompt",
    );
    assert_eq!(guest.commands(), Vec::<String>::new());
}

/// A quality gate checks what the prompt left in the guest. The host's worktree
/// does not have it, and a guest-made file must not run here.
#[tokio::test]
async fn guest_quality_gates_run_in_the_guest() {
    let guest = Arc::new(FakeGuest::default());
    let gate = |command: &str| crate::quality_gate::ResolvedGate {
        command: command.into(),
        timeout: Some(Duration::from_millis(10)),
    };
    let gates = [gate("noop"), gate("fail"), gate("never")];
    let workspace = Workspace::Guest(guest.clone());
    let failure =
        crate::quality_gate::run_quality_gates(&gates, &HashMap::new(), None, None, &workspace)
            .await
            .unwrap_or_else(|error| panic!("{error}"))
            .unwrap_or_else(|| panic!("the failing gate passed"));
    assert_eq!(guest.commands(), ["noop", "fail"]);
    assert_eq!(failure.exit_code, Some(1));
    let feedback = crate::quality_gate::format_feedback(&failure, "step", 1, 2, None);
    assert!(
        feedback.contains("fail\n") && feedback.contains("boom"),
        "{feedback}"
    );

    let failure = crate::quality_gate::run_quality_gates(
        &[gate("hang")],
        &HashMap::new(),
        None,
        None,
        &workspace,
    )
    .await
    .unwrap_or_else(|error| panic!("{error}"))
    .unwrap_or_else(|| panic!("the hanging gate passed"));
    let feedback = crate::quality_gate::format_feedback(&failure, "step", 1, 2, None);
    assert!(feedback.contains("timed out"), "{feedback}");
}

/// Without a way into the guest a prompt fails. It never falls back to the host.
#[cfg(all(unix, feature = "microvm-experimental"))]
#[tokio::test]
async fn guest_prompt_steps_never_fall_back_to_the_host() {
    let dir = local_dir();
    let guest = Arc::new(FakeGuest::default());
    let yaml = "sdk: jcode\nmodel: fixture/model\nsteps:\n  write:\n    prompt: write\n";
    let error = run_on_guest(yaml, &guest, dir.path(), false)
        .await
        .err()
        .unwrap_or_else(|| panic!("the prompt ran without a guest"));
    assert!(
        error.to_string().contains("cannot run prompt steps"),
        "{error}"
    );
}
