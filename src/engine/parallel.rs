use indexmap::IndexMap;
use opentelemetry::trace::FutureExt as OtelFutureExt;
use serde::Serialize;

use super::{
    CancellationToken, CommandStepOptions, CruiseError, Duration, ExecutionContext, HashMap,
    Result, StepExecOutcome, StepKind, VariableStore, run_command_step, run_prompt_step,
    should_skip, should_skip_due_to_when,
};
use crate::config::StepConfig;
use crate::step_workspace::Workspace;

#[cfg(test)]
mod tests;

#[derive(Serialize)]
struct ChildResult {
    output: Option<String>,
    stderr: String,
    success: bool,
    skipped: bool,
}

/// A parallel block owns one execution-graph checkpoint. Branches only mutate private
/// variable stores; the parent publishes their results in declaration order.
/// All futures are drained, including during timeout/cancellation, so no child
/// process can keep modifying the workspace after the next step starts.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "parallel execution takes the step inputs plus the workspace"
)]
pub(super) async fn run_parallel_step(
    ctx: &ExecutionContext<'_>,
    children: &IndexMap<String, StepConfig>,
    vars: &mut VariableStore,
    inherited_env: &HashMap<String, String>,
    timeout: Option<Duration>,
    has_if_fail: bool,
    parent_name: &str,
    workspace: &Workspace,
) -> Result<StepExecOutcome> {
    let mut has_prompt = false;
    for child in children.values() {
        if matches!(StepKind::try_from(child.clone()), Ok(StepKind::Prompt(_)))
            && matches!(should_skip(child.skip.as_ref(), vars), Ok(false))
            && matches!(
                should_skip_due_to_when(child.when.as_ref(), vars, ctx.working_dir),
                Ok(false)
            )
        {
            has_prompt = true;
            break;
        }
    }
    let lease = if has_prompt {
        ctx.instructions.and_then(|inbox| {
            inbox.lease(
                parent_name,
                crate::instruction_inbox::DeliveryScope::ParallelBlock {
                    parent: parent_name.to_string(),
                },
            )
        })
    } else {
        None
    };
    super::log_instruction_lease(
        ctx,
        lease.as_ref(),
        parent_name,
        &format!("parallel:{parent_name}"),
    );
    let delivered_text = lease.as_ref().map(|lease| lease.block_text().to_owned());
    let cancel = ctx
        .cancel_token
        .map_or_else(CancellationToken::new, CancellationToken::child_token);
    let child_ctx = ExecutionContext {
        cancel_token: Some(&cancel),
        ..*ctx
    };
    let futures = children.iter().map(|(name, child)| {
        run_child(
            &child_ctx,
            child,
            vars.clone(),
            inherited_env,
            format!("{parent_name}/{name}"),
            delivered_text.as_deref(),
            workspace.clone(),
        )
    });
    let joined = futures::future::join_all(futures);
    tokio::pin!(joined);
    let (results, timed_out) = if let Some(duration) = timeout {
        if let Ok(results) = tokio::time::timeout(duration, &mut joined).await {
            (results, false)
        } else {
            let message = format!(
                "[{parent_name}] parallel step timed out after {}s",
                duration.as_secs()
            );
            if let Some(log) = ctx.on_step_log {
                log("stderr", &message);
            } else {
                crate::status_eprintln!("{message}");
            }
            cancel.cancel();
            (joined.await, true)
        }
    } else {
        (joined.await, false)
    };

    let (dispatched, prompt_success) = children
        .values()
        .zip(results.iter())
        .filter(|(child, _)| {
            matches!(
                StepKind::try_from((*child).clone()),
                Ok(StepKind::Prompt(_))
            )
        })
        .fold((false, true), |(dispatched, success), (_, result)| {
            (
                dispatched || matches!(result, Ok(output) if !output.skipped),
                success && result.is_ok(),
            )
        });
    let delivered = if dispatched && prompt_success {
        Ok(())
    } else {
        Err(CruiseError::Interrupted)
    };
    super::finish_instruction_lease(ctx, lease, parent_name, &delivered);
    if ctx
        .cancel_token
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(CruiseError::Interrupted);
    }
    finish_parallel_step(children, results, vars, has_if_fail, parent_name, timed_out)
}

fn finish_parallel_step(
    children: &IndexMap<String, StepConfig>,
    results: Vec<Result<ChildResult>>,
    vars: &mut VariableStore,
    has_if_fail: bool,
    parent_name: &str,
    timed_out: bool,
) -> Result<StepExecOutcome> {
    let mut outputs = IndexMap::new();
    let mut fatal_error = None;
    let mut stderr = Vec::new();
    for ((name, _), result) in children.iter().zip(results) {
        let output = match result {
            Ok(output) => output,
            Err(error) => {
                let message = error.to_string();
                // A block timeout cancels unfinished children, but the block
                // itself follows the same failure path as an ordinary timeout.
                let fatal = match &error {
                    CruiseError::CommitGuardViolation(_)
                    | CruiseError::MissingJcodeModel(_)
                    | CruiseError::PromptReplayBlocked(_) => true,
                    CruiseError::Interrupted => !timed_out,
                    CruiseError::StepTimeout { .. } => false,
                    _ => !has_if_fail,
                };
                if fatal && fatal_error.is_none() {
                    fatal_error = Some(error);
                }
                ChildResult {
                    output: None,
                    stderr: message,
                    success: false,
                    skipped: false,
                }
            }
        };
        if !output.stderr.is_empty() {
            stderr.push(format!("[{parent_name}/{name}] {}", output.stderr));
        }
        outputs.insert(name, output);
    }
    if timed_out {
        stderr.push(format!("[{parent_name}] parallel step timed out"));
    }
    let failed = timed_out || outputs.values().any(|output| !output.success);
    vars.set_prev_output(Some(serde_json::to_string(&outputs)?));
    vars.set_prev_stderr(Some(stderr.join("\n")));
    vars.set_prev_success(Some(!failed));
    vars.set_prev_input(None);
    if let Some(error) = fatal_error {
        return Err(error);
    }
    if timed_out {
        crate::telemetry::record_error_type("parallel_timeout");
    } else if failed {
        crate::telemetry::record_error_type("parallel_failed");
    }
    Ok(StepExecOutcome {
        option_next: None,
        failed,
        native_resync_required: false,
        skip_step_reason: None,
        advice: None,
    })
}

async fn run_child(
    ctx: &ExecutionContext<'_>,
    child: &StepConfig,
    vars: VariableStore,
    inherited_env: &HashMap<String, String>,
    name: String,
    delivered: Option<&str>,
    workspace: Workspace,
) -> Result<ChildResult> {
    let output_is_streamed = ctx.on_step_log.is_some() && crate::console_mode::has_status_sink();
    let log = |stream: &str, line: &str| {
        if let Some(log) = ctx.on_step_log {
            log(stream, &format!("[{name}] {line}"));
        }
        if !(output_is_streamed && matches!(stream, "stdout" | "stderr")) {
            crate::status_eprintln!("[{name}] {line}");
        }
    };
    if ctx
        .cancel_token
        .is_some_and(CancellationToken::is_cancelled)
    {
        return Err(CruiseError::Interrupted);
    }
    if should_skip(child.skip.as_ref(), &vars)?
        || should_skip_due_to_when(child.when.as_ref(), &vars, ctx.working_dir)?
    {
        log("info", "skipped");
        return Ok(ChildResult {
            output: None,
            stderr: String::new(),
            success: true,
            skipped: true,
        });
    }
    let attributes = [
        ("cruise.step.name", name.as_str()),
        (
            "cruise.step.type",
            if child.command.is_some() {
                "command"
            } else {
                "prompt"
            },
        ),
    ];
    let operation = crate::telemetry::Operation::start("step", &attributes);
    let result = run_child_inner(
        ctx,
        child,
        vars,
        inherited_env,
        &name,
        &log,
        delivered,
        &workspace,
    )
    .with_context(operation.context())
    .await;
    match &result {
        Ok(child) if !child.success => {
            operation.set_error_type("command_exit");
            operation.finish("failed");
        }
        _ => operation.finish_result(&result),
    }
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "child execution takes the same inputs as its parent plus the workspace"
)]
async fn run_child_inner(
    ctx: &ExecutionContext<'_>,
    child: &StepConfig,
    mut vars: VariableStore,
    inherited_env: &HashMap<String, String>,
    name: &str,
    log: &(dyn Fn(&str, &str) + Send + Sync),
    delivered: Option<&str>,
    workspace: &Workspace,
) -> Result<ChildResult> {
    let mut env = inherited_env.clone();
    for (key, value) in &child.env {
        // Inherited values were already resolved by the parent. Resolving them
        // again would reinterpret literal braces in input/environment values.
        env.insert(key.clone(), vars.resolve(value)?);
    }
    let timeout = child
        .timeout
        .as_deref()
        .map(crate::timeout::parse_timeout)
        .transpose()?;
    log("info", "started");
    let result = async {
        let success = match StepKind::try_from(child.clone())? {
            StepKind::Prompt(step) => {
                if step.instruction.is_some() && vars.input_is_empty() {
                    return Err(CruiseError::InvalidStepConfig(format!(
                        "parallel prompt child '{name}' with an instruction requires nonempty runtime input; supply input or use a preceding sequential instruction step"
                    )));
                }
                run_prompt_step(
                    &mut vars,
                    ctx.compiled,
                    &step,
                    ctx.rate_limit_retries,
                    &env,
                    ctx.cancel_token,
                    ctx.working_dir,
                    super::PromptStepOutput::Redirect(log),
                    timeout,
                    name,
                    ctx.usage_session_id,
                    false,
                    false,
                    delivered,
                    ctx.ask_handler,
                    workspace,
                )
                .await?;
                true
            }
            StepKind::Command(step) => {
                run_command_step(
                    &mut vars,
                    &step,
                    CommandStepOptions {
                        step_name: name,
                        accepted_exit_codes: None,
                        rate_limit_retries: ctx.rate_limit_retries,
                        env: &env,
                        working_dir: ctx.working_dir,
                        timeout,
                        on_step_log: Some(log),
                        cancel_token: ctx.cancel_token,
                        workspace,
                    },
                )
                .await?
            }
            StepKind::Option(_)
            | StepKind::Parallel(_)
            | StepKind::GitHubReview(_)
            | StepKind::SquashMerge => {
                return Err(CruiseError::InvalidStepConfig(format!(
                    "parallel child '{name}' must be a prompt or command step"
                )));
            }
        };
        Ok(ChildResult {
            output: vars.prev_output().map(str::to_string),
            stderr: vars.prev_stderr().unwrap_or_default().to_string(),
            success,
            skipped: false,
        })
    }
    .await;
    match &result {
        Ok(output) => log(
            "info",
            if output.success {
                "completed"
            } else {
                "failed"
            },
        ),
        Err(error) => log("stderr", &error.to_string()),
    }
    result
}
