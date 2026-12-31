use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use console::style;
use opentelemetry::trace::FutureExt as OtelFutureExt;

use crate::backend::jcode::step_conversation;
use crate::cancellation::CancellationToken;
use crate::condition::{should_skip, should_skip_due_to_when};
use crate::config::{FailAction, NoFileChangesAction, SkipCondition, WorkflowConfig};
use crate::error::{CruiseError, Result};
use crate::file_tracker::FileTracker;
use crate::graph::{ExecutionGraph, Transition, TransitionReason};
use crate::option_handler::OptionHandler;
use crate::step::prompt::StreamCallbacks;
use crate::step::{CommandStep, OptionStep, PromptStep, StepKind};
use crate::step_workspace::{CommandRun, Workspace};
use crate::variable::VariableStore;
use crate::workflow::CompiledWorkflow;

mod parallel;

#[cfg(all(test, unix))]
mod advisor_tests;

#[cfg(test)]
mod guest_tests;

/// Result of a completed `execute_steps` run.
pub struct ExecutionResult {
    pub run: usize,
    pub skipped: usize,
    pub failed: usize,
    pub reloaded_workflow: Option<ReloadedWorkflow>,
}

impl std::fmt::Debug for ExecutionResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExecutionResult")
            .field("run", &self.run)
            .field("skipped", &self.skipped)
            .field("failed", &self.failed)
            .field("has_reloaded_workflow", &self.reloaded_workflow.is_some())
            .finish()
    }
}

/// Immutable context shared across the execution loop.
///
/// Groups the "configuration" parameters that are threaded unchanged through
/// `execute_steps` -> `step_loop_iteration` -> `execute_step_kind`, keeping each
/// function's signature short enough that Clippy is happy.
pub struct ExecutionContext<'a> {
    pub instructions: Option<&'a crate::instruction_inbox::RunInbox>,
    pub compiled: &'a CompiledWorkflow,
    pub usage_session_id: Option<&'a str>,
    pub max_retries: usize,
    pub rate_limit_retries: usize,
    pub on_step_start: &'a (dyn Fn(&str) -> Result<()> + Send + Sync),
    pub cancel_token: Option<&'a CancellationToken>,
    pub option_handler: &'a dyn OptionHandler,
    pub ask_handler: Option<&'a Arc<dyn crate::ask_handler::AskHandler>>,
    pub config_reloader: Option<&'a (dyn Fn() -> Result<Option<ReloadedWorkflow>> + Send + Sync)>,
    /// Working directory for child processes spawned by prompt and command steps.
    /// When set, both the LLM subprocess and shell commands run with this as their `cwd`,
    /// ensuring that relative-path file writes land inside the `FileTracker` root.
    pub working_dir: Option<&'a std::path::Path>,
    /// Step names that the user selected to skip before execution.
    /// Applied in addition to YAML-configured skip conditions.
    pub skipped_steps: &'a [String],
    /// Resolved workflow flag values.
    pub flags: &'a crate::flags::FlagValues,
    /// Optional callback invoked for each streamed stdout/stderr line from prompt steps,
    /// plus engine-emitted progress lines on the `"info"` stream (step skips, edge
    /// transitions). First argument is `"stdout"`, `"stderr"`, or `"info"`; second is
    /// the line (trailing newline removed).
    #[expect(clippy::type_complexity)]
    pub on_step_log: Option<&'a (dyn Fn(&str, &str) + Send + Sync)>,
}

/// The complete runtime state needed when a config is hot-reloaded.
///
/// A compiled workflow carries the new model selection, while the retry policy
/// is kept separately because `PromptRun` intentionally has no policy field.
/// Returning both prevents a reloaded model array from using the policy from
/// the config that started the run.
#[derive(Clone)]
pub struct ReloadedWorkflow {
    pub compiled: CompiledWorkflow,
    pub retry_policy: Option<Arc<crate::retry::RetryPolicy>>,
}

/// Display metadata for the current checkpoint position.
///
/// Passed with the authoritative graph state before execution and after
/// transitions. At completion this identifies the last executed node.
pub struct NodeCheckpoint<'a> {
    /// Stable compiled-step identifier.
    pub node_id: &'a crate::graph::NodeId,
    /// Human-readable step name (unchanged from the compiled workflow).
    pub step_name: &'a str,
}

/// Mutable counters threaded through the execution loop.
struct LoopCounters {
    run: usize,
    skipped: usize,
    failed: usize,
}

type StepOutcome = Transition;
fn transition(target: Option<String>, reason: TransitionReason, budgeted: bool) -> Transition {
    Transition {
        target,
        reason,
        budgeted,
        native_resync: false,
        group_retry: None,
    }
}

/// Outcome of executing a single step kind.
pub(crate) struct StepExecOutcome {
    /// Next step chosen by an option step (if any).
    pub option_next: Option<String>,
    /// True if the step failed (unaccepted non-zero command exit, prompt error, or timeout).
    pub failed: bool,
    /// True only when native squash merge requires base resynchronization.
    pub native_resync_required: bool,
    /// Reason captured from a successful `skip_step` tool call (jcode mode only;
    /// see [`crate::sdk_tools::skip_step_tool`]). `Some` means the agent
    /// explicitly declared that making no file changes this turn was
    /// deliberate, which disables `if.no-file-changes` `failed` / `retry` for
    /// this attempt exactly like the output marker
    /// ([`detect_no_changes_marker`]).
    pub skip_step_reason: Option<String>,
    pub advice: Option<String>,
}

pub(crate) struct CommandStepOptions<'a> {
    step_name: &'a str,
    accepted_exit_codes: Option<&'a [u8]>,
    rate_limit_retries: usize,
    env: &'a HashMap<String, String>,
    working_dir: Option<&'a std::path::Path>,
    timeout: Option<Duration>,
    on_step_log: Option<&'a crate::step::command::StepLogCallback<'a>>,
    cancel_token: Option<&'a CancellationToken>,
    workspace: &'a Workspace,
}

/// Check whether the group containing `current_step` has exhausted its retry budget.
///
/// Returns `Some(StepOutcome)` when the group should be skipped entirely.
fn check_group_retry_skip(
    compiled: &CompiledWorkflow,
    current_step: &str,
    step_call_site: Option<&str>,
    group_retry_counts: &HashMap<String, usize>,
    counters: &mut LoopCounters,
) -> Option<StepOutcome> {
    let call_site = step_call_site?;
    let meta = compiled.invocations.get(call_site)?;
    let is_first = meta.first_step == current_step;
    if !is_first {
        return None;
    }
    let max = meta.max_retries?;
    if group_retry_counts.get(call_site).copied().unwrap_or(0) < max {
        return None;
    }
    crate::status_eprintln!(
        "  {} group '{}' max retries ({}) reached, skipping",
        style("->").yellow(),
        call_site,
        max
    );
    let count = meta.step_count;
    counters.skipped += count;
    let next = get_next_step(&compiled.steps, &meta.last_step, None);
    Some(transition(
        next,
        TransitionReason::GroupRetryExhausted,
        false,
    ))
}

/// Read the current git HEAD, recording unreadable or unborn HEADs as `None`.
pub(crate) fn current_git_head(working_dir: Option<&Path>) -> Option<String> {
    let mut command = Command::new("git");
    command.args(["rev-parse", "--verify", "HEAD"]);
    if let Some(working_dir) = working_dir {
        command.current_dir(working_dir);
    }
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let head = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!head.is_empty()).then_some(head)
}

/// Take pre-execution file snapshots (per-step, per-group, and per-attempt NFC) as needed.
async fn take_pre_snapshots(
    compiled: &CompiledWorkflow,
    tracker: &mut FileTracker,
    current_step: &str,
    step_call_site: Option<&str>,
    if_condition: Option<&crate::config::IfCondition>,
) -> Result<Option<String>> {
    if let Some(if_condition) = if_condition
        && if_condition.file_changed.is_some()
        && if_condition.no_file_changes.is_none()
    {
        tracker.snapshot_workspace(current_step).await?;
    }
    let nfc_key = if if_condition.is_some_and(|condition| condition.no_file_changes.is_some()) {
        let key = nfc_snapshot_key(current_step);
        tracker.snapshot_workspace(&key).await?;
        Some(key)
    } else {
        None
    };
    if let Some(call_site) = step_call_site {
        let meta = compiled.invocations.get(call_site);
        let is_first = meta.is_some_and(|m| m.first_step == current_step);
        if is_first
            && let Some(invoc) = meta
            && invoc
                .if_condition
                .as_ref()
                .is_some_and(|c| c.file_changed.is_some())
        {
            tracker
                .snapshot_workspace(&group_snapshot_key(call_site))
                .await?;
        }
    }
    Ok(nfc_key)
}

/// Determine the next-step override from file and commit change conditions after step execution.
#[expect(
    clippy::too_many_arguments,
    reason = "transition checks use independent workflow and execution inputs"
)]
async fn resolve_if_next(
    compiled: &CompiledWorkflow,
    tracker: &FileTracker,
    workspace: &Workspace,
    head_before: Option<&Option<String>>,
    if_condition: Option<&crate::config::IfCondition>,
    current_step: &str,
    step_call_site: Option<&str>,
    working_dir: Option<&Path>,
    step_succeeded: bool,
) -> Result<Option<(String, bool)>> {
    // Per-step file-changed check.
    if let Some(target) = if_condition.and_then(|condition| condition.file_changed.as_deref())
        && if_condition.is_some_and(|condition| condition.no_file_changes.is_none())
    {
        if tracker.files_changed_since(current_step).await? {
            crate::status_eprintln!(
                "  {} files changed, jumping to: {}",
                style("R").cyan(),
                target
            );
            return Ok(Some((target.to_string(), false)));
        }
        crate::status_eprintln!(
            "  {} no file changes (if.file-changed check)",
            style(".").dim()
        );
    }
    if step_succeeded
        && let Some(target) = if_condition.and_then(|condition| condition.head_changed.as_deref())
    {
        if head_before != Some(&workspace.head(working_dir).await?) {
            crate::status_eprintln!(
                "  {} git HEAD changed, jumping to: {}",
                style("R").cyan(),
                target
            );
            return Ok(Some((target.to_string(), false)));
        }
        crate::status_eprintln!(
            "  {} git HEAD unchanged (if.head-changed check)",
            style(".").dim()
        );
    }
    // Group file-changed check.
    let Some(call_site) = step_call_site else {
        return Ok(None);
    };
    let meta = compiled.invocations.get(call_site);
    let is_last = meta.is_some_and(|m| m.last_step == current_step);
    if !is_last {
        return Ok(None);
    }
    let Some(invoc) = meta else { return Ok(None) };
    let Some(if_cond) = &invoc.if_condition else {
        return Ok(None);
    };
    let Some(target) = &if_cond.file_changed else {
        return Ok(None);
    };
    if tracker
        .files_changed_since(&group_snapshot_key(call_site))
        .await?
    {
        crate::status_eprintln!(
            "  {} files changed in group '{}', jumping to: {}",
            style("R").cyan(),
            call_site,
            target
        );
        Ok(Some((target.clone(), true)))
    } else {
        crate::status_eprintln!(
            "  {} no file changes in group '{}'",
            style(".").dim(),
            call_site
        );
        Ok(None)
    }
}

/// Compatibility entry point for library clients using the former DAG API.
///
/// # Errors
/// Propagates checkpoint, execution and loop-protection errors.
pub async fn execute_steps_with_dag(
    ctx: &ExecutionContext<'_>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    graph: &mut ExecutionGraph,
    start: &crate::graph::NodeId,
    checkpoint: &(dyn Fn(&NodeCheckpoint<'_>, &ExecutionGraph) -> Result<()> + Send + Sync),
) -> Result<ExecutionResult> {
    if graph.state.current.is_none() && !graph.state.completed {
        graph.state.runtime = capture_runtime(vars, tracker);
        graph.state.current = Some(start.clone());
    }
    execute_steps_with_graph(ctx, vars, tracker, graph, checkpoint).await
}

fn capture_runtime(vars: &VariableStore, tracker: &FileTracker) -> crate::graph::NodeRuntime {
    crate::graph::NodeRuntime {
        prev_output: vars.prev_output().map(str::to_owned),
        prev_input: vars.prev_input().map(str::to_owned),
        prev_stderr: vars.prev_stderr().map(str::to_owned),
        prev_success: vars.prev_success(),
        quality_gate_feedback: vars.quality_gate_feedback().map(str::to_owned),
        file_snapshots: tracker.snapshots(),
        visited_at: None,
    }
}

fn save_checkpoint(
    graph: &ExecutionGraph,
    last: &str,
    checkpoint: &(dyn Fn(&NodeCheckpoint<'_>, &ExecutionGraph) -> Result<()> + Send + Sync),
) -> Result<()> {
    let id = graph.state.current.as_deref().unwrap_or(last);
    let node = graph
        .nodes
        .get(id)
        .ok_or_else(|| CruiseError::StepNotFound(id.into()))?;
    checkpoint(
        &NodeCheckpoint {
            node_id: &node.id,
            step_name: &node.step_name,
        },
        graph,
    )
}

/// Execute a fixed graph using its authoritative, resumable runtime state.
/// Checkpoints precede side effects and follow accepted or rejected transitions.
///
/// # Errors
/// Propagates checkpoint failures, invalid transitions and step errors.
pub async fn execute_steps_with_graph(
    ctx: &ExecutionContext<'_>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    graph: &mut ExecutionGraph,
    checkpoint: &(dyn Fn(&NodeCheckpoint<'_>, &ExecutionGraph) -> Result<()> + Send + Sync),
) -> Result<ExecutionResult> {
    execute_steps_with_graph_mode(ctx, vars, tracker, graph, checkpoint, false).await
}

pub(crate) async fn execute_steps_with_graph_mode(
    ctx: &ExecutionContext<'_>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    graph: &mut ExecutionGraph,
    checkpoint: &(dyn Fn(&NodeCheckpoint<'_>, &ExecutionGraph) -> Result<()> + Send + Sync),
    exec: bool,
) -> Result<ExecutionResult> {
    let operation = crate::telemetry::Operation::start("workflow", &[]);
    let context = operation.context();
    let result = async {
        tracker.workspace().check_supported(ctx.compiled, exec)?;
        execute_steps_with_graph_inner(ctx, vars, tracker, graph, checkpoint, exec).await
    }
    .with_context(context)
    .await;
    match &result {
        Ok(result) if result.failed > 0 => operation.finish("failed"),
        _ => operation.finish_result(&result),
    }
    result
}

#[expect(clippy::too_many_lines, reason = "checkpointed execution loop")]
async fn execute_steps_with_graph_inner(
    ctx: &ExecutionContext<'_>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    graph: &mut ExecutionGraph,
    checkpoint: &(dyn Fn(&NodeCheckpoint<'_>, &ExecutionGraph) -> Result<()> + Send + Sync),
    exec: bool,
) -> Result<ExecutionResult> {
    if graph.version != crate::graph::CHECKPOINT_VERSION {
        return Err(CruiseError::Other(
            "legacy graph cannot resume safely; explicitly restart the session".into(),
        ));
    }
    let workflow_start = Instant::now();
    let mut reloaded: Option<ReloadedWorkflow> = None;
    let mut state = LoopState {
        counters: LoopCounters {
            run: 0,
            skipped: 0,
            failed: if exec {
                graph
                    .state
                    .exec_failure
                    .as_ref()
                    .map_or(0, |failure| failure.unresolved)
            } else {
                0
            },
        },
    };
    if graph.state.current.is_some() || graph.state.completed {
        let runtime = &graph.state.runtime;
        vars.set_prev_output(runtime.prev_output.clone());
        vars.set_prev_input(runtime.prev_input.clone());
        vars.set_prev_stderr(runtime.prev_stderr.clone());
        vars.set_prev_success(runtime.prev_success);
        vars.set_quality_gate_feedback(runtime.quality_gate_feedback.clone());
        tracker.restore_snapshots(runtime.file_snapshots.clone());
    } else {
        graph.state.current = Some(graph.start.clone());
    }
    let mut checkpointed = false;
    while !graph.state.completed {
        let current = graph.state.current.clone().ok_or_else(|| {
            CruiseError::Other("graph checkpoint has no execution position".into())
        })?;
        if let Some(reloader) = ctx.config_reloader
            && let Some(new_workflow) = reloader()?
        {
            if new_workflow.compiled.steps.contains_key(&current) {
                if graph.state.pending.is_none() {
                    graph.state.runtime = capture_runtime(vars, tracker);
                }
                let mut replacement =
                    crate::graph::build_graph(&new_workflow.compiled, ctx.max_retries)?;
                if let Err(error) = replacement.validate_exec_failure(graph) {
                    crate::status_eprintln!(
                        "config reload ignored: {error}; continuing the existing graph"
                    );
                } else {
                    replacement.restore_for_reload(graph)?;
                    crate::graph::validation::validate_workflow(
                        &new_workflow.compiled,
                        &replacement,
                        &current,
                        &crate::flags::preflight_skips(
                            &new_workflow.compiled,
                            ctx.flags,
                            ctx.skipped_steps,
                        ),
                    )?;
                    *graph = replacement;
                    tracker.restore_snapshots(graph.state.runtime.file_snapshots.clone());
                    reloaded = Some(new_workflow);
                    checkpointed = false;
                }
            } else {
                crate::status_eprintln!(
                    "config reload ignored: current step '{current}' was removed; continuing the existing graph"
                );
            }
        }
        let compiled = reloaded
            .as_ref()
            .map_or(ctx.compiled, |workflow| &workflow.compiled);
        let active_ctx = ExecutionContext {
            compiled,
            config_reloader: None,
            ..*ctx
        };
        if graph.state.pending.is_none() {
            graph.state.runtime = capture_runtime(vars, tracker);
        }
        if !checkpointed {
            save_checkpoint(graph, &current, checkpoint)?;
        }
        if ctx
            .cancel_token
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CruiseError::Interrupted);
        }
        let outcome = if let Some(pending) = graph.state.pending.clone() {
            pending
        } else {
            let self_retry_spent = graph
                .state
                .edge_counts
                .get(&(current.clone(), current.clone()))
                .map_or(0, |count| count.budgeted_traversals);
            let failures_before = state.counters.failed;
            let result = if let Some(workflow) = &reloaded {
                crate::retry::with_active_policy(
                    workflow.retry_policy.clone(),
                    step_loop_iteration(
                        &active_ctx,
                        vars,
                        tracker,
                        &current,
                        &graph.state.group_counts,
                        self_retry_spent,
                        &mut state,
                    ),
                )
                .await
            } else {
                step_loop_iteration(
                    &active_ctx,
                    vars,
                    tracker,
                    &current,
                    &graph.state.group_counts,
                    self_retry_spent,
                    &mut state,
                )
                .await
            };
            let outcome = result?;
            // Failure handlers have already adjusted the count. The graph still
            // holds the runtime and traversal totals from before this attempt.
            let new_exec_failure = exec && state.counters.failed > failures_before;
            if !new_exec_failure
                && ctx
                    .cancel_token
                    .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(CruiseError::Interrupted);
            }
            if new_exec_failure {
                let unresolved = state.counters.failed;
                let state = &mut graph.state;
                if let Some(failure) = &mut state.exec_failure {
                    failure.unresolved = unresolved;
                } else {
                    state.exec_failure = Some(crate::graph::ExecFailure {
                        unresolved,
                        node: current.clone(),
                        runtime: std::mem::take(&mut state.runtime),
                        edge_counts: state.edge_counts.clone(),
                        group_counts: state.group_counts.clone(),
                    });
                }
            }
            graph.state.runtime = capture_runtime(vars, tracker);
            graph
                .nodes
                .get_mut(&current)
                .ok_or_else(|| CruiseError::StepNotFound(current.clone()))?
                .runtime
                .visited_at = Some(crate::session::current_iso8601());
            graph.state.pending = Some(outcome.clone());
            outcome
        };
        if let Err(error) = accept_transition(&active_ctx, graph, &current, &outcome) {
            save_checkpoint(graph, &current, checkpoint)?;
            return Err(error);
        }
        // Commit before reload, cancellation, or any further side effect.
        save_checkpoint(graph, &current, checkpoint)?;
        checkpointed = true;
        if exec
            && ctx
                .cancel_token
                .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(CruiseError::Interrupted);
        }
    }
    let c = &state.counters;
    crate::status_eprintln!(
        "\n{} ({} run, {} skipped, {} failed) [{}]",
        style("v workflow complete").green().bold(),
        c.run,
        c.skipped,
        c.failed,
        format_duration(workflow_start.elapsed())
    );
    Ok(ExecutionResult {
        run: c.run,
        skipped: c.skipped,
        failed: c.failed,
        reloaded_workflow: reloaded,
    })
}

fn accept_transition(
    ctx: &ExecutionContext<'_>,
    graph: &mut ExecutionGraph,
    from: &str,
    transition: &Transition,
) -> Result<()> {
    let node = graph
        .nodes
        .get(from)
        .ok_or_else(|| CruiseError::StepNotFound(from.into()))?;
    if !node.successors.iter().any(|edge| {
        edge.target == transition.target && edge.reason.matches_execution(&transition.reason)
    }) {
        return Err(CruiseError::Other(format!(
            "graph has no transition from '{from}' to {:?} for {:?}",
            transition.target, transition.reason
        )));
    }
    if let Some(to) = &transition.target {
        let key = (from.to_string(), to.clone());
        let count = graph
            .state
            .edge_counts
            .get(&key)
            .cloned()
            .unwrap_or_default();
        if transition.budgeted && count.budgeted_traversals >= ctx.max_retries {
            let mut edges: Vec<_> = graph
                .state
                .edge_counts
                .iter()
                .map(|((from, to), count)| (from.clone(), to.clone(), count.budgeted_traversals))
                .collect();
            edges.sort_by_key(|edge| std::cmp::Reverse(edge.2));
            let effective_skips =
                crate::flags::preflight_skips(ctx.compiled, ctx.flags, ctx.skipped_steps);
            let skipped_steps = effective_skips
                .iter()
                .filter(|step| {
                    step.as_str() == from
                        || *step == to
                        || edges.iter().any(|(f, t, _)| f == *step || t == *step)
                })
                .cloned()
                .collect();
            return Err(CruiseError::LoopProtection {
                from: from.into(),
                to: to.clone(),
                max_retries: ctx.max_retries,
                edge_counts: edges,
                skipped_steps,
            });
        }
        let traversals = count
            .traversals
            .checked_add(1)
            .ok_or_else(|| CruiseError::Other("edge traversal counter overflow".into()))?;
        let budgeted_traversals = count
            .budgeted_traversals
            .checked_add(usize::from(transition.budgeted))
            .ok_or_else(|| CruiseError::Other("edge budget counter overflow".into()))?;
        let group_count = transition
            .group_retry
            .as_ref()
            .map(|site| {
                graph
                    .state
                    .group_counts
                    .get(site)
                    .copied()
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| CruiseError::Other("group retry counter overflow".into()))
            })
            .transpose()?;
        if transition.native_resync {
            reset_after_pr_pass_budgets(ctx, graph, from, transition, &key)?;
        }
        graph.state.edge_counts.insert(
            key,
            crate::graph::EdgeCounter {
                traversals,
                budgeted_traversals,
            },
        );
        if let Some((site, count)) = transition.group_retry.as_ref().zip(group_count) {
            graph.state.group_counts.insert(site.clone(), count);
        }
        let line = format!(
            "-> {from} -> {to} [{}] (edge {budgeted_traversals}/{})",
            transition.reason.label(),
            ctx.max_retries
        );
        crate::status_eprintln!("  {line}");
        if let Some(log) = ctx.on_step_log {
            log("info", &line);
        }
    }
    graph.state.current.clone_from(&transition.target);
    graph.state.completed = transition.target.is_none();
    graph.state.pending = None;
    Ok(())
}
fn reset_after_pr_pass_budgets(
    ctx: &ExecutionContext<'_>,
    graph: &mut ExecutionGraph,
    from: &str,
    transition: &Transition,
    resync_edge: &(String, String),
) -> Result<()> {
    if ctx
        .compiled
        .steps
        .get(from)
        .is_none_or(|step| step.squash_merge != Some(true))
        || !matches!(
            (&transition.reason, transition.target.as_deref()),
            (TransitionReason::IfFailGoto { target }, Some(to)) if target == to
        )
    {
        return Err(CruiseError::Other(format!(
            "invalid native resync transition from '{from}'"
        )));
    }
    for (edge, counter) in &mut graph.state.edge_counts {
        if edge != resync_edge {
            counter.budgeted_traversals = 0;
        }
    }
    graph.state.group_counts.clear();
    Ok(())
}

struct LoopState {
    counters: LoopCounters,
}

/// Execute one iteration of the step loop, returning the next step or Done.
#[expect(
    clippy::too_many_lines,
    reason = "step loop logic is inherently complex"
)]
async fn step_loop_iteration(
    ctx: &ExecutionContext<'_>,
    vars: &mut VariableStore,
    tracker: &mut FileTracker,
    current_step: &str,
    group_retry_counts: &HashMap<String, usize>,
    self_retry_spent: usize,
    state: &mut LoopState,
) -> Result<StepOutcome> {
    let step_config = ctx
        .compiled
        .steps
        .get(current_step)
        .ok_or_else(|| CruiseError::StepNotFound(current_step.to_string()))?;
    if step_config.advisor
        && let Some(output_file) = step_config.output_file.as_deref()
    {
        crate::advisor::invalidate(vars.artifacts_root(), output_file)?;
    }
    let workspace = tracker.workspace().clone();
    let step_call_site = ctx
        .compiled
        .step_to_invocation
        .get(current_step)
        .map(std::string::String::as_str);

    if let Some(outcome) = check_group_retry_skip(
        ctx.compiled,
        current_step,
        step_call_site,
        group_retry_counts,
        &mut state.counters,
    ) {
        vars.set_quality_gate_feedback(None);
        return Ok(outcome);
    }

    // Flags are evaluated first so a disabled chunk never touches `skip` variables or `when` globs.
    let flag_skip = crate::flags::is_disabled(step_config.flag.as_ref(), ctx.flags);
    let mut static_skip = flag_skip;
    if !static_skip {
        for guard in &step_config.call_guards {
            if should_skip(guard.skip.as_ref(), vars)? {
                static_skip = true;
                break;
            }
        }
    }
    static_skip = static_skip
        || should_skip(step_config.skip.as_ref(), vars)?
        || ctx.skipped_steps.iter().any(|s| s == current_step);
    // Only evaluate glob I/O when the step is not already unconditionally skipped.
    let mut when_skip = false;
    if !static_skip {
        for guard in &step_config.call_guards {
            if should_skip_due_to_when(guard.when.as_ref(), vars, ctx.working_dir)? {
                when_skip = true;
                break;
            }
        }
        when_skip =
            when_skip || should_skip_due_to_when(step_config.when.as_ref(), vars, ctx.working_dir)?;
    }

    if static_skip || when_skip {
        vars.set_quality_gate_feedback(None);
        state.counters.skipped += 1;
        let skip_label = if flag_skip {
            let flag = step_config
                .flag
                .as_ref()
                .map(|flag| flag.as_slice().join(", "))
                .unwrap_or_default();
            format!("{current_step} (flag '{flag}' is off)")
        } else if when_skip {
            format!("{current_step} (no files match when.exists)")
        } else {
            current_step.to_string()
        };
        // sakoku-ignore-next-line
        crate::status_eprintln!("{} skipping: {}", style("→").yellow(), skip_label);
        if let Some(log) = ctx.on_step_log {
            log("info", &format!("skipping: {skip_label}"));
        }
        // When the first substep of a group with file-changed is user-skipped,
        // the normal "before" snapshot is never taken (it happens in the
        // non-skip path below). Take it here so the group-level file-changed
        // comparison still works for the remaining substeps.
        if let Some(call_site) = step_call_site
            && let Some(meta) = ctx.compiled.invocations.get(call_site)
            && meta.first_step == current_step
            && meta
                .if_condition
                .as_ref()
                .is_some_and(|c| c.file_changed.is_some())
        {
            tracker
                .snapshot_workspace(&group_snapshot_key(call_site))
                .await?;
        }
        return Ok(transition(
            get_next_step(&ctx.compiled.steps, current_step, None),
            TransitionReason::SkipFallback,
            false,
        ));
    }

    crate::status_eprintln!(
        "\n{} {}",
        style(">").cyan().bold(),
        style(current_step).bold()
    );
    (ctx.on_step_start)(current_step)?;

    // Check for cancellation after saving state (allows resume from this step later).
    // This must happen after `on_step_start` so the caller can persist which step to resume at.
    if let Some(token) = ctx.cancel_token
        && token.is_cancelled()
    {
        return Err(CruiseError::Interrupted);
    }

    let step_start = Instant::now();
    let step_next = step_config.next.clone();
    let merged_env = resolve_env(&ctx.compiled.env, &step_config.env, vars)?;
    let kind = StepKind::try_from(step_config.clone())?;
    let if_cond = step_config.if_condition.as_ref();
    let nfc_cond = if_cond.and_then(|c| c.no_file_changes.as_ref());
    let if_fail = if_cond.and_then(|c| c.fail.as_ref());

    let timeout_duration: Option<Duration> = step_config
        .timeout
        .as_deref()
        .map(crate::timeout::parse_timeout)
        .transpose()?;
    let attributes = [
        ("cruise.step.name", current_step),
        (
            "cruise.step.type",
            match kind {
                StepKind::Prompt(_) => "prompt",
                StepKind::Command(_) => "command",
                StepKind::Option(_) => "option",
                StepKind::Parallel(_) => "parallel",
                StepKind::GitHubReview(_) => "github_review",
                StepKind::SquashMerge => "squash_merge",
            },
        ),
    ];
    let operation = crate::telemetry::Operation::start("step", &attributes);
    let mut failed_attempt = false;
    let result: Result<StepOutcome> = async {
        let head_before = if if_cond.is_some_and(|condition| condition.head_changed.is_some()) {
            Some(workspace.head(ctx.working_dir).await?)
        } else {
            None
        };
        let nfc_key =
            take_pre_snapshots(ctx.compiled, tracker, current_step, step_call_site, if_cond)
                .await?;

        // A quality-gate retry repeats this step, so it must render the same
        // inputs, not the output the gate just rejected.
        let step_inputs = step_config.quality_gates.is_some().then(|| {
            (
                vars.prev_output().map(str::to_owned),
                vars.prev_stderr().map(str::to_owned),
                vars.prev_input().map(str::to_owned),
            )
        });
        let outcome = execute_step_kind_inner(
            ctx,
            &kind,
            vars,
            &merged_env,
            step_start,
            &mut state.counters.failed,
            timeout_duration,
            if_fail.is_some(),
            nfc_cond.is_some(),
            current_step,
            step_config.allow_commit,
            &workspace,
        )
        .await?;
        state.counters.run += 1;

        let (nfc_failed, nfc_retry) = if let Some(ref key) = nfc_key
            && let Some(nfc) = nfc_cond
            && !tracker.files_changed_since(key).await?
        {
            // The agent can declare that making no file changes this turn was a
            // deliberate, correct decision -- either via the `skip_step` SDK tool
            // (`outcome.skip_step_reason`) or the `NO_CHANGES_INTENTIONAL:` output
            // marker, which works on every backend. Either one disables both
            // actions below for this attempt; a declaration is always
            // logged so it stays visible even though it changes behavior silently
            // from the workflow's point of view.
            let declared_reason = if step_config.advisor {
                None
            } else {
                resolve_declared_no_changes(outcome.skip_step_reason.clone(), vars.prev_output())
            };
            if let Some(reason) = declared_reason {
                let msg = format!("intentional no-changes declared: {reason}");
                crate::status_eprintln!("  {} {msg}", style("i").cyan());
                if let Some(log) = ctx.on_step_log {
                    log("info", &msg);
                }
                (false, false)
            } else {
                match nfc {
                    NoFileChangesAction::Failed => (true, false),
                    NoFileChangesAction::Retry => {
                        crate::status_eprintln!(
                            "  {} no file changes, will retry (if.no-file-changes: retry)",
                            style("R").cyan()
                        );
                        (false, true)
                    }
                }
            }
        } else {
            (false, false)
        };

        let step_failed = outcome.failed || nfc_failed;
        failed_attempt = step_failed || nfc_retry;
        if nfc_failed || nfc_retry {
            crate::telemetry::record_error_type("step_no_file_changes");
        }

        let mut if_fail_next: Option<String> = None;
        let mut if_fail_retry = false;

        let native_resync_required = outcome.native_resync_required;
        if step_failed {
            match if_fail {
                Some(FailAction::Goto(name)) => {
                    // A failure handled by an explicit if.fail jump is part of a
                    // successful recovery path, not an unresolved workflow
                    // failure. Keep the attempt visible in the step log, but do
                    // not report it in ExecutionResult::failed.
                    if outcome.failed {
                        state.counters.failed -= 1;
                    }
                    crate::status_eprintln!(
                        "  {} step failed, jumping to: {}",
                        style("R").cyan(),
                        name
                    );
                    if_fail_next = Some(name.clone());
                }
                Some(FailAction::Detailed(d)) if d.retry => {
                    // This attempt is recovered by the retry path. Keep failed
                    // limited to unresolved failures rather than counting an
                    // intermediate attempt as a failed workflow.
                    if outcome.failed {
                        state.counters.failed -= 1;
                    }
                    crate::status_eprintln!(
                        "  {} step failed, will retry (if.fail.retry)",
                        style("R").cyan()
                    );
                    if_fail_retry = true;
                }
                _ => {
                    if nfc_failed {
                        return Err(CruiseError::StepMadeNoFileChanges(current_step.to_string()));
                    }
                }
            }
        }

        let mut gate_retry = false;
        let mut gate_feedback = None;
        // Quality gates run only after an accepted agent attempt, before its
        // selected transition can take effect.
        if !step_failed
            && !nfc_retry
            && let Some(gates) = &step_config.quality_gates
        {
            // Resolve each gate only when it is reached. A failing earlier gate
            // must not be masked by an unresolved variable in a later command.
            let mut failure = None;
            for gate_config in gates {
                let gate = crate::quality_gate::ResolvedGate {
                    command: vars.resolve(&gate_config.command)?,
                    timeout: gate_config
                        .timeout
                        .as_deref()
                        .map(crate::timeout::parse_timeout)
                        .transpose()?,
                };
                failure = crate::quality_gate::run_quality_gates(
                    &[gate],
                    &merged_env,
                    ctx.working_dir,
                    ctx.cancel_token,
                    &workspace,
                )
                .await?
                .map(|failure| (failure, gate_config.stop_exit_codes.as_deref()));
                if failure.is_some() {
                    break;
                }
            }
            if let Some((failure, stop_exit_codes)) = failure {
                failed_attempt = true;
                // A listed stop status means retrying the prompt cannot help
                // (for example, missing prerequisites); it bypasses retries and
                // if.fail, and a resume reruns this step.
                if failure.stops(stop_exit_codes) {
                    vars.set_quality_gate_feedback(None);
                    return Err(CruiseError::QualityGateStopped {
                        step: current_step.to_string(),
                        command: crate::telemetry::stderr::sanitize(&failure.command).body,
                        reason: failure.stop_reason(),
                    });
                }
                let attempt = self_retry_spent.saturating_add(1);
                let feedback = crate::quality_gate::format_feedback(
                    &failure,
                    current_step,
                    attempt,
                    ctx.max_retries.saturating_add(1),
                    // The guest cannot read a log file on this host.
                    vars.artifacts_root()
                        .filter(|_| matches!(workspace, Workspace::Local)),
                );
                if self_retry_spent < ctx.max_retries {
                    gate_feedback = Some(feedback);
                    gate_retry = true;
                    crate::status_eprintln!(
                        "  {} quality gate failed, will retry",
                        style("R").cyan()
                    );
                } else if let Some(FailAction::Goto(name)) = if_fail {
                    crate::status_eprintln!(
                        "  {} quality gate failed, jumping to: {}",
                        style("R").cyan(),
                        name
                    );
                    if_fail_next = Some(name.clone());
                } else {
                    vars.set_quality_gate_feedback(None);
                    return Err(CruiseError::QualityGateExhausted {
                        step: current_step.to_string(),
                        command: crate::telemetry::stderr::sanitize(&failure.command).body,
                        attempts: attempt,
                    });
                }
            }
        }

        let if_next = if if_fail_next.is_none() && !if_fail_retry && !gate_retry {
            resolve_if_next(
                ctx.compiled,
                tracker,
                &workspace,
                head_before.as_ref(),
                if_cond,
                current_step,
                step_call_site,
                ctx.working_dir,
                !step_failed,
            )
            .await?
        } else {
            None
        };

        let group_retry = if if_next.as_ref().is_some_and(|(_, group)| *group) {
            step_call_site.map(str::to_owned)
        } else {
            None
        };
        let reason = if let Some(target) = &if_fail_next {
            TransitionReason::IfFailGoto {
                target: crate::graph::resolve_target(ctx.compiled, target)?,
            }
        } else if if_fail_retry {
            TransitionReason::IfFailRetry
        } else if gate_retry {
            TransitionReason::QualityGateRetry
        } else if let Some((target, group)) = &if_next {
            let target = crate::graph::resolve_target(ctx.compiled, target)?;
            if *group {
                TransitionReason::GroupRetry { target }
            } else if if_cond.is_some_and(|condition| condition.head_changed.is_some()) {
                TransitionReason::IfHeadChanged { target }
            } else {
                TransitionReason::IfFileChanged { target }
            }
        } else if nfc_retry {
            TransitionReason::IfNoFileChangesRetry
        } else if step_config.option.is_some() {
            TransitionReason::OptionChoice {
                selector: String::new(),
            }
        } else if step_next.is_some() {
            TransitionReason::Next
        } else {
            TransitionReason::Sequential
        };
        let native_resync = native_resync_required && if_fail_next.is_some();
        let unhandled_failure = outcome.failed && if_fail_next.is_none() && !if_fail_retry;
        let effective_next = if_fail_next
            .or(if_fail_retry.then(|| current_step.to_string()))
            .or(gate_retry.then(|| current_step.to_string()))
            .or(if_next.map(|(target, _)| target))
            .or(nfc_retry.then(|| current_step.to_string()))
            .or(outcome.option_next)
            .or(step_next);
        let next = get_next_step(&ctx.compiled.steps, current_step, effective_next.as_deref());
        // Only a recovery step that will actually run resolves the failure: a stale
        // `prev.success` (e.g. after a command timeout) or a `when` guard can skip it.
        if unhandled_failure
            && vars.prev_success() == Some(false)
            && next
                .as_ref()
                .and_then(|next| ctx.compiled.steps.get(next))
                .is_some_and(|config| {
                    config.when.is_none()
                        && matches!(
                            config.skip.as_ref(),
                            Some(SkipCondition::Variable(name)) if name == "prev.success"
                        )
                })
        {
            // A failure handled by the next `skip: prev.success` recovery step
            // is not an unresolved workflow failure. Keep the failed attempt
            // visible in the step log, but do not report it in ExecutionResult::failed.
            state.counters.failed -= 1;
        }
        let target = next
            .map(|target| crate::graph::resolve_target(ctx.compiled, &target))
            .transpose()?;
        if !failed_attempt
            && let Some(advice) = outcome.advice
            && let Some(output_file) = step_config.output_file.as_deref()
        {
            vars.write_artifact(output_file, &advice)?;
        }
        if gate_retry && let Some((output, stderr, input)) = step_inputs {
            vars.set_prev_output(output);
            vars.set_prev_stderr(stderr);
            vars.set_prev_input(input);
        }
        vars.set_quality_gate_feedback(gate_feedback);
        Ok(Transition {
            target,
            reason,
            budgeted: true,
            native_resync,
            group_retry,
        })
    }
    .with_context(operation.context())
    .await;
    match &result {
        Ok(_) if failed_attempt => operation.finish("failed"),
        _ => operation.finish_result(&result),
    }
    result
}

/// `has_nfc_condition` is only consulted for `StepKind::Prompt`: it tells
/// [`run_prompt_step`] whether to register the `skip_step` SDK tool (see
/// [`crate::sdk_tools::skip_step_tool`]), which is restricted to prompt steps
/// with an `if.no-file-changes` condition. See `run_prompt_step` for why: a
/// non-empty tool list narrows SDK-mode provider resolution to tool-capable
/// backends, so it must stay opt-in per step rather than always-on.
#[expect(clippy::too_many_arguments)]
#[expect(
    clippy::too_many_lines,
    reason = "step-kind arms have distinct execution and error-handling branches"
)]
async fn execute_step_kind_inner(
    ctx: &ExecutionContext<'_>,
    kind: &StepKind,
    vars: &mut VariableStore,
    merged_env: &HashMap<String, String>,
    step_start: Instant,
    failed: &mut usize,
    timeout: Option<Duration>,
    has_if_fail: bool,
    has_nfc_condition: bool,
    current_step: &str,
    allow_commit: bool,
    workspace: &Workspace,
) -> Result<StepExecOutcome> {
    match kind {
        StepKind::Parallel(children) => {
            let outcome = parallel::run_parallel_step(
                ctx,
                children,
                vars,
                merged_env,
                timeout,
                has_if_fail,
                current_step,
                workspace,
            )
            .await?;
            *failed += usize::from(outcome.failed);
            log_step_result(step_start.elapsed(), !outcome.failed);
            Ok(outcome)
        }
        StepKind::GitHubReview(step) => {
            crate::github_review::run_step(
                ctx,
                step,
                vars,
                merged_env,
                timeout,
                current_step,
                allow_commit,
            )
            .await?;
            log_step_result(step_start.elapsed(), true);
            Ok(StepExecOutcome {
                option_next: None,
                failed: false,
                native_resync_required: false,
                skip_step_reason: None,
                advice: None,
            })
        }
        StepKind::SquashMerge => {
            let step_config = ctx
                .compiled
                .steps
                .get(current_step)
                .ok_or_else(|| CruiseError::StepNotFound(current_step.to_string()))?;
            let merge_gate = step_config.flag.as_ref().is_some_and(|flag| {
                let names = flag.as_slice();
                names.len() == 1 && names[0] == "merge"
            });
            if step_config.squash_merge != Some(true)
                || !merge_gate
                || !ctx.flags.get("merge").copied().unwrap_or(false)
            {
                return Err(CruiseError::SquashMergeFailed(
                    "native squash merge requires its explicit merge flag opt-in".to_string(),
                ));
            }

            let pr_url = vars
                .get_variable(crate::worktree_pr::PR_URL_VAR)
                .map_err(|error| {
                    CruiseError::SquashMergeFailed(format!(
                        "native squash merge requires a pull-request context: {error}"
                    ))
                })?;
            let working_dir = ctx
                .working_dir
                .filter(|path| path.is_dir())
                .ok_or_else(|| {
                    CruiseError::SquashMergeFailed(
                        "native squash merge requires the active worktree directory".to_string(),
                    )
                })?;
            if ctx
                .cancel_token
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(CruiseError::Interrupted);
            }

            let request = crate::pr_merge::automatic::AutoSquashRequest {
                pr_url: &pr_url,
                working_dir,
                env: merged_env,
                cancel_token: ctx.cancel_token,
            };
            let merge_result = if let Some(timeout) = timeout {
                if let Ok(result) = tokio::time::timeout(
                    timeout,
                    Box::pin(crate::pr_merge::automatic::squash_merge(request)),
                )
                .await
                {
                    result
                } else {
                    if ctx
                        .cancel_token
                        .is_some_and(CancellationToken::is_cancelled)
                    {
                        return Err(CruiseError::Interrupted);
                    }
                    return Err(CruiseError::SquashMergeFailed(format!(
                        "native squash merge timed out after {} seconds",
                        timeout.as_secs()
                    )));
                }
            } else {
                Box::pin(crate::pr_merge::automatic::squash_merge(request)).await
            };
            if ctx
                .cancel_token
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err(CruiseError::Interrupted);
            }
            let resync_required = match merge_result {
                Ok(crate::pr_merge::automatic::AutoSquashOutcome::Merged) => {
                    crate::status_eprintln!("{} squash merge confirmed", style("v").green().bold());
                    if let Some(log) = ctx.on_step_log {
                        log("info", "squash merge confirmed");
                    }
                    false
                }
                Ok(crate::pr_merge::automatic::AutoSquashOutcome::AlreadyMerged) => {
                    crate::status_eprintln!(
                        "{} pull request was already merged",
                        style("v").green().bold()
                    );
                    if let Some(log) = ctx.on_step_log {
                        log("info", "pull request was already merged");
                    }
                    false
                }
                Ok(crate::pr_merge::automatic::AutoSquashOutcome::ResyncRequired(reason))
                    if has_if_fail =>
                {
                    crate::status_eprintln!(
                        "  {} {reason}; routing to base synchronization",
                        style("R").cyan()
                    );
                    if let Some(log) = ctx.on_step_log {
                        log("warning", &reason);
                    }
                    *failed += 1;
                    true
                }
                Ok(crate::pr_merge::automatic::AutoSquashOutcome::ResyncRequired(reason)) => {
                    return Err(CruiseError::SquashMergeFailed(reason));
                }
                Err(crate::pr_merge::automatic::AutoSquashError::Cancelled) => {
                    return Err(CruiseError::Interrupted);
                }
                Err(error) => {
                    return Err(CruiseError::SquashMergeFailed(error.to_string()));
                }
            };
            log_step_result(step_start.elapsed(), !resync_required);
            Ok(StepExecOutcome {
                option_next: None,
                failed: resync_required,
                native_resync_required: resync_required,
                skip_step_reason: None,
                advice: None,
            })
        }
        StepKind::Prompt(step) => {
            let advisor = ctx.compiled.steps[current_step].advisor;
            let lease = ctx.instructions.filter(|_| !advisor).and_then(|inbox| {
                inbox.lease(
                    current_step,
                    crate::instruction_inbox::DeliveryScope::Sequential,
                )
            });
            log_instruction_lease(ctx, lease.as_ref(), current_step, "sequential");
            let result = Box::pin(run_prompt_step(
                vars,
                ctx.compiled,
                step,
                ctx.rate_limit_retries,
                merged_env,
                ctx.cancel_token,
                ctx.working_dir,
                PromptStepOutput::Console(ctx.on_step_log),
                timeout,
                current_step,
                ctx.usage_session_id,
                has_nfc_condition,
                allow_commit,
                lease
                    .as_ref()
                    .map(crate::instruction_inbox::Lease::block_text),
                ctx.ask_handler,
                workspace,
            ))
            .await;
            finish_instruction_lease(ctx, lease, current_step, &result);
            let elapsed = step_start.elapsed();
            match result {
                Ok((skip_step_reason, advice)) => {
                    log_step_result(elapsed, true);
                    Ok(StepExecOutcome {
                        option_next: None,
                        failed: false,
                        native_resync_required: false,
                        skip_step_reason,
                        advice,
                    })
                }
                Err(CruiseError::StepTimeout { .. }) => {
                    crate::telemetry::record_error_type("timeout");
                    crate::status_eprintln!(
                        "  {} timed out",
                        style(format!("x {}", format_duration(elapsed))).red()
                    );
                    *failed += 1;
                    Ok(StepExecOutcome {
                        option_next: None,
                        failed: true,
                        native_resync_required: false,
                        skip_step_reason: None,
                        advice: None,
                    })
                }
                Err(
                    e @ (CruiseError::CommitGuardViolation(_) | CruiseError::MissingJcodeModel(_)),
                ) => Err(e),
                Err(CruiseError::Interrupted) => Err(CruiseError::Interrupted),
                Err(e) if advisor && is_read_only_guard_error(&e) => Err(e),
                Err(e) if e.prompt_replay_blocked() => Err(e),
                Err(error @ CruiseError::InvalidStepConfig(_))
                    if ctx
                        .compiled
                        .steps
                        .get(current_step)
                        .is_some_and(|config| config.require_bubblewrap) =>
                {
                    Err(error)
                }
                Err(e) if has_if_fail => {
                    crate::telemetry::record_error_type(e.telemetry_type());
                    crate::status_eprintln!(
                        "  {} prompt error: {e}",
                        style(format!("x {}", format_duration(elapsed))).red()
                    );
                    *failed += 1;
                    Ok(StepExecOutcome {
                        option_next: None,
                        failed: true,
                        native_resync_required: false,
                        skip_step_reason: None,
                        advice: None,
                    })
                }
                Err(e) => Err(e),
            }
        }
        StepKind::Command(step) => {
            let accepted_exit_codes = ctx
                .compiled
                .steps
                .get(current_step)
                .and_then(|config| config.accepted_exit_codes.as_deref());
            let result = run_command_step(
                vars,
                step,
                CommandStepOptions {
                    step_name: current_step,
                    accepted_exit_codes,
                    rate_limit_retries: ctx.rate_limit_retries,
                    env: merged_env,
                    working_dir: ctx.working_dir,
                    timeout,
                    on_step_log: ctx.on_step_log.filter(|_| crate::console_mode::is_quiet()),
                    cancel_token: ctx.cancel_token,
                    workspace,
                },
            )
            .await;
            let elapsed = step_start.elapsed();
            match result {
                Ok(success) => {
                    if !success {
                        crate::telemetry::record_error_type("command_exit");
                        *failed += 1;
                    }
                    log_step_result(elapsed, success);
                    Ok(StepExecOutcome {
                        option_next: None,
                        failed: !success,
                        native_resync_required: false,
                        skip_step_reason: None,
                        advice: None,
                    })
                }
                Err(CruiseError::StepTimeout { .. }) => {
                    crate::telemetry::record_error_type("timeout");
                    crate::status_eprintln!(
                        "  {} timed out",
                        style(format!("x {}", format_duration(elapsed))).red()
                    );
                    *failed += 1;
                    Ok(StepExecOutcome {
                        option_next: None,
                        failed: true,
                        native_resync_required: false,
                        skip_step_reason: None,
                        advice: None,
                    })
                }
                Err(e) => Err(e),
            }
        }
        StepKind::Option(step) => {
            let result = run_option_step(vars, step, ctx.option_handler, ctx.cancel_token).await?;
            let elapsed = step_start.elapsed();
            log_step_result(elapsed, true);
            Ok(StepExecOutcome {
                option_next: result,
                failed: false,
                native_resync_required: false,
                skip_step_reason: None,
                advice: None,
            })
        }
    }
}

/// Merge top-level and step-level env maps, resolving template variables in values.
/// Step-level values override top-level values.
pub(crate) fn resolve_env(
    top: &HashMap<String, String>,
    step: &HashMap<String, String>,
    vars: &VariableStore,
) -> Result<HashMap<String, String>> {
    let mut merged = HashMap::new();
    for (k, v) in top {
        merged.insert(k.clone(), vars.resolve(v)?);
    }
    for (k, v) in step {
        merged.insert(k.clone(), vars.resolve(v)?);
    }
    Ok(merged)
}

/// Print the step completion line (v success or x failure) with elapsed time.
pub(crate) fn log_step_result(elapsed: std::time::Duration, success: bool) {
    if success {
        crate::status_eprintln!(
            "  {}",
            style(format!("v {}", format_duration(elapsed))).green()
        );
    } else {
        crate::status_eprintln!(
            "  {}",
            style(format!("x {}", format_duration(elapsed))).red()
        );
    }
}

/// Build the `FileTracker` snapshot key for a group.
fn group_snapshot_key(group_name: &str) -> String {
    format!("__group__{group_name}")
}

/// Build the `FileTracker` snapshot key for an if.no-file-changes check.
fn nfc_snapshot_key(step_name: &str) -> String {
    format!("__nfc__{step_name}")
}

/// Output marker an agent can emit to declare that making no file changes this
/// turn is a deliberate, correct decision (e.g. the plan explicitly says not to
/// add tests) rather than the agent doing nothing.
///
/// Detected in a prompt step's raw output (`vars.prev_output()`) by
/// [`detect_no_changes_marker`]. Works with the command backend and the jcode
/// SDK since it is plain text scanning with no tool support required -- see
/// [`crate::sdk_tools::SKIP_STEP_TOOL`] for the jcode-only, schema-validated
/// alternative.
pub(crate) const NO_CHANGES_MARKER: &str = "NO_CHANGES_INTENTIONAL:";

/// Scan `output` for a line beginning with [`NO_CHANGES_MARKER`] (leading
/// whitespace on the line is ignored) and return the reason text that follows
/// it on the same line, trimmed.
///
/// Returns the first matching line. The marker must anchor the start of the
/// line: an occurrence in the middle of a line (e.g. quoted inside a code
/// block, or mentioned in passing while explaining the convention) is not
/// detected, which keeps incidental mentions from being misread as a real
/// declaration.
pub(crate) fn detect_no_changes_marker(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        line.trim_start()
            .strip_prefix(NO_CHANGES_MARKER)
            .map(|reason| reason.trim().to_string())
    })
}

/// Combine the two "declare intentional no-changes" signals for a step attempt
/// into a single reason, if either fired.
///
/// `tool_reason` comes from a successful `skip_step` SDK tool call
/// ([`StepExecOutcome::skip_step_reason`]); it wins when present since it is
/// schema-validated and unambiguous. `output` is the step's raw LLM output
/// (`vars.prev_output()`), scanned for [`NO_CHANGES_MARKER`] via
/// [`detect_no_changes_marker`] only when no tool call was recorded.
fn resolve_declared_no_changes(
    tool_reason: Option<String>,
    output: Option<&str>,
) -> Option<String> {
    tool_reason.or_else(|| output.and_then(detect_no_changes_marker))
}

/// Format a duration as a human-readable string.
pub(crate) fn format_duration(d: std::time::Duration) -> String {
    let total_secs = d.as_secs();
    if total_secs >= 60 {
        let mins = total_secs / 60;
        let remaining = d.as_secs_f64() % 60.0;
        format!("{mins}m {remaining:.1}s")
    } else {
        let secs = d.as_secs_f64();
        format!("{secs:.1}s")
    }
}

/// Outcome of resolving the top-level `command`'s `{model}` placeholder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelCommand {
    /// The command with `{model}` substituted (or its `--model` flag stripped).
    pub command: Vec<String>,
    /// Whether an unescaped `{model}` placeholder was actually found and consumed.
    ///
    /// `false` means the caller should still append `--model <model>` itself
    /// (see [`crate::step::prompt::run_prompt_with_attempt_model`]) when a model is given.
    pub consumed_model_placeholder: bool,
}

/// Resolve one top-level `command` argument, treating `model` as the only
/// placeholder name permitted here. Returns the escape-processed string and
/// whether an unescaped `{model}` placeholder was found in it.
fn resolve_model_arg(arg: &str, effective_model: Option<&str>) -> Result<(String, bool)> {
    let mut found = false;
    let resolved = crate::variable::resolve_template_with_lookup(arg, |name| {
        if name == "model" {
            found = true;
            Ok(effective_model.unwrap_or_default().to_string())
        } else {
            Err(CruiseError::UndefinedVariable(name.to_string()))
        }
    })?;
    Ok((resolved, found))
}

/// Resolve the `{model}` placeholder in a command, or strip `--model {model}` if no model.
///
/// Rust-style brace escaping applies: `{{model}}` is a literal `{model}`, not a
/// placeholder. Any other unescaped `{name}`, an empty `{}`, an unclosed `{`,
/// or a lone `}` is a template syntax error.
///
/// # Errors
///
/// Returns an error if the command contains an unescaped placeholder other
/// than `{model}`, or malformed brace syntax.
pub fn resolve_command_with_model(
    command: &[String],
    effective_model: Option<&str>,
) -> Result<ResolvedModelCommand> {
    if let Some(model) = effective_model {
        let mut consumed = false;
        let mut resolved_command = Vec::with_capacity(command.len());
        for arg in command {
            let (resolved_arg, found) = resolve_model_arg(arg, Some(model))?;
            consumed |= found;
            resolved_command.push(resolved_arg);
        }
        return Ok(ResolvedModelCommand {
            command: resolved_command,
            consumed_model_placeholder: consumed,
        });
    }

    // No model given: strip `--model {model}` pairs, `--model=...` flags, and
    // any bare unescaped `{model}` placeholder, while still validating and
    // unescaping brace syntax in every arg -- including ones we end up
    // dropping, so a malformed template still surfaces as an error.
    let mut result = Vec::new();
    let mut i = 0;
    while i < command.len() {
        let arg = &command[i];
        let (resolved_arg, found) = resolve_model_arg(arg, None)?;

        if arg == "--model" {
            if let Some(next_raw) = command.get(i + 1) {
                let (_, next_found) = resolve_model_arg(next_raw, None)?;
                if next_found {
                    i += 2;
                    continue;
                }
            }
            result.push(resolved_arg);
            i += 1;
        } else if arg.starts_with("--model=") || found {
            i += 1;
        } else {
            result.push(resolved_arg);
            i += 1;
        }
    }
    Ok(ResolvedModelCommand {
        command: result,
        consumed_model_placeholder: false,
    })
}

/// Output destination for a prompt step.
pub(crate) enum PromptStepOutput<'a> {
    /// Print normal terminal output and also notify the optional log sink.
    Console(Option<&'a crate::step::command::StepLogCallback<'a>>),
    /// Let a container own formatting and both terminal/file delivery.
    Redirect(&'a crate::step::command::StepLogCallback<'a>),
}

fn is_read_only_guard_error(error: &CruiseError) -> bool {
    matches!(
        error,
        CruiseError::ReadOnlyWorkspaceChanged | CruiseError::ReadOnlyVerificationFailed(_)
    )
}

pub(crate) fn log_instruction_lease(
    ctx: &ExecutionContext<'_>,
    lease: Option<&crate::instruction_inbox::Lease<'_>>,
    step: &str,
    scope: &str,
) {
    if let (Some(log), Some(lease)) = (ctx.on_step_log, lease) {
        let ids = lease
            .ids()
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        log(
            "info",
            &format!("tell: delivering {ids} to step {step} ({scope})"),
        );
    }
}

pub(crate) fn finish_instruction_lease<T>(
    ctx: &ExecutionContext<'_>,
    lease: Option<crate::instruction_inbox::Lease<'_>>,
    step: &str,
    result: &Result<T>,
) {
    if let Some(lease) = lease {
        let ids = lease
            .ids()
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        match result {
            Ok(_) => {
                if lease.ack()
                    && let Some(log) = ctx.on_step_log
                {
                    log("info", &format!("tell: delivered {ids} at step {step}"));
                }
            }
            Err(error) => lease.release(&error.to_string()),
        }
    }
}

/// Execute a prompt step, updating variable state and returning the LLM
/// outcome: the captured `skip_step` reason, if any, and the advisor output
/// to publish once the visit is accepted.
///
/// `register_skip_tool` gates whether the `skip_step` tool (see
/// [`crate::sdk_tools::skip_step_tool`]) is registered for this run: the
/// caller passes `true` only for prompt steps that carry an
/// `if.no-file-changes` condition. Keeping it opt-in per step keeps the tool
/// set a step exposes to the model minimal. Ordinary run steps get no custom
/// tools; the jcode SDK's built-in tools handle file editing.
#[expect(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) async fn run_prompt_step(
    vars: &mut VariableStore,
    compiled: &CompiledWorkflow,
    step: &PromptStep,
    rate_limit_retries: usize,
    env: &HashMap<String, String>,
    cancel_token: Option<&CancellationToken>,
    working_dir: Option<&std::path::Path>,
    output: PromptStepOutput<'_>,
    timeout: Option<Duration>,
    timeout_step_name: &str,
    usage_session_id: Option<&str>,
    register_skip_tool: bool,
    allow_commit: bool,
    delivered: Option<&str>,
    ask_handler: Option<&Arc<dyn crate::ask_handler::AskHandler>>,
    workspace: &Workspace,
) -> Result<(Option<String>, Option<String>)> {
    let config = compiled.steps.get(timeout_step_name);
    let tools_on_host = matches!(workspace, Workspace::Local);
    let require_bubblewrap = config.is_some_and(|config| config.require_bubblewrap);
    let advisor = config.is_some_and(|config| config.advisor);
    let (on_step_log, console_output) = match output {
        PromptStepOutput::Console(log) => (log, true),
        PromptStepOutput::Redirect(log) => (Some(log), false),
    };
    if advisor {
        if !tools_on_host {
            return Err(CruiseError::InvalidStepConfig(format!(
                "step '{timeout_step_name}': an advisor reviews the host's worktree, which a microVM run does not change"
            )));
        }
        let output_file = step.output_file.as_deref().ok_or_else(|| {
            CruiseError::InvalidStepConfig(format!(
                "step '{timeout_step_name}' with advisor requires output_file"
            ))
        })?;
        let message = crate::advisor::prepare(vars.artifacts_root(), output_file, working_dir)?;
        if let Some(log) = on_step_log {
            log("info", &message);
        } else {
            crate::status_eprintln!("  {message}");
        }
    }
    if let Some(inst) = &step.instruction {
        let resolved = vars.resolve(inst)?;
        if vars.input_is_empty() {
            let text = if let Some(handler) = ask_handler {
                let handler = Arc::clone(handler);
                let question = resolved;
                let token = cancel_token.cloned();
                tokio::task::spawn_blocking(move || {
                    handler.ask_user_with_cancellation(&question, token.as_ref())
                })
                .await
                .map_err(|error| {
                    CruiseError::Other(format!("instruction prompt worker failed: {error}"))
                })??
            } else {
                let prompt_text = format!("  {resolved}");
                let _blocked = crate::herdr::blocked(&resolved);
                crate::multiline_input::prompt_multiline(&prompt_text)?.into_result()?
            };
            vars.set_input(text);
        } else {
            crate::status_eprintln!("  {}", style(resolved).dim());
        }
    }
    let permission = if advisor {
        crate::config::PermissionMode::ReadOnly
    } else {
        step.permission.unwrap_or(compiled.permission)
    };
    let mut tool_policy = crate::tool_policy::ToolPolicy::for_prompt_step(
        &compiled.disallowed_tools,
        &step.disallowed_tools,
        allow_commit,
        permission,
    );
    if !tools_on_host {
        // The commit guard protects the host's branch. Only the guest's files
        // come back, so a commit made there changes nothing.
        tool_policy
            .shell_rules
            .retain(|rule| rule.source != crate::tool_policy::RuleSource::AllowCommit);
    }
    let mcp_servers = if advisor {
        crate::config::McpServers::default()
    } else {
        tool_policy.filter_mcp_servers(&compiled.mcp_servers)
    };
    let mut prompt = if delivered.is_none() && vars.quality_gate_feedback().is_none() {
        crate::prompt_render::assemble_step_prompt(&step.prompt, vars, allow_commit, &tool_policy)?
    } else {
        crate::prompt_render::assemble_step_prompt_with_context(
            &step.prompt,
            vars,
            allow_commit,
            &tool_policy,
            delivered,
            vars.quality_gate_feedback(),
        )?
    };
    crate::prompt_render::append_gate_coverage(&mut prompt, &step.quality_gates);
    if let Some(model) = vars.named_file(crate::quint_workflow::APPROVED_VAR) {
        use std::fmt::Write as _;
        let _ = write!(
            prompt,
            "\n\nApproved Quint model: {}. Read it and follow its observable contract without altering the approved model. Report real, shareable evidence, not estimates.",
            model.display(),
        );
    }

    let executor = crate::executor::Executor::new(compiled.sdk.as_deref(), &compiled.command);
    let role_model = if advisor {
        crate::model_selection::advisor_spec(
            compiled.advisor_model.as_ref(),
            compiled.plan_model.as_ref(),
            compiled.model.as_ref(),
        )
    } else {
        compiled.model.as_ref()
    };
    let model_or_mode = executor.step_model(step.model.as_deref(), role_model);
    let candidate_object_command =
        executor.candidate_object_command_chain(step.model.as_deref(), role_model);
    let computer_use = step.computer_use.unwrap_or(compiled.computer_use);

    let commit_guard = if allow_commit || !tools_on_host {
        None
    } else {
        crate::commit_guard::CommitGuard::prepare(working_dir, env)?
    };
    let prompt_env = commit_guard.as_ref().map_or(env, |guard| guard.env());
    let prompt_cancel_token =
        cancel_token.map_or_else(CancellationToken::new, CancellationToken::child_token);

    // Fire-and-forget capture store for `skip_step`, mirroring
    // `submit_pr_metadata_tool` (see `worktree_pr.rs`): the handler stashes the
    // reason here and we read it back once the turn ends, no UI round-trip
    // needed. Only populated with a tool when `register_skip_tool` is set --
    // see the doc comment above for why this can't be unconditional.
    let skip_reason_store =
        (register_skip_tool && !advisor).then(|| Arc::new(std::sync::Mutex::new(None)));
    let tools = skip_reason_store.as_ref().map_or_else(Vec::new, |store| {
        vec![crate::sdk_tools::skip_step_tool(Arc::clone(store))]
    });

    let spinner = console_output.then(|| crate::spinner::Spinner::start("Cruising..."));
    let output_is_streamed = on_step_log.is_some() && crate::console_mode::has_status_sink();
    let on_stdout: &(dyn Fn(&str) + Send + Sync) = &|line: &str| {
        if let Some(spinner) = &spinner
            && !output_is_streamed
        {
            spinner.suspend(|| crate::status_eprintln!("  {line}"));
        }
        if let Some(cb) = on_step_log {
            cb("stdout", line);
        }
    };
    let on_stderr: &(dyn Fn(&str) + Send + Sync) = &|line: &str| {
        if let Some(spinner) = &spinner
            && !output_is_streamed
        {
            spinner.suspend(|| crate::status_eprintln!("  {} {}", style("stderr:").dim(), line));
        }
        if let Some(cb) = on_step_log {
            cb("stderr", line);
        }
    };
    let stream_callbacks = StreamCallbacks {
        on_stdout: Some(on_stdout),
        on_stderr: Some(on_stderr),
    };
    let sandbox_access = {
        #[cfg(all(target_os = "linux", feature = "jcode-bubblewrap"))]
        {
            let mut access = crate::backend::jcode::SandboxAccess {
                read_only: permission == crate::config::PermissionMode::ReadOnly,
                require_bubblewrap,
                isolate: false,
                inputs: Vec::with_capacity(3),
                output_file: None,
                tools: workspace.tool_placement(),
            };
            if let Some(plan_path) = vars.named_file(crate::session::PLAN_VAR) {
                if plan_path.is_file() {
                    access.inputs.push(plan_path.to_path_buf());
                }
                if let Some(session_dir) = plan_path.parent() {
                    let attachments = session_dir.join(crate::attachments::ATTACHMENTS_DIRNAME);
                    if attachments.is_dir() {
                        access.inputs.push(attachments);
                    }
                }
            }
            if let Some(root) = vars.artifacts_root()
                && root.is_dir()
            {
                access.inputs.push(root.to_path_buf());
            }
            access
        }
        #[cfg(not(all(target_os = "linux", feature = "jcode-bubblewrap")))]
        {
            crate::backend::jcode::SandboxAccess {
                require_bubblewrap,
                tools: workspace.tool_placement(),
                ..Default::default()
            }
        }
    };
    let conversation = step_conversation::StepConversation::open(
        usage_session_id,
        usage_session_id.and(vars.artifacts_root().and_then(std::path::Path::parent)),
        timeout_step_name,
    );
    let prompt_result = {
        let on_notice = |msg: &str| {
            if let Some(spinner) = &spinner {
                spinner.suspend(|| crate::status_eprintln!("  {}", style(msg).dim()));
            }
            if let Some(cb) = on_step_log {
                cb("info", msg);
            }
        };
        let run = executor.run_with_candidate_origin(
            crate::executor::PromptRun {
                usage: Some(crate::usage::UsageScope {
                    session_id: usage_session_id,
                    step: Some(timeout_step_name),
                    purpose: crate::usage::UsagePurpose::WorkflowStep,
                }),
                prompt: &prompt,
                model: model_or_mode.as_ref(),
                subagent_model: step
                    .subagent_model
                    .as_ref()
                    .or(compiled.subagent_model.as_ref()),
                max_retries: rate_limit_retries,
                env: prompt_env,
                mcp_servers: &mcp_servers,
                on_notice: Some(&on_notice),
                cancel_token: Some(&prompt_cancel_token),
                working_dir,
                stream: Some(&stream_callbacks),
                tools,
                on_session_id: None,
                resume: None,
                computer_use,
                permission,
                strict_resume: false,
                tool_policy,
            },
            sandbox_access,
            candidate_object_command,
        );
        let run_future = step_conversation::scope(Arc::clone(&conversation), run);

        if let Some(duration) = timeout {
            tokio::pin!(run_future);
            match tokio::time::timeout(duration, &mut run_future).await {
                Ok(r) => r,
                Err(_elapsed) => {
                    prompt_cancel_token.cancel();
                    let result = run_future.await;
                    if result
                        .as_ref()
                        .is_err_and(CruiseError::prompt_replay_blocked)
                        || (advisor && result.as_ref().is_err_and(is_read_only_guard_error))
                    {
                        result
                    } else if advisor && cancel_token.is_some_and(CancellationToken::is_cancelled) {
                        Err(CruiseError::Interrupted)
                    } else {
                        let error = CruiseError::StepTimeout {
                            step: timeout_step_name.to_string(),
                            after_secs: duration.as_secs(),
                        };
                        Err(if candidate_object_command {
                            error.forbid_prompt_replay()
                        } else {
                            error
                        })
                    }
                }
            }
        } else {
            run_future.await
        }
    };
    let prompt_result = match prompt_result {
        // A timeout must not move on while the conversation cannot be continued,
        // e.g. because its commands may still be running.
        Err(_)
            if !cancel_token.is_some_and(CancellationToken::is_cancelled)
                && let Some(error) = conversation.stop_error() =>
        {
            Err(error)
        }
        // A parallel parent can retry its whole block after timing out.
        Err(error @ CruiseError::Interrupted) if candidate_object_command && !console_output => {
            Err(CruiseError::PromptReplayBlocked(Box::new(error)))
        }
        result => result,
    };
    drop(spinner);
    let result = match commit_guard {
        Some(guard) if advisor && prompt_result.as_ref().is_err_and(is_read_only_guard_error) => {
            // Still give the commit guard a chance to restore HEAD. Its Git
            // check can also fail when the workspace itself disappeared.
            let _ = guard.finish(Ok(()));
            prompt_result?
        }
        Some(guard) => guard.finish(prompt_result)?,
        None => prompt_result?,
    }
    .result;

    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(CruiseError::Interrupted);
    }

    let output = result.output;
    // Advice is published by the visit only after acceptance.
    let advice = if advisor {
        Some(output)
    } else {
        if let Some(output_file) = step.output_file.as_deref() {
            vars.write_artifact(output_file, &output)?;
        }
        crate::quint_workflow::record_workflow_report(vars, timeout_step_name, &output)?;
        vars.set_prev_output(Some(output));
        vars.set_prev_stderr(Some(result.stderr));
        vars.set_prev_input(None);
        None
    };

    let skip_step_reason =
        skip_reason_store.and_then(|store| store.lock().ok().and_then(|mut guard| guard.take()));
    conversation.finish();
    Ok((skip_step_reason, advice))
}

/// Execute a command step, updating variable state and returning whether its
/// terminal status is accepted for graph execution.
pub(crate) async fn run_command_step(
    vars: &mut VariableStore,
    step: &CommandStep,
    options: CommandStepOptions<'_>,
) -> Result<bool> {
    let mut cmds = Vec::with_capacity(step.command.len());
    for command in &step.command {
        match vars.resolve(command) {
            Ok(command) => cmds.push(command),
            Err(error) if let Some(accepted_exit_codes) = options.accepted_exit_codes => {
                let detail = error.to_string();
                vars.set_prev_success(Some(false));
                vars.set_prev_stderr(Some(detail.clone()));
                vars.set_prev_output(None);
                vars.set_prev_input(None);
                return Err(CruiseError::RequiredCommandFailed {
                    step: options.step_name.to_string(),
                    command: command.clone(),
                    accepted_exit_codes: accepted_exit_codes.to_vec(),
                    exit_code: None,
                    signal: None,
                    detail,
                });
            }
            Err(error) => return Err(error),
        }
    }
    let mut result = crate::step::command::CommandResult {
        success: true,
        stderr: String::new(),
        exit_code: None,
        signal: None,
    };
    let mut last_command = "";
    let max_rate_limit_retries = if options.accepted_exit_codes.is_some() {
        0
    } else {
        options.rate_limit_retries
    };
    for command in &cmds {
        result = match options
            .workspace
            .run_command(
                command,
                CommandRun {
                    max_rate_limit_retries,
                    env: options.env,
                    working_dir: options.working_dir,
                    timeout: options.timeout,
                    on_step_log: options.on_step_log,
                    cancel_token: options.cancel_token,
                },
            )
            .await
        {
            Ok(result) => result,
            Err(CruiseError::Interrupted) => return Err(CruiseError::Interrupted),
            Err(error) if let Some(accepted_exit_codes) = options.accepted_exit_codes => {
                let detail = error.to_string();
                vars.set_prev_success(Some(false));
                vars.set_prev_stderr(Some(detail.clone()));
                vars.set_prev_output(None);
                vars.set_prev_input(None);
                return Err(CruiseError::RequiredCommandFailed {
                    step: options.step_name.to_string(),
                    command: command.clone(),
                    accepted_exit_codes: accepted_exit_codes.to_vec(),
                    exit_code: None,
                    signal: None,
                    detail,
                });
            }
            Err(error) => return Err(error),
        };
        last_command = command.as_str();
        if !result.success {
            break;
        }
    }

    let status_success = result.success;
    let exit_code = result.exit_code;
    let signal = result.signal;
    vars.set_prev_success(Some(status_success));
    vars.set_prev_stderr(Some(result.stderr));
    vars.set_prev_output(None);
    vars.set_prev_input(None);

    let Some(accepted_exit_codes) = options.accepted_exit_codes else {
        return Ok(status_success);
    };
    let accepted = exit_code
        .and_then(|code| u8::try_from(code).ok())
        .is_some_and(|code| accepted_exit_codes.contains(&code));
    if !accepted {
        return Err(CruiseError::RequiredCommandFailed {
            step: options.step_name.to_string(),
            command: last_command.to_string(),
            accepted_exit_codes: accepted_exit_codes.to_vec(),
            exit_code,
            signal,
            detail: "command exit status is missing or not in accepted_exit_codes".to_string(),
        });
    }
    Ok(true)
}

/// Execute an option step, updating variable state and returning the chosen next step.
pub(crate) async fn run_option_step(
    vars: &mut VariableStore,
    step: &OptionStep,
    option_handler: &dyn OptionHandler,
    cancel_token: Option<&CancellationToken>,
) -> Result<Option<String>> {
    if step.choices.is_empty() {
        return Ok(None);
    }
    let desc = step
        .plan
        .as_deref()
        .map(|path| {
            let path = vars.resolve(path)?;
            std::fs::read_to_string(&path)
                .map_err(|e| CruiseError::Other(format!("failed to read plan file {path}: {e}")))
        })
        .transpose()?;
    let result = option_handler
        .select_option_async(&step.choices, desc.as_deref(), cancel_token)
        .await?;
    if cancel_token.is_some_and(CancellationToken::is_cancelled) {
        return Err(CruiseError::Interrupted);
    }
    if let Some(text) = result.text_input {
        vars.set_prev_input(Some(text));
    }
    // An option is a control-only step. Its preceding command/LLM output must
    // not leak through `{prev.output}` after the user chooses a branch.
    vars.set_prev_output(None);
    Ok(result.next_step)
}

/// Determine the next step: explicit next > `IndexMap` order > None (end).
pub(crate) fn get_next_step(
    steps: &indexmap::IndexMap<String, crate::config::StepConfig>,
    current: &str,
    explicit_next: Option<&str>,
) -> Option<String> {
    if let Some(next) = explicit_next {
        return Some(next.to_string());
    }

    let index = steps.get_index_of(current)?;
    steps.get_index(index + 1).map(|(name, _)| name.clone())
}

fn print_env_vars(env: &HashMap<String, String>, indent: &str) {
    let mut keys: Vec<&String> = env.keys().collect();
    keys.sort();
    for k in keys {
        println!("{}{}={}", indent, k, env[k]);
    }
}

fn print_dry_run_config(config: &WorkflowConfig) {
    for (field, spec) in [
        ("model", config.model.as_ref()),
        ("plan_model", config.plan_model.as_ref()),
        ("advisor_model", config.advisor_model.as_ref()),
    ] {
        let Some(spec) = spec else { continue };
        match spec {
            crate::config::ModelSpec::Single(model) => println!("{field}: {model}"),
            crate::config::ModelSpec::Multiple(entries) => {
                println!("{field}:");
                for entry in entries {
                    match entry {
                        crate::config::ModelEntry::String(model) => println!("  - {model}"),
                        crate::config::ModelEntry::SdkModel(entry) => {
                            if let Some(sdk) = &entry.sdk {
                                println!("  - sdk: {sdk}");
                                println!("    model: {}", entry.model);
                            } else if entry.command.is_some() {
                                println!("  - backend: command");
                                println!("    model: {}", entry.model);
                            } else {
                                println!("  - model: {}", entry.model);
                            }
                            if !entry.disabled_during.is_empty() {
                                println!("    disabled_during:");
                                for window in &entry.disabled_during {
                                    println!("      - {window}");
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if !config.env.is_empty() {
        println!("env:");
        print_env_vars(&config.env, "  ");
    }

    if !config.flags.is_empty() {
        println!("\nflags:");
        for (name, flag) in &config.flags {
            match &flag.description {
                Some(desc) => println!("  {}: {desc}", style(name).bold()),
                None => println!("  {}", style(name).bold()),
            }
        }
    }

    if !config.groups.is_empty() {
        println!("\ngroups:");
        let mut group_names: Vec<&str> = config
            .groups
            .keys()
            .map(std::string::String::as_str)
            .collect();
        group_names.sort_unstable();
        for name in group_names {
            let g = &config.groups[name];
            print!("  {}", style(name).bold());
            if let Some(max) = g.max_retries {
                print!(" (max_retries: {max})");
            }
            if let Some(if_cond) = &g.if_condition
                && let Some(target) = &if_cond.file_changed
            {
                print!(" -> retry from: {}", style(target).green());
            }
            println!();
        }
    }
}

/// Print a dry-run summary of the workflow flow.
pub fn print_dry_run(config: &WorkflowConfig, from: Option<&str>) {
    print_dry_run_steps(config, &config.steps, from);
}

pub(crate) fn print_dry_run_steps(
    config: &WorkflowConfig,
    steps: &indexmap::IndexMap<String, crate::config::StepConfig>,
    from: Option<&str>,
) {
    println!("{}", style("=== Dry Run: Workflow Flow ===").bold());
    println!("command: {}", config.command.join(" "));

    print_dry_run_config(config);

    println!("\nsteps:");

    let mut started = from.is_none();

    for (name, step) in steps {
        if !started {
            if Some(name.as_str()) == from {
                started = true;
            } else {
                continue;
            }
        }

        let kind_label = if step.parallel.is_some() {
            "parallel"
        } else if step.github_review.is_some() {
            "github-review"
        } else if step.squash_merge.is_some() {
            "squash-merge"
        } else if step.prompt.is_some() || step.prompt_file.is_some() {
            "prompt"
        } else if step.command.is_some() && step.option.is_none() {
            "command"
        } else if step.option.is_some() {
            "option"
        } else {
            "unknown"
        };

        print!("  {} [{}]", style(name).bold(), style(kind_label).cyan());

        if let Some(ref group_name) = step.group {
            print!(" {}", style(format!("(group: {group_name})")).magenta());
        }

        match &step.skip {
            Some(SkipCondition::Static(true)) => print!(" {}", style("(skip)").yellow()),
            Some(SkipCondition::Variable(v)) => {
                print!(" {}", style(format!("(skip if {v})")).yellow());
            }
            _ => {}
        }
        if step.if_condition.is_some() {
            print!(" {}", style("(conditional)").yellow());
        }
        if let Some(ref w) = step.when
            && let Some(ref glob) = w.exists
        {
            print!(" {}", style(format!("(when exists: {glob})")).yellow());
        }
        if let Some(flag) = &step.flag {
            print!(
                " {}",
                style(format!("(flag: {})", flag.as_slice().join(", "))).yellow()
            );
        }
        if let Some(next) = &step.next {
            print!(" -> {}", style(next).green());
        }

        println!();

        if let Some(children) = &step.parallel {
            for (child_name, child) in children {
                let kind = if child.command.is_some() {
                    "command"
                } else {
                    "prompt"
                };
                println!("    {child_name} [{kind}]");
            }
        }

        if !step.env.is_empty() {
            print_env_vars(&step.env, "    env: ");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancellation::CancellationToken;
    use crate::config::WorkflowConfig;
    use crate::file_tracker::FileTracker;
    use crate::option_handler::{NoOpOptionHandler, OptionHandler};
    use crate::test_support::{EnvGuard, lock_process, set_fake_home};
    use crate::variable::VariableStore;
    use tempfile::TempDir;

    fn make_config(yaml: &str) -> WorkflowConfig {
        WorkflowConfig::from_yaml(yaml).unwrap_or_else(|e| panic!("{e:?}"))
    }

    #[cfg(unix)]
    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "exercise the complete retry lifecycle"
    )]
    async fn exec_retries_first_unresolved_step_after_live_continuation() -> Result<()> {
        use crate::graph::persistence::{load_graph, save_graph};

        let tmp = TempDir::new()?;
        let path = tmp.path().join("dag.json");
        let effects = tmp.path().join("effects");
        let token = CancellationToken::new();
        let compiled = crate::workflow::compile(make_config(
            r#"
command: [echo]
steps:
  prefix:
    command: 'echo prefix >> effects'
    next: first-failure
  first-failure:
    command: 'echo first >> effects; test "$PREFIX" = true && test -f repaired'
    env:
      PREFIX: '{prev.success}'
  later-failure:
    command: 'echo later >> effects; test -f repaired'
  tail:
    command: 'echo tail >> effects'
"#,
        ))?;
        let mut graph = crate::graph::build_graph(&compiled, 2)?;
        graph.state.execution_id = Some("exec".into());
        let mut vars = VariableStore::new(String::new());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries: 2,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: Some(&token),
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: Some(tmp.path()),
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        let pause = execute_steps_with_graph_mode(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut graph,
            &|_, graph| {
                save_graph(graph, &path)?;
                if graph.state.exec_failure.is_some() {
                    token.cancel();
                }
                Ok(())
            },
            true,
        )
        .await;
        assert!(matches!(pause, Err(CruiseError::Interrupted)));

        let mut continuation = crate::graph::build_graph(&compiled, 2)?;
        let resume =
            crate::graph::prepare_exec_resume(&mut continuation, &path, true, false, Some("exec"))?;
        assert_eq!(resume.node, "later-failure");
        assert!(!resume.rewound);
        let ctx = ExecutionContext {
            cancel_token: None,
            ..ctx
        };
        let run = execute_steps_with_graph_mode(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut continuation,
            &|_, graph| save_graph(graph, &path),
            true,
        )
        .await?;
        assert_eq!(run.failed, 2);
        let completed = load_graph(&path)?;
        assert!(completed.state.completed);
        let failure = completed
            .state
            .exec_failure
            .as_ref()
            .unwrap_or_else(|| panic!("failure marker is missing"));
        assert_eq!(failure.unresolved, 2);
        assert_eq!(failure.node, "first-failure");
        assert_eq!(failure.runtime.prev_success, Some(true));
        assert_eq!(failure.edge_counts.len(), 1);
        assert_eq!(
            failure
                .edge_counts
                .values()
                .next()
                .map(|c| c.budgeted_traversals),
            Some(1)
        );

        // An interruption between saving the completed graph and Failed status
        // must not turn the soft failures into a no-op successful resume.
        let mut retry = crate::graph::build_graph(&compiled, 2)?;
        let resume =
            crate::graph::prepare_exec_resume(&mut retry, &path, true, false, Some("exec"))?;
        assert_eq!(resume.node, "first-failure");
        assert!(resume.rewound);
        assert_eq!(retry.state.edge_counts, failure.edge_counts);
        assert_eq!(retry.state.runtime, failure.runtime);
        assert!(retry.state.exec_failure.is_none());
        assert_eq!(load_graph(&path)?.state, completed.state);
        std::fs::write(tmp.path().join("repaired"), "")?;
        let run = execute_steps_with_graph_mode(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut retry,
            &|_, graph| save_graph(graph, &path),
            true,
        )
        .await?;
        assert_eq!(run.failed, 0);
        assert_eq!(
            std::fs::read_to_string(&effects)?,
            "prefix\nfirst\nlater\ntail\nfirst\nlater\ntail\n"
        );
        assert!(retry.state.exec_failure.is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exec_records_failure_before_rejected_edge_and_keeps_hard_checkpoint() -> Result<()> {
        use crate::graph::persistence::{load_graph, save_graph};

        let tmp = TempDir::new()?;
        let path = tmp.path().join("dag.json");
        for (command, expected_rewind) in [("false", true), ("true", false)] {
            let compiled = crate::workflow::compile(make_config(&format!(
                "command: [echo]\nsteps:\n  attempt:\n    command: '{command}'\n    next: tail\n  tail:\n    command: 'touch tail'\n"
            )))?;
            let mut graph = crate::graph::build_graph(&compiled, 0)?;
            let mut vars = VariableStore::new(String::new());
            let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
            let ctx = ExecutionContext {
                instructions: None,
                usage_session_id: None,
                compiled: &compiled,
                max_retries: 0,
                rate_limit_retries: 0,
                on_step_start: &|_| Ok(()),
                cancel_token: None,
                option_handler: &NoOpOptionHandler,
                ask_handler: None,
                config_reloader: None,
                working_dir: Some(tmp.path()),
                skipped_steps: &[],
                flags: &crate::flags::NO_FLAGS,
                on_step_log: None,
            };
            let result = execute_steps_with_graph_mode(
                &ctx,
                &mut vars,
                &mut tracker,
                &mut graph,
                &|_, graph| save_graph(graph, &path),
                true,
            )
            .await;
            assert!(matches!(result, Err(CruiseError::LoopProtection { .. })));
            let persisted = load_graph(&path)?;
            assert!(persisted.state.pending.is_some());
            assert_eq!(persisted.state.exec_failure.is_some(), expected_rewind);
            let mut retry = crate::graph::build_graph(&compiled, 1)?;
            let resume = crate::graph::prepare_exec_resume(&mut retry, &path, true, true, None)?;
            assert_eq!(resume.node, "attempt");
            assert_eq!(resume.rewound, expected_rewind);
            assert_eq!(retry.state.pending.is_none(), expected_rewind);
            assert!(!tmp.path().join("tail").exists());
        }
        Ok(())
    }

    async fn run_config(
        yaml: &str,
        input: &str,
        start_step: Option<&str>,
    ) -> Result<ExecutionResult> {
        run_config_with_retries(yaml, input, start_step, 10, 0).await
    }

    #[expect(clippy::too_many_arguments)]
    async fn run_config_inner(
        yaml: &str,
        input: &str,
        start_step: Option<&str>,
        tracker_root: std::path::PathBuf,
        max_retries: usize,
        rate_limit_retries: usize,
        config_reloader: Option<&(dyn Fn() -> Result<Option<ReloadedWorkflow>> + Send + Sync)>,
        cancel_token: Option<&CancellationToken>,
        option_handler: &dyn OptionHandler,
        skipped_steps: &[String],
    ) -> Result<ExecutionResult> {
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, max_retries)?;
        let start_node = if let Some(step_name) = start_step {
            dag.first_node_for_step(step_name)
                .cloned()
                .ok_or_else(|| CruiseError::StepNotFound(step_name.to_string()))?
        } else {
            dag.start.clone()
        };
        let mut vars = VariableStore::new(input.to_string());
        let mut tracker = FileTracker::with_root(tracker_root.clone());
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries,
            rate_limit_retries,
            on_step_start: &|_| Ok(()),
            cancel_token,
            option_handler,
            ask_handler: None,
            config_reloader,
            working_dir: Some(tracker_root.as_path()),
            skipped_steps,
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start_node,
            &|_cp, _dag| Ok(()),
        )
        .await
    }

    async fn execute_yaml_recording_started_steps(
        yaml: &str,
        working_dir: &std::path::Path,
    ) -> (Result<ExecutionResult>, Vec<String>) {
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|error| panic!("{error}"));
        let mut dag = crate::dag::build_dag(&compiled, 3).unwrap_or_else(|error| panic!("{error}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new("task".to_string());
        let mut tracker = FileTracker::with_root(working_dir.to_path_buf());
        let started = std::sync::Mutex::new(Vec::new());
        let on_step_start = |name: &str| {
            started
                .lock()
                .unwrap_or_else(|error| panic!("{error}"))
                .push(name.to_string());
            Ok(())
        };
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries: 3,
            rate_limit_retries: 0,
            on_step_start: &on_step_start,
            cancel_token: None,
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: Some(working_dir),
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        let result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|_checkpoint, _dag| Ok(()),
        )
        .await;
        let started = started
            .into_inner()
            .unwrap_or_else(|error| panic!("{error}"));
        (result, started)
    }

    async fn run_config_with_retries(
        yaml: &str,
        input: &str,
        start_step: Option<&str>,
        max_retries: usize,
        rate_limit_retries: usize,
    ) -> Result<ExecutionResult> {
        run_config_inner(
            yaml,
            input,
            start_step,
            std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")),
            max_retries,
            rate_limit_retries,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
    }

    /// Run config with user-selected skipped steps.
    /// Useful for testing the user-skip feature independently from the YAML `skip` condition.
    async fn run_config_with_skipped(
        yaml: &str,
        input: &str,
        start_step: Option<&str>,
        skipped_steps: &[&str],
    ) -> Result<ExecutionResult> {
        let skipped: Vec<String> = skipped_steps
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        run_config_inner(
            yaml,
            input,
            start_step,
            std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &skipped,
        )
        .await
    }

    /// Run the after-pr phase with user-selected skipped steps.
    /// Mirrors `run_after_pr_steps` but bypasses PR creation so engine skip
    /// behavior can be tested in isolation.
    async fn run_after_pr_config_with_skipped(
        yaml: &str,
        input: &str,
        skipped_steps: &[&str],
    ) -> Result<ExecutionResult> {
        let _guard = crate::test_support::lock_process();
        let skipped: Vec<String> = skipped_steps
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let after_compiled = compiled.to_after_pr_compiled();
        if after_compiled.steps.is_empty() {
            return Ok(ExecutionResult {
                run: 0,
                skipped: 0,
                failed: 0,
                reloaded_workflow: None,
            });
        }
        let mut dag =
            crate::dag::build_dag(&after_compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start_node = dag.start.clone();
        let mut vars = VariableStore::new(input.to_string());
        let tracker_root = std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}"));
        let mut tracker = FileTracker::with_root(tracker_root.clone());
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &after_compiled,
            max_retries: 10,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: None,
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: Some(tracker_root.as_path()),
            skipped_steps: &skipped,
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start_node,
            &|_cp, _dag| Ok(()),
        )
        .await
    }

    // Run config with a custom `FileTracker` rooted at `tracker_root`.
    // Use this for tests that need to control file-change detection.
    // max_retries=10 (loop guard), rate_limit_retries=0 (no live API calls in tests).
    async fn run_config_with_tracker(
        yaml: &str,
        input: &str,
        start_step: Option<&str>,
        tracker_root: std::path::PathBuf,
    ) -> Result<ExecutionResult> {
        run_config_inner(
            yaml,
            input,
            start_step,
            tracker_root,
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
    }

    /// Run config while capturing `on_step_log` emissions as `(stream, line)` pairs.
    /// Useful for testing the engine's progress-line callback independently of
    /// what the CLI/`WebUI` frontends do with those lines.
    async fn run_config_with_log(
        yaml: &str,
        input: &str,
        start_step: Option<&str>,
        tracker_root: std::path::PathBuf,
        max_retries: usize,
        skipped_steps: &[&str],
        captured: &std::sync::Mutex<Vec<(String, String)>>,
    ) -> Result<ExecutionResult> {
        let _guard = crate::test_support::lock_process();
        let skipped: Vec<String> = skipped_steps
            .iter()
            .map(std::string::ToString::to_string)
            .collect();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag =
            crate::dag::build_dag(&compiled, max_retries).unwrap_or_else(|e| panic!("{e:?}"));
        let start_node = if let Some(step_name) = start_step {
            dag.first_node_for_step(step_name)
                .cloned()
                .ok_or_else(|| CruiseError::StepNotFound(step_name.to_string()))?
        } else {
            dag.start.clone()
        };
        let mut vars = VariableStore::new(input.to_string());
        let mut tracker = FileTracker::with_root(tracker_root.clone());
        let on_step_log = |stream: &str, line: &str| {
            captured
                .lock()
                .unwrap_or_else(|e| panic!("{e:?}"))
                .push((stream.to_string(), line.to_string()));
        };
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: None,
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: Some(tracker_root.as_path()),
            skipped_steps: &skipped,
            flags: &crate::flags::NO_FLAGS,
            on_step_log: Some(&on_step_log),
        };
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start_node,
            &|_cp, _dag| Ok(()),
        )
        .await
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn prompt_commit_guard_blocks_by_default_and_allows_explicit_opt_out() {
        use std::os::unix::fs::PermissionsExt as _;

        let _lock = crate::test_support::lock_process();
        let home = TempDir::new().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        let _home_guards = crate::test_support::set_fake_home(home.path());
        let repo = TempDir::new().unwrap_or_else(|error| panic!("tempdir failed: {error}"));
        crate::test_support::init_git_repo(repo.path());
        std::fs::write(repo.path().join("README.md"), "changed")
            .unwrap_or_else(|error| panic!("write failed: {error}"));

        let agent = home.path().join("commit-agent.sh");
        std::fs::write(
            &agent,
            "#!/bin/sh\ncat >/dev/null\ngit commit --no-verify -am agent >/dev/null 2>&1 || true\nprintf 'done\\n'\n",
        )
        .unwrap_or_else(|error| panic!("agent stub write failed: {error}"));
        let mut permissions = std::fs::metadata(&agent)
            .unwrap_or_else(|error| panic!("agent stub stat failed: {error}"))
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&agent, permissions)
            .unwrap_or_else(|error| panic!("agent stub chmod failed: {error}"));

        let command = serde_json::to_string(&agent.to_string_lossy())
            .unwrap_or_else(|error| panic!("command path serialization failed: {error}"));
        let config = make_config(&format!(
            "command: [{command}]\nsteps:\n  attempt:\n    prompt: run\n"
        ));
        let compiled = crate::workflow::compile(config).unwrap_or_else(|error| panic!("{error:?}"));
        let StepKind::Prompt(step) = StepKind::try_from(compiled.steps["attempt"].clone())
            .unwrap_or_else(|error| panic!("step conversion failed: {error}"))
        else {
            panic!("expected prompt step");
        };
        let head = || {
            let output = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(repo.path())
                .output()
                .unwrap_or_else(|error| panic!("HEAD probe failed: {error}"));
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        };
        let before = head();

        let mut guarded_vars = VariableStore::new(String::new());
        run_prompt_step(
            &mut guarded_vars,
            &compiled,
            &step,
            0,
            &HashMap::new(),
            None,
            Some(repo.path()),
            PromptStepOutput::Console(None),
            Some(Duration::from_secs(5)),
            "attempt",
            None,
            false,
            false,
            None,
            None,
            &Workspace::Local,
        )
        .await
        .unwrap_or_else(|error| panic!("guarded prompt failed: {error}"));
        assert_eq!(head(), before, "default prompt guard must keep HEAD fixed");

        let mut allowed_vars = VariableStore::new(String::new());
        run_prompt_step(
            &mut allowed_vars,
            &compiled,
            &step,
            0,
            &HashMap::new(),
            None,
            Some(repo.path()),
            PromptStepOutput::Console(None),
            Some(Duration::from_secs(5)),
            "attempt",
            None,
            false,
            true,
            None,
            None,
            &Workspace::Local,
        )
        .await
        .unwrap_or_else(|error| panic!("allowed prompt failed: {error}"));
        assert_ne!(head(), before, "allow_commit must bypass the prompt guard");
    }

    // -- execute_steps_with_dag: NodeRuntime wiring ----------------------------

    #[tokio::test]
    async fn test_execute_steps_with_dag_writes_pre_execution_runtime_onto_next_node() {
        // Given: a two-step workflow where step1 produces a known prev.success
        let _guard = crate::test_support::lock_process();
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "true"
  step2:
    command: "true"
"#;
        let compiled =
            crate::workflow::compile(make_config(yaml)).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let mut vars = VariableStore::new(String::new());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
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
            working_dir: Some(tmp.path()),
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        let before_second = std::sync::Mutex::new(None);
        // When: the whole workflow runs to completion
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|cp, graph| {
                if cp.step_name == "step2" && !graph.state.completed {
                    *before_second
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) =
                        graph.state.runtime.prev_success;
                }
                Ok(())
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        // The checkpoint before step2 contains step1's output without node copies.
        assert_eq!(
            *before_second
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            Some(true)
        );
        assert!(
            dag.nodes
                .values()
                .all(|node| node.runtime.prev_success.is_none())
        );
        assert!(
            dag.nodes[&start].runtime.visited_at.is_some(),
            "step1 should be marked visited after it completes"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_with_dag_resume_restores_prev_variables() {
        // Given: a workflow whose second step's command depends on `{prev.success}`
        // set by the first step -- this only resolves successfully if the DAG
        // resume path correctly restores `{prev.*}` variables.
        let _guard = crate::test_support::lock_process();
        let yaml = r#"
command: [echo]
steps:
  first:
    command: "true"
  second:
    command: "printf '%s' '{prev.success}' > second.txt"
"#;
        let compiled =
            crate::workflow::compile(make_config(yaml)).unwrap_or_else(|e| panic!("{e:?}"));
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));

        // Phase 1: run the workflow, but cancel the moment "second" is about
        // to start -- simulating an interruption between the two steps, in a
        // single process (mirrors what a Ctrl+C between steps would leave
        // behind: "first" fully ran, "second" never started).
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker = FileTracker::with_root(tmp.path().to_path_buf());
        let cancel = CancellationToken::new();
        let on_node_start = |cp: &NodeCheckpoint<'_>, _dag: &crate::dag::ExecutionDag| {
            if cp.step_name == "second" {
                cancel.cancel();
            }
            Ok(())
        };
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries: 10,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: Some(&cancel),
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: Some(tmp.path()),
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        let phase1_result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &on_node_start,
        )
        .await;
        assert!(
            matches!(&phase1_result, Err(CruiseError::Interrupted)),
            "cancellation before second executes must interrupt the workflow: {phase1_result:?}"
        );

        assert!(
            !tmp.path().join("second.txt").exists(),
            "second should not have run yet -- it was cancelled before executing"
        );

        // Phase 2: simulate a brand new process resuming the session -- fresh
        // VariableStore, fresh FileTracker, fresh DAG rebuilt from the same
        // compiled workflow -- restoring only the persisted runtime context
        // recorded by phase 1.
        let mut dag2 = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        dag2.adopt_runtime_from(&dag);
        let second_id = dag2
            .first_node_for_step("second")
            .unwrap_or_else(|| panic!("second not found in dag"))
            .clone();
        let runtime = dag2.state.runtime.clone();
        let mut vars2 = VariableStore::new(String::new());
        vars2.set_prev_output(runtime.prev_output);
        vars2.set_prev_input(runtime.prev_input);
        vars2.set_prev_stderr(runtime.prev_stderr);
        vars2.set_prev_success(runtime.prev_success);
        let mut tracker2 = FileTracker::with_root(tmp.path().to_path_buf());
        tracker2.restore_snapshots(runtime.file_snapshots);

        let ctx2 = ExecutionContext {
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
            working_dir: Some(tmp.path()),
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        // When: execution resumes at "second" using only the restored context
        execute_steps_with_dag(
            &ctx2,
            &mut vars2,
            &mut tracker2,
            &mut dag2,
            &second_id,
            &|_cp, _dag| Ok(()),
        )
        .await
        .unwrap_or_else(|e| panic!("resume failed -- {{prev.success}} was not restored: {e:?}"));

        // Then: `{prev.success}` resolved to "true" -- restored from phase 1,
        // not from an empty, freshly-constructed VariableStore.
        let output = std::fs::read_to_string(tmp.path().join("second.txt"))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(output, "true");
    }

    #[test]
    fn test_resolve_command_with_model_some() {
        let command = vec![
            "claude".to_string(),
            "--model".to_string(),
            "{model}".to_string(),
            "-p".to_string(),
        ];
        let resolved = resolve_command_with_model(&command, Some("sonnet"))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(resolved.command, vec!["claude", "--model", "sonnet", "-p"]);
        assert!(resolved.consumed_model_placeholder);
    }

    #[test]
    fn test_resolve_command_with_model_none() {
        let command = vec![
            "claude".to_string(),
            "--model".to_string(),
            "{model}".to_string(),
            "-p".to_string(),
        ];
        let resolved =
            resolve_command_with_model(&command, None).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(resolved.command, vec!["claude", "-p"]);
    }

    #[test]
    fn test_resolve_command_no_placeholder() {
        let command = vec!["claude".to_string(), "-p".to_string()];
        let resolved =
            resolve_command_with_model(&command, Some("opus")).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(resolved.command, vec!["claude", "-p"]);
        assert!(!resolved.consumed_model_placeholder);
    }

    #[test]
    fn test_resolve_command_model_equals_form_none() {
        let command = vec![
            "claude".to_string(),
            "--model=claude-opus-4-6".to_string(),
            "-p".to_string(),
        ];
        let resolved =
            resolve_command_with_model(&command, None).unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(resolved.command, vec!["claude", "-p"]);
    }

    #[test]
    fn test_resolve_command_model_equals_form_some() {
        let command = vec![
            "claude".to_string(),
            "--model={model}".to_string(),
            "-p".to_string(),
        ];
        let resolved = resolve_command_with_model(&command, Some("claude-opus-4-6"))
            .unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            resolved.command,
            vec!["claude", "--model=claude-opus-4-6", "-p"]
        );
        assert!(resolved.consumed_model_placeholder);
    }

    #[test]
    fn test_resolve_command_escaped_model_is_literal() {
        // Given: `{{model}}` -- escaped, so it's a literal `{model}`, not a placeholder
        let command = vec![
            "claude".to_string(),
            "--model".to_string(),
            "{{model}}".to_string(),
            "-p".to_string(),
        ];
        // When: resolved with a model given
        let resolved = resolve_command_with_model(&command, Some("sonnet"))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // Then: the literal `{model}` string survives untouched, and the
        // placeholder was NOT consumed (caller must still append --model itself)
        assert_eq!(resolved.command, vec!["claude", "--model", "{model}", "-p"]);
        assert!(!resolved.consumed_model_placeholder);
    }

    #[test]
    fn test_resolve_command_unsupported_placeholder_errors() {
        // Given: an unescaped placeholder other than `{model}`
        let command = vec![
            "claude".to_string(),
            "--foo".to_string(),
            "{foo}".to_string(),
        ];
        // When: resolved
        let err = resolve_command_with_model(&command, Some("sonnet"))
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        // Then: it's an error, same as a normal template's undefined placeholder
        assert!(
            matches!(err, CruiseError::UndefinedVariable(ref name) if name == "foo"),
            "expected UndefinedVariable(\"foo\"), got: {err:?}"
        );
    }

    #[test]
    fn test_resolve_command_escaped_other_placeholder_is_literal() {
        // Given: `{{foo}}` -- escaped, so it's a literal `{foo}`, never an error
        let command = vec![
            "claude".to_string(),
            "--foo".to_string(),
            "{{foo}}".to_string(),
        ];
        // When: resolved
        let resolved = resolve_command_with_model(&command, Some("sonnet"))
            .unwrap_or_else(|e| panic!("{e:?}"));
        // Then: literal `{foo}` passes through unresolved
        assert_eq!(resolved.command, vec!["claude", "--foo", "{foo}"]);
    }

    #[test]
    fn test_resolve_command_unclosed_brace_errors() {
        // Given: a command arg with an opening brace that's never closed
        let command = vec!["claude".to_string(), "{unclosed".to_string()];
        // When: resolved
        let err = resolve_command_with_model(&command, Some("sonnet"))
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        // Then: it's a template syntax error
        assert!(
            matches!(err, CruiseError::InvalidTemplateSyntax(_)),
            "expected InvalidTemplateSyntax, got: {err:?}"
        );
    }

    #[test]
    fn test_resolve_command_lone_closing_brace_errors() {
        // Given: a command arg with a lone unescaped `}`
        let command = vec!["claude".to_string(), "unexpected}".to_string()];
        // When: resolved
        let err = resolve_command_with_model(&command, None)
            .map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        // Then: it's a template syntax error
        assert!(
            matches!(err, CruiseError::InvalidTemplateSyntax(_)),
            "expected InvalidTemplateSyntax, got: {err:?}"
        );
    }

    #[test]
    fn test_get_next_step_sequential() {
        let yaml = r"
command: [echo]
steps:
  step_a:
    command: echo a
  step_b:
    command: echo b
  step_c:
    command: echo c
";
        let config = make_config(yaml);
        assert_eq!(
            get_next_step(&config.steps, "step_a", None),
            Some("step_b".to_string())
        );
        assert_eq!(
            get_next_step(&config.steps, "step_b", None),
            Some("step_c".to_string())
        );
        assert_eq!(get_next_step(&config.steps, "step_c", None), None);
    }

    #[test]
    fn test_get_next_step_explicit() {
        let yaml = r"
command: [echo]
steps:
  step_a:
    command: echo a
  step_b:
    command: echo b
  step_c:
    command: echo c
";
        let config = make_config(yaml);
        assert_eq!(
            get_next_step(&config.steps, "step_a", Some("step_c")),
            Some("step_c".to_string())
        );
    }

    #[test]
    fn test_get_next_step_not_found() {
        let yaml = r"
command: [echo]
steps:
  only_step:
    command: echo hello
";
        let config = make_config(yaml);
        assert_eq!(get_next_step(&config.steps, "only_step", None), None);
    }

    #[tokio::test]
    async fn test_run_command_workflow() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo hello"
  step2:
    command: "echo world"
"#;
        let result = run_config(yaml, "test", None).await;
        assert!(result.is_ok(), "workflow run failed: {result:?}");
    }

    #[tokio::test]
    async fn test_run_command_list_workflow() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command:
      - "echo hello"
      - "echo world"
"#;
        let result = run_config(yaml, "test", None).await;
        assert!(result.is_ok(), "workflow run failed: {result:?}");
    }

    #[tokio::test]
    async fn test_run_skip_step() {
        let yaml = r#"
command: [echo]
steps:
  skipped:
    command: "exit 1"
    skip: true
  normal:
    command: "echo done"
"#;
        let result = run_config(yaml, "", None).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.skipped, 1, "one step should be counted as skipped");
        assert_eq!(result.run, 1, "one step should be counted as run");
    }

    #[tokio::test]
    async fn workflow_call_first_step_preserves_both_guards_and_skip_fallback() {
        for (caller_skip, child_skip, caller_when, child_when, return_first) in [
            (true, false, "present", "present", false),
            (false, true, "present", "present", false),
            (false, false, "missing", "present", false),
            (false, false, "present", "missing", false),
            (true, false, "present", "present", true),
            (false, true, "present", "present", true),
            (false, false, "missing", "present", true),
            (false, false, "present", "missing", true),
        ] {
            let dir = TempDir::new().unwrap_or_else(|e| panic!("tempdir failed: {e}"));
            std::fs::write(dir.path().join("present"), "yes")
                .unwrap_or_else(|e| panic!("write present failed: {e}"));
            let (declaration, return_field, routing) = if return_first {
                (
                    "returns: [done]\n",
                    ", return: done",
                    "    on_return: {done: wrong}\n",
                )
            } else {
                ("", "", "")
            };
            let callee = format!(
                "{declaration}steps:\n  first: {{command: 'exit 1', skip: {child_skip}, when: {{exists: {child_when}}}{return_field}}}\n  second: {{command: 'true'}}\n"
            );
            std::fs::write(dir.path().join("callee.yaml"), callee)
                .unwrap_or_else(|e| panic!("write callee failed: {e}"));
            let root = format!(
                "command: [echo]\nsteps:\n  call:\n    workflow_call: ./callee.yaml\n    skip: {caller_skip}\n    when: {{exists: {caller_when}}}\n    next: end\n{routing}  wrong: {{command: 'exit 1'}}\n  end: {{command: 'true'}}\n"
            );
            let config =
                WorkflowConfig::from_yaml(&root).unwrap_or_else(|e| panic!("parse failed: {e}"));
            let resolved = crate::workflow_call::resolve_workflow_calls_with_defaults(
                config,
                dir.path(),
                &crate::workflow_defaults::WorkflowDefaults::default(),
            )
            .unwrap_or_else(|e| panic!("resolution failed: {e}"));
            let yaml = serde_yaml::to_string(&resolved)
                .unwrap_or_else(|e| panic!("serialization failed: {e}"));
            let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf())
                .await
                .unwrap_or_else(|e| panic!("workflow failed: {e}"));
            assert_eq!(result.skipped, 1);
            assert_eq!(result.run, 2);
        }
    }

    #[tokio::test]
    async fn test_run_dynamic_skip_step() {
        let yaml = r#"
command: [echo]
steps:
  first:
    command: "echo success"
  skipped:
    command: "exit 1"
    skip: prev.success
  normal:
    command: "echo done"
"#;
        let result = run_config(yaml, "", None).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.skipped, 1, "one step should be counted as skipped");
        assert_eq!(result.run, 2, "two steps should be counted as run");
    }

    #[tokio::test]
    async fn test_skipped_step_with_next_proceeds_to_sequential_step() {
        // Given: a successful step followed by a dynamically skipped step with `next:`.
        let yaml = r#"
command: [echo]
steps:
  wait:
    command: "true"
  fix:
    skip: prev.success
    command: "echo FIXING"
    next: wait
  merge:
    command: "true"
"#;

        // When: the workflow runs and `fix` is skipped by `prev.success`.
        let result = run_config(yaml, "", None).await;

        // Then: execution falls through to `merge` instead of stopping early.
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.run, 2, "wait and merge should run");
        assert_eq!(result.skipped, 1, "fix should be counted as skipped");
    }

    #[tokio::test]
    async fn test_static_skipped_step_with_next_proceeds() {
        // Given: a statically skipped step has an explicit `next:` loop.
        let yaml = r#"
command: [echo]
steps:
  wait:
    command: "true"
  fix:
    skip: true
    command: "echo FIXING"
    next: wait
  merge:
    command: "true"
"#;

        // When: the workflow runs and `fix` is skipped by `skip: true`.
        let result = run_config(yaml, "", None).await;

        // Then: execution falls through to the definition-order successor.
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.run, 2, "wait and merge should run");
        assert_eq!(result.skipped, 1, "fix should be counted as skipped");
    }

    #[tokio::test]
    async fn test_user_skipped_step_with_next_proceeds() {
        // Given: a user-skippable step has an explicit `next:` loop.
        let yaml = r#"
command: [echo]
steps:
  wait:
    command: "true"
  fix:
    command: "echo FIXING"
    next: wait
  merge:
    command: "true"
"#;

        // When: the user-selected skip list skips `fix`.
        let result = run_config_with_skipped(yaml, "", None, &["fix"]).await;

        // Then: execution falls through to the definition-order successor.
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.run, 2, "wait and merge should run");
        assert_eq!(result.skipped, 1, "fix should be counted as skipped");
    }

    #[tokio::test]
    async fn test_after_pr_skipped_step_with_next_reaches_merge() {
        // Given: an after-pr workflow matching the CI-fix loop followed by merge.
        let yaml = r#"
command: [echo]
steps:
  build:
    command: "true"
after-pr:
  wait:
    command: "true"
  fix:
    skip: prev.success
    command: "echo FIXING"
    next: wait
  merge:
    command: "true"
"#;

        // When: the after-pr workflow skips `fix` after `wait` succeeds.
        let result = run_after_pr_config_with_skipped(yaml, "", &[]).await;

        // Then: after-pr execution reaches `merge` instead of ending after the skipped step.
        let result = result.unwrap_or_else(|e| panic!("after-pr failed: {e:?}"));
        assert_eq!(result.run, 2, "wait and merge should run");
        assert_eq!(result.skipped, 1, "fix should be counted as skipped");
    }

    #[tokio::test]
    async fn test_run_from_step() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "exit 1"
  step2:
    command: "echo hello"
"#;
        let result = run_config(yaml, "", Some("step2")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_loop_protection() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo loop"
    next: step1
"#;
        let result = run_config_with_retries(yaml, "", None, 2, 0).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn if_fail_sync_route_is_bounded_by_max_retries() {
        let yaml = r"
command: [echo]
steps:
  sync-base:
    command: 'true'
  squash-merge:
    command: 'exit 1'
    if:
      fail: sync-base
";
        let result = run_config_with_retries(yaml, "", None, 2, 0).await;

        assert!(
            matches!(
                &result,
                Err(CruiseError::LoopProtection {
                    from,
                    to,
                    max_retries: 2,
                    edge_counts,
                    ..
                }) if from == "sync-base"
                    && to == "squash-merge"
                    && edge_counts.iter().any(|(edge_from, edge_to, traversals)| {
                        edge_from == "squash-merge" && edge_to == "sync-base" && *traversals == 2
                    })
            ),
            "repeated if.fail sync must stop at its edge budget: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn generic_command_if_fail_keeps_shared_edge_budget() {
        for (ci_failures, expected_merge_attempts) in [(0_usize, 3_usize), (1, 2), (2, 1)] {
            let root = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
            let yaml = format!(
                r#"
command: [echo]
steps:
  sync-base:
    command: 'printf sync >> sync-count'
  resolve-conflict:
    skip: prev.success
    command: 'true'
  push-after-sync:
    command: 'true'
  wait-ci:
    command: |-
      count=0
      if [ -f wait-count ]; then count=$(cat wait-count); fi
      count=$((count + 1))
      printf '%s\n' "$count" > wait-count
      if [ "$count" -le {ci_failures} ]; then exit 1; fi
      exit 0
  fix-ci-error:
    skip: prev.success
    command: 'printf fix >> fix-count'
    next: wait-ci
  squash-merge:
    command: 'printf merge >> merge-count; exit 1'
    if:
      fail: sync-base
"#
            );
            let result = run_config_inner(
                &yaml,
                "",
                None,
                root.path().to_path_buf(),
                3,
                0,
                None,
                None,
                &NoOpOptionHandler,
                &[],
            )
            .await;

            assert!(
                matches!(
                    &result,
                    Err(CruiseError::LoopProtection { max_retries: 3, .. })
                ),
                "{ci_failures} CI fixes should keep consuming the generic command's shared edge budget: {result:?}"
            );
            let merge_attempts = std::fs::read_to_string(root.path().join("merge-count"))
                .unwrap_or_default()
                .matches("merge")
                .count();
            assert_eq!(
                merge_attempts,
                expected_merge_attempts,
                "{ci_failures} CI fixes should leave {} base resyncs",
                expected_merge_attempts - 1
            );
            let fix_attempts = std::fs::read_to_string(root.path().join("fix-count"))
                .unwrap_or_default()
                .matches("fix")
                .count();
            assert_eq!(fix_attempts, ci_failures);
        }
    }
    #[expect(
        clippy::too_many_lines,
        reason = "covers the native resync budget boundary"
    )]
    #[test]
    fn native_resync_resets_other_after_pr_budgets_and_preserves_its_own_limit() {
        let yaml = r"
command: [echo]
flags:
  merge: {}
steps:
  work:
    command: 'true'
after-pr:
  sync-base:
    command: 'true'
  resolve-conflict:
    skip: prev.success
    command: 'true'
  push-after-sync:
    command: 'true'
  wait-ci:
    command: 'true'
  fix-ci-error:
    skip: prev.success
    command: 'true'
    next: wait-ci
  squash-merge:
    squash-merge: true
    flag: merge
    if:
      fail: sync-base
";
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config)
            .unwrap_or_else(|error| panic!("compile native resync workflow: {error}"))
            .to_after_pr_compiled();
        let mut graph = crate::graph::build_graph(&compiled, 3)
            .unwrap_or_else(|error| panic!("build after-pr graph: {error}"));
        for edge in graph.edge_pairs() {
            graph.state.edge_counts.insert(
                edge,
                crate::graph::EdgeCounter {
                    traversals: 3,
                    budgeted_traversals: 3,
                },
            );
        }
        let resync_edge = ("squash-merge".to_owned(), "sync-base".to_owned());
        graph.state.edge_counts.insert(
            resync_edge.clone(),
            crate::graph::EdgeCounter {
                traversals: 7,
                budgeted_traversals: 1,
            },
        );
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries: 3,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: None,
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        let resync = Transition {
            target: Some("sync-base".to_owned()),
            reason: TransitionReason::IfFailGoto {
                target: "sync-base".to_owned(),
            },
            budgeted: true,
            native_resync: true,
            group_retry: None,
        };

        for expected_resyncs in [2, 3] {
            accept_transition(&ctx, &mut graph, "squash-merge", &resync)
                .unwrap_or_else(|error| panic!("native resync should be allowed: {error}"));
            assert_eq!(
                graph.state.edge_counts[&resync_edge],
                crate::graph::EdgeCounter {
                    traversals: expected_resyncs + 6,
                    budgeted_traversals: expected_resyncs,
                }
            );
            assert!(
                graph
                    .state
                    .edge_counts
                    .iter()
                    .filter(|(edge, _)| *edge != &resync_edge)
                    .all(|(_, count)| count.traversals == 3 && count.budgeted_traversals == 0),
                "native resync must clear budgets without losing traversal history"
            );
        }

        let Err(error) = accept_transition(&ctx, &mut graph, "squash-merge", &resync) else {
            panic!("native resync must stop at max_retries");
        };
        assert!(
            matches!(
                &error,
                CruiseError::LoopProtection {
                    from,
                    to,
                    max_retries: 3,
                    edge_counts,
                    ..
                } if from == "squash-merge"
                    && to == "sync-base"
                    && edge_counts.iter().any(|(edge_from, edge_to, traversals)| {
                        edge_from == "squash-merge" && edge_to == "sync-base" && *traversals == 3
                    })
            ),
            "resync limit must be enforced on its own edge: {error:?}"
        );
    }

    #[tokio::test]
    async fn test_zero_max_retries_rejects_first_budgeted_transition() {
        // Given: a linear workflow with no loop edge.
        let yaml = r"
command: [echo]
steps:
  first:
    command: echo first
  second:
    command: echo second
";

        // When: the global loop ceiling is explicitly zero.
        let result = run_config_with_retries(yaml, "", None, 0, 0).await;

        // Plan 3.2 preserves ordinary-edge accounting. Only skip paths are exempt.
        assert!(
            matches!(result, Err(CruiseError::LoopProtection { from, to, max_retries: 0, edge_counts, .. }) if from == "first" && to == "second" && edge_counts.is_empty())
        );
    }

    #[tokio::test]
    async fn test_loop_protection_error_lists_skipped_step_in_edge() {
        // Given: "test" always transitions to "only-english" (user-skipped), which
        // falls through back to "test" (its own `next:` is ignored while skipped),
        // forming a loop counted on the "test -> only-english" edge -- mirroring
        // the real-world report where a skipped step's edge still trips loop protection.
        let yaml = r#"
command: [echo]
steps:
  only-english:
    command: "echo should not run"
  test:
    command: "true"
    next: only-english
"#;
        let skipped = vec!["only-english".to_string()];
        let dir = std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}"));

        // When: the loop exceeds max_retries
        let result = run_config_inner(
            yaml,
            "",
            Some("test"),
            dir,
            2,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &skipped,
        )
        .await;

        // Then: loop protection fires and the error records "only-english" as skipped
        let Err(err) = result else {
            panic!("expected loop protection error, got Ok");
        };
        let CruiseError::LoopProtection { skipped_steps, .. } = err else {
            panic!("expected LoopProtection, got: {err:?}");
        };
        assert!(
            skipped_steps.contains(&"only-english".to_string()),
            "expected skipped_steps to include the user-skipped target, got: {skipped_steps:?}"
        );
    }

    #[tokio::test]
    async fn test_loop_protection_error_has_empty_skipped_steps_when_nothing_skipped() {
        // Given: the same kind of self-looping workflow but with no user-selected skips
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo loop"
    next: step1
"#;
        let dir = std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}"));

        // When: loop protection fires
        let result = run_config_inner(
            yaml,
            "",
            None,
            dir,
            2,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;

        // Then: skipped_steps is empty
        let Err(err) = result else {
            panic!("expected loop protection error, got Ok");
        };
        let CruiseError::LoopProtection { skipped_steps, .. } = err else {
            panic!("expected LoopProtection, got: {err:?}");
        };
        assert!(
            skipped_steps.is_empty(),
            "expected empty skipped_steps when nothing was skipped, got: {skipped_steps:?}"
        );
    }

    #[tokio::test]
    async fn test_on_step_log_emits_skip_line_for_user_skipped_step() {
        // Given: a two-step workflow where "only-english" is user-skipped
        let yaml = r#"
command: [echo]
steps:
  test:
    command: "true"
  only-english:
    command: "echo should not run"
"#;
        let captured = std::sync::Mutex::new(Vec::new());
        let dir = std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}"));

        // When: the workflow runs with "only-english" skipped
        let result =
            run_config_with_log(yaml, "", None, dir, 10, &["only-english"], &captured).await;

        // Then: the run succeeds and an "info" line records the skip
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let lines = captured.into_inner().unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            lines
                .iter()
                .any(|(stream, line)| stream == "info" && line == "skipping: only-english"),
            "expected an (\"info\", \"skipping: only-english\") entry, got: {lines:?}"
        );
    }

    #[tokio::test]
    async fn test_on_step_log_emits_transition_line_for_sequential_edge() {
        // Given: a simple two-step sequential workflow
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "true"
  step2:
    command: "true"
"#;
        let captured = std::sync::Mutex::new(Vec::new());
        let dir = std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}"));

        // When: the workflow runs to completion
        let result = run_config_with_log(yaml, "", None, dir, 10, &[], &captured).await;

        // Then: an "info" line records the step1 -> step2 transition
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let lines = captured.into_inner().unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            lines.iter().any(|(stream, line)| {
                stream == "info" && line.contains("-> step1 -> step2 [sequential] (edge 1/")
            }),
            "expected a transition (\"info\", ...) entry, got: {lines:?}"
        );
    }

    #[tokio::test]
    async fn test_on_step_log_when_skip_includes_no_files_match_suffix() {
        // Given: an empty temp dir and a when.exists-skipped step
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  fix:
    command: "echo FIXING"
    when:
      exists: "*.definitely-missing"
  done:
    command: "echo done"
"#;
        let captured = std::sync::Mutex::new(Vec::new());

        // When: "fix" is skipped because the glob has no matches
        let result =
            run_config_with_log(yaml, "", None, dir.path().to_path_buf(), 10, &[], &captured).await;

        // Then: the info line carries the "(no files match when.exists)" suffix
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let lines = captured.into_inner().unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            lines.iter().any(|(stream, line)| {
                stream == "info" && line == "skipping: fix (no files match when.exists)"
            }),
            "expected when-skip info line with suffix, got: {lines:?}"
        );
    }

    #[test]
    fn test_dry_run_prints_steps() {
        let yaml = r#"
command: [claude, -p]
steps:
  plan:
    prompt: "Plan: {input}"
  implement:
    command: "cargo build"
    if:
      file-changed: plan
"#;
        let config = make_config(yaml);
        print_dry_run(&config, None);
    }

    #[test]
    fn test_dry_run_lists_flags_and_flagged_steps() {
        let yaml = r"
command: [claude, -p]
flags:
  deploy:
    description: Run the deploy step
steps:
  ship:
    command: echo ship
    flag: deploy
";
        let config = make_config(yaml);
        assert_eq!(config.flags.len(), 1);
        assert_eq!(
            config.steps["ship"]
                .flag
                .as_ref()
                .map(crate::config::StringOrVec::as_slice),
            Some(&["deploy".to_string()][..])
        );
        print_dry_run(&config, None);
    }

    #[test]
    fn test_dry_run_with_from() {
        let yaml = r"
command: [claude, -p]
steps:
  step1:
    command: echo skip
  step2:
    command: echo show
";
        let config = make_config(yaml);
        print_dry_run(&config, Some("step2"));
    }

    #[tokio::test]
    async fn test_top_level_env_passed_to_command() {
        let yaml = r#"
command: [echo]
env:
  CRUISE_TOP_ENV: top_value
steps:
  step1:
    command: 'test "$CRUISE_TOP_ENV" = top_value'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(result.is_ok(), "top-level env was not passed: {result:?}");
    }

    #[tokio::test]
    async fn test_step_env_overrides_top_level() {
        let yaml = r#"
command: [echo]
env:
  CRUISE_OVERRIDE_ENV: top_value
steps:
  step1:
    command: 'test "$CRUISE_OVERRIDE_ENV" = step_value'
    env:
      CRUISE_OVERRIDE_ENV: step_value
"#;
        let result = run_config(yaml, "", None).await;
        assert!(result.is_ok(), "step env override did not work: {result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_env_variable_resolution() {
        let yaml = r#"
command: [echo]
env:
  CRUISE_INPUT_ENV: "{input}"
steps:
  step1:
    command: 'test "$CRUISE_INPUT_ENV" = myinput'
"#;
        let result = run_config(yaml, "myinput", None).await;
        assert!(result.is_ok(), "env variable resolution failed: {result:?}");
    }

    #[tokio::test]
    async fn test_variable_resolution_in_command() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo {input}"
"#;
        let result = run_config(yaml, "hello", None).await;
        assert!(result.is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_escaped_braces_in_command_are_literal() {
        // Given: a step command mixing an escaped `{{input}}` (-> literal "{input}")
        // with an unescaped `{input}` (-> the actual input value)
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: 'test "prefix {{input}} suffix {input}" = "prefix {input} suffix abc123"'
"#;
        // When: run with input "abc123"
        let result = run_config(yaml, "abc123", None).await;
        // Then: the escaped braces resolve to a literal "{input}", the unescaped
        // one resolves to the actual input value
        assert!(
            result.is_ok(),
            "escaped braces in command should be literal: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_escaped_braces_in_env_are_literal() {
        // Given: an env value using `{{input}}`, which should resolve to the
        // literal string "{input}" rather than substituting the input value
        let yaml = r#"
command: [echo]
env:
  CRUISE_LITERAL_BRACE: "{{input}}"
steps:
  step1:
    command: 'test "$CRUISE_LITERAL_BRACE" = "{{input}}"'
"#;
        // When: run with any input
        let result = run_config(yaml, "myinput", None).await;
        // Then: both sides resolve to the literal "{input}" and match
        assert!(
            result.is_ok(),
            "escaped braces in env should be literal: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prev_success_true_propagation() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: echo hello
  step2:
    command: 'test "{prev.success}" = true'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prev.success should be true after success: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prev_success_false_after_failure() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: exit 1
  step2:
    command: 'test "{prev.success}" = false'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prev.success should be false after failure: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_command_failure_does_not_stop_workflow() {
        let yaml = r"
command: [echo]
steps:
  step1:
    command: exit 1
  step2:
    command: echo done
";
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "workflow should continue after command failure: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prev_stderr_propagation() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "printf 'hello_err' >&2; true"
  step2:
    command: test -n "$PREV_STDERR"
    env:
      PREV_STDERR: "{prev.stderr}"
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prev.stderr should be propagated to env: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_next_field_skips_steps() {
        let yaml = r"
command: [echo]
steps:
  step1:
    command: echo hello
    next: step3
  step2:
    command: exit 1
  step3:
    command: echo done
";
        let result = run_config(yaml, "", None).await;
        assert!(result.is_ok(), "next field should skip step2: {result:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_env_prev_success_variable() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: echo hello
  step2:
    command: test "$RESULT" = true
    env:
      RESULT: "{prev.success}"
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prev.success template in env should work: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prompt_output_as_prev_output() {
        let yaml = r#"
command: [cat]
steps:
  step1:
    prompt: "hello_output"
  step2:
    command: 'test "{prev.output}" = hello_output'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prompt output should be accessible as prev.output: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prev_output_accessible_in_subsequent_steps() {
        let yaml = r#"
command: [cat]
steps:
  step1:
    prompt: "stored_value"
  step2:
    command: 'test "{prev.output}" = stored_value'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prev.output should be accessible in subsequent steps: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_command_list_partial_failure() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command:
      - echo success
      - exit 1
  step2:
    command: 'test "{prev.success}" = false'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "partial command list failure should set prev.success=false: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_skip_true_with_if_condition() {
        let yaml = r"
command: [echo]
steps:
  step1:
    command: exit 1
    skip: true
    if:
      file-changed: step1
  step2:
    command: echo done
";
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "skip:true should take priority over if condition: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_skipped_step_preserves_prev_vars() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: echo hello
  step2:
    command: exit 1
    skip: true
  step3:
    command: 'test "{prev.success}" = true'
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "skipped step should not update prev vars: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_prompt_to_command_chain() {
        let yaml = r#"
command: [cat]
steps:
  prompt_step:
    prompt: "chain_data"
  command_step:
    command: test "$OUTPUT" = chain_data
    env:
      OUTPUT: "{prev.output}"
"#;
        let result = run_config(yaml, "", None).await;
        assert!(
            result.is_ok(),
            "prompt output should be usable in command env via prev.output: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_on_node_start_callback_called() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo hello"
  step2:
    command: "echo world"
"#;
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));
        let mut called_steps: Vec<String> = Vec::new();
        let called_ref = std::sync::Mutex::new(&mut called_steps);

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
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        let result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|cp, graph| {
                if graph.state.completed {
                    return Ok(());
                }
                called_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(cp.step_name.to_string());
                Ok(())
            },
        )
        .await;

        assert!(result.is_ok());
        assert_eq!(called_steps, vec!["step1", "step2"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_run_prompt_step_stdout_still_captured_when_stderr_present() {
        // Given: an LLM command that writes specific content to stdout and noise to stderr
        // When: the prompt step runs
        // Then: stdout is captured to prev.output and stderr is captured to prev.stderr
        // NOTE: Both variables are checked in the same step2 via env vars, before any subsequent
        // command step could overwrite prev.stderr.
        let yaml = r#"
command: [sh, -c, "cat >/dev/null; printf chain_value; printf noise >&2"]
steps:
  step1:
    prompt: "produce separate stdout and stderr"
  step2:
    command: 'sh -c "test \"$PREV_OUT\" = chain_value && test \"$PREV_ERR\" = noise"'
    env:
      PREV_OUT: "{prev.output}"
      PREV_ERR: "{prev.stderr}"
"#;
        let result = run_config(yaml, "", None).await;
        let result = result.unwrap_or_else(|e| panic!("workflow run failed: {e:?}"));
        assert_eq!(
            result.failed, 0,
            "stdout and stderr should both be captured correctly"
        );
    }

    // --- if.no-file-changes tests ---

    #[tokio::test]
    async fn test_if_no_file_changes_fail_fails_when_no_changes() {
        // Given: a step with if.no-file-changes: failed whose command does NOT create any files
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  implement:
    command: "echo no file changes"
    if:
      no-file-changes: failed
  next_step:
    command: "echo should not run"
"#;
        // When: executed in a temp dir where no files are written
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow fails with StepMadeNoFileChanges
        assert!(result.is_err(), "expected Err but got Ok");
        let err = result.map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(
            matches!(err, CruiseError::StepMadeNoFileChanges(_)),
            "expected StepMadeNoFileChanges, got: {err:?}"
        );
        assert!(
            err.to_string().contains("implement"),
            "error should mention step name, got: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_no_file_changes_fail_ok_when_files_changed() {
        // Given: a step with if.no-file-changes: failed whose command DOES create a file
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let output_file = dir.path().join("output.txt");
        let yaml = format!(
            r#"
command: [echo]
steps:
  implement:
    command: "touch {}"
    if:
      no-file-changes: failed
"#,
            output_file.display()
        );
        // When: executed in the temp dir (tracker detects the new file)
        let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow succeeds
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
    }

    #[tokio::test]
    async fn test_if_no_file_changes_failed_handled_by_if_fail_goto() {
        // Given: a step with BOTH no-file-changes: failed and if.fail: recover,
        // whose command does NOT create any files.
        // When: executed, the no-change failure is handled by the if.fail jump
        // instead of aborting the workflow (documented precedence: if.fail wins).
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  implement:
    command: "echo no file changes"
    if:
      no-file-changes: failed
      fail: recover
  recover:
    command: "echo recovered"
  done:
    command: "echo done"
"#;
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the workflow reaches recover and done without StepMadeNoFileChanges
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(
            result.run, 3,
            "implement + recover + done should run when if.fail takes precedence"
        );
        assert_eq!(
            result.failed, 0,
            "a no-file-changes failure recovered by if.fail is not an unresolved failure"
        );
    }

    #[tokio::test]
    async fn test_if_no_file_changes_failed_handled_by_if_fail_retry_hits_loop_protection() {
        // Given: a step with BOTH no-file-changes: failed and if.fail: {retry: true},
        // whose command never creates any files. The retry handler keeps re-running
        // the step until loop protection kicks in -- it must not surface as
        // StepMadeNoFileChanges.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  implement:
    command: "echo no file changes ever"
    if:
      no-file-changes: failed
      fail:
        retry: true
"#;
        let result = run_config_inner(
            yaml,
            "",
            None,
            dir.path().to_path_buf(),
            3,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        let Err(err) = result else {
            panic!("expected loop protection error")
        };
        let msg = err.to_string();
        assert!(
            !matches!(err, CruiseError::StepMadeNoFileChanges(_)),
            "if.fail retry must take precedence over the bare no-file-changes abort, got: {msg}"
        );
        assert!(
            msg.contains("loop protection"),
            "expected loop protection after retries, got: {msg}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_no_file_changes_retry_reruns_step_when_no_changes() {
        // Given: a step with if.no-file-changes: retry and a counter file
        // The step runs N times before creating a file (simulated with a counter).
        // Counter is stored OUTSIDE the tracked dir so it doesn't cause spurious change detection.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let counter_dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}")); // not tracked
        let output_file = dir.path().join("output.txt");
        let counter_file = counter_dir.path().join("counter.txt");
        // Write initial counter value
        std::fs::write(&counter_file, "0").unwrap_or_else(|e| panic!("{e:?}"));
        // The command increments counter and creates output.txt only when counter reaches 2.
        // On attempt 1: counter 0->1, no output.txt -> no tracked file change -> nfc retry fires.
        // On attempt 2: counter 1->2, output.txt created -> tracked file change -> proceed to done.
        let yaml = format!(
            r#"
command: [sh, -c]
steps:
  implement:
    command: >-
      COUNT=$(cat {counter}) &&
      NEW=$((COUNT+1)) &&
      echo $NEW > {counter} &&
      if [ $NEW -ge 2 ]; then touch {output}; fi
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#,
            counter = counter_file.display(),
            output = output_file.display()
        );
        // When: executed
        let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow succeeds after retry (implement ran twice, then done)
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        assert_eq!(
            result.unwrap_or_else(|e| panic!("{e:?}")).run,
            3,
            "implement (*2 attempts) + done = 3 executions"
        );
    }

    #[tokio::test]
    async fn test_if_no_file_changes_retry_triggers_loop_protection() {
        // Given: a step with if.no-file-changes: retry that NEVER creates any files
        let yaml = r#"
command: [echo]
steps:
  implement:
    command: "echo no changes ever"
    if:
      no-file-changes: retry
"#;
        // When: executed with max_retries=3 (loop protection kicks in)
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let result = run_config_inner(
            yaml,
            "",
            None,
            dir.path().to_path_buf(),
            3,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        // Then: workflow fails with LoopProtection
        assert!(result.is_err(), "expected Err but got Ok");
        let err = result.map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(
            matches!(err, CruiseError::LoopProtection { .. }),
            "expected LoopProtection, got: {err:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_no_file_changes_retry_not_triggered_when_files_changed() {
        // Given: a step with if.no-file-changes: retry that DOES create a file
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let output_file = dir.path().join("output.txt");
        let yaml = format!(
            r#"
command: [echo]
steps:
  implement:
    command: "touch {}"
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#,
            output_file.display()
        );
        // When: executed
        let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow runs both steps (no retry loop)
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.run, 2, "both steps should run (no extra retry)");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_file_changed_and_no_file_changes_retry_combo() {
        // Given: a step with BOTH if.file-changed (jump) and if.no-file-changes: retry,
        // where the command DOES change a file.
        // When no-file-changes is set, the file-changed snapshot is suppressed (no-file-changes
        // takes precedence for change detection). Files changed -> no-file-changes does NOT trigger,
        // workflow proceeds to the sequential next step.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let output_file = dir.path().join("output.txt");
        let yaml = format!(
            r#"
command: [echo]
steps:
  implement:
    command: "touch {}"
    if:
      file-changed: implement
      no-file-changes: retry
  loop_back:
    command: "echo jumped here"
  done:
    command: "echo done"
"#,
            output_file.display()
        );
        // When: executed
        let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow completes without retry (files changed, nfc does not trigger)
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        // implement -> loop_back -> done = 3 steps
        let r = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.run, 3, "implement + loop_back + done should all run");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn if_head_changed_ignores_worktree_edits_without_commit() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(repo.path());
        std::fs::write(
            repo.path().join(".gitignore"),
            "test-results/\n.formal-tools/\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(repo.path().join("tracked.txt"), "before")
            .unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::run_git_ok(repo.path(), &["add", ".gitignore", "tracked.txt"]);
        crate::test_support::run_git_ok(repo.path(), &["commit", "-m", "head condition fixture"]);

        let yaml = r#"
command: [echo]
steps:
  inspect:
    command: |
      printf edited > tracked.txt
      mkdir -p test-results .formal-tools
      printf result > test-results/result.txt
      printf cache > .formal-tools/cache
    if:
      head-changed: jump
  continue:
    command: "printf continued > continued.txt"
    next: done
  jump:
    command: "printf jumped > jumped.txt"
  done:
    command: "true"
"#;
        run_config_inner(
            yaml,
            "",
            None,
            repo.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));

        assert_eq!(
            std::fs::read_to_string(repo.path().join("tracked.txt"))
                .unwrap_or_else(|error| panic!("{error}")),
            "edited"
        );
        assert!(repo.path().join("test-results/result.txt").exists());
        assert!(repo.path().join(".formal-tools/cache").exists());
        assert!(repo.path().join("continued.txt").exists());
        assert!(!repo.path().join("jumped.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn if_head_changed_jumps_after_commit() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(repo.path());
        std::fs::write(
            repo.path().join(".gitignore"),
            "test-results/\n.formal-tools/\n",
        )
        .unwrap_or_else(|error| panic!("{error}"));
        std::fs::write(repo.path().join("tracked.txt"), "before")
            .unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::run_git_ok(repo.path(), &["add", ".gitignore", "tracked.txt"]);
        crate::test_support::run_git_ok(repo.path(), &["commit", "-m", "head condition fixture"]);

        let yaml = r#"
command: [echo]
steps:
  inspect:
    command: |
      printf edited > tracked.txt
      mkdir -p test-results .formal-tools
      printf result > test-results/result.txt
      printf cache > .formal-tools/cache
      git add tracked.txt
      git commit -m "verified fix"
    if:
      head-changed: jump
  continue:
    command: "printf continued > continued.txt"
    next: done
  jump:
    command: "printf jumped > jumped.txt"
  done:
    command: "true"
"#;
        run_config_inner(
            yaml,
            "",
            None,
            repo.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));

        assert!(repo.path().join("jumped.txt").exists());
        assert!(!repo.path().join("continued.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn accepted_conflict_status_preserves_head_changed_resolver_transition() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(repo.path());
        std::fs::write(repo.path().join("tracked.txt"), "before")
            .unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::run_git_ok(repo.path(), &["add", "tracked.txt"]);
        crate::test_support::run_git_ok(repo.path(), &["commit", "-m", "status fixture"]);

        let yaml = r#"
command: [echo]
steps:
  seed:
    command: 'true'
after-pr:
  apply:
    command: |
      printf 'run\n' >> invocations
      printf 'rate limit exceeded\n' >&2
      git commit --allow-empty -m "accepted conflict status"
      exit 75
    accepted_exit_codes: [0, 75]
    next: terminal
    if:
      head-changed: resolver
  continue:
    command: "printf continued > continued.txt"
    next: terminal
  resolver:
    command: 'test "{prev.success}" = false && printf resolver > resolver.txt'
    next: terminal
  terminal:
    command: "true"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|error| panic!("{error:?}"));
        let after_compiled = compiled.to_after_pr_compiled();
        let mut dag =
            crate::dag::build_dag(&after_compiled, 10).unwrap_or_else(|error| panic!("{error:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker = FileTracker::with_root(repo.path().to_path_buf());
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &after_compiled,
            max_retries: 10,
            rate_limit_retries: 2,
            on_step_start: &|_| Ok(()),
            cancel_token: None,
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: Some(repo.path()),
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        let result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|_checkpoint, _dag| Ok(()),
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));

        assert_eq!(
            result.failed, 0,
            "accepted status must not count as failure"
        );
        assert!(repo.path().join("resolver.txt").exists());
        let invocations = std::fs::read_to_string(repo.path().join("invocations"))
            .unwrap_or_else(|error| panic!("read invocation count: {error}"));
        assert_eq!(invocations.lines().count(), 1, "{invocations:?}");
        assert!(!repo.path().join("continued.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn required_command_failure_stops_before_next_and_if_fail_effects() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let yaml = r#"
command: [echo]
steps:
  required:
    command: "exit 1"
    accepted_exit_codes: [0, 75]
    if:
      fail: recover
  next:
    command: "touch next-effect"
  recover:
    command: "touch recover-effect"
"#;
        let result = run_config_inner(
            yaml,
            "",
            None,
            repo.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;

        let Err(error) = result else {
            panic!("expected RequiredCommandFailed, got Ok");
        };
        let CruiseError::RequiredCommandFailed {
            step, exit_code, ..
        } = error
        else {
            panic!("expected RequiredCommandFailed, got {error:?}");
        };
        assert_eq!(step, "required");
        assert_eq!(exit_code, Some(1));
        assert!(!repo.path().join("next-effect").exists());
        assert!(!repo.path().join("recover-effect").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn required_command_runtime_error_is_typed() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let yaml = r#"
command: [echo]
steps:
  required:
    command: "sleep 5"
    accepted_exit_codes: [0]
    timeout: "1"
  next:
    command: "touch next-effect"
"#;
        let result = run_config_inner(
            yaml,
            "",
            None,
            repo.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;

        let Err(error) = result else {
            panic!("expected RequiredCommandFailed for runtime error, got Ok");
        };
        let CruiseError::RequiredCommandFailed { step, detail, .. } = error else {
            panic!("expected RequiredCommandFailed for runtime error, got {error:?}");
        };
        assert_eq!(step, "required");
        assert!(detail.contains("timed out"), "{detail}");
        assert!(!repo.path().join("next-effect").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn require_bubblewrap_runs_command_backend_unconfined() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        let yaml = r#"
command: [sh, -c, "touch prompt-spawned"]
steps:
  protected:
    prompt: "Write the requested fix."
    require_bubblewrap: true
  next:
    command: "touch next-effect"
"#;
        run_config_inner(
            yaml,
            "task",
            None,
            repo.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
        .unwrap_or_else(|error| panic!("requested isolation must not block command: {error}"));

        assert!(repo.path().join("prompt-spawned").exists());
        assert!(repo.path().join("next-effect").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn if_head_changed_does_not_jump_after_failed_commit() {
        let repo = TempDir::new().unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(repo.path());
        std::fs::write(repo.path().join("tracked.txt"), "before")
            .unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::run_git_ok(repo.path(), &["add", "tracked.txt"]);
        crate::test_support::run_git_ok(repo.path(), &["commit", "-m", "head condition fixture"]);
        let head_before = current_git_head(Some(repo.path()))
            .unwrap_or_else(|| panic!("fixture repository should have a HEAD"));

        let yaml = r#"
command: [echo]
steps:
  inspect:
    command: |
      printf edited > tracked.txt
      git add tracked.txt
      git commit -m "failed commit"
      exit 1
    if:
      head-changed: jump
  continue:
    command: "printf continued > continued.txt"
    next: done
  jump:
    command: "printf jumped > jumped.txt"
  done:
    command: "true"
"#;
        let result = run_config_inner(
            yaml,
            "",
            None,
            repo.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
        .unwrap_or_else(|error| panic!("{error:?}"));
        let head_after = current_git_head(Some(repo.path()))
            .unwrap_or_else(|| panic!("failed command should still commit"));
        assert_ne!(head_after, head_before, "the command must change HEAD");

        assert_eq!(result.failed, 1, "the commit step should remain failed");
        assert!(repo.path().join("continued.txt").exists());
        assert!(!repo.path().join("jumped.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_no_file_changes_snapshot_per_attempt() {
        // Given: a step with if.no-file-changes: retry
        // First attempt: no tracked changes -> retry (nfc snapshot taken fresh, fires retry)
        // Second attempt: tracked file created -> proceed
        // This verifies that snapshot is taken fresh each attempt (not reused from first visit).
        // Counter is stored OUTSIDE the tracked dir so it doesn't cause spurious change detection.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let counter_dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}")); // not tracked
        let output_file = dir.path().join("output.txt");
        let counter_file = counter_dir.path().join("count.txt");
        std::fs::write(&counter_file, "0").unwrap_or_else(|e| panic!("{e:?}"));
        // Step creates output.txt only on second call (N >= 1).
        // Attempt 1: N=0 -> no output.txt, counter changes (untracked) -> nfc retry fires.
        // Attempt 2: N=1 -> output.txt created (tracked) -> nfc doesn't fire -> proceed to done.
        let yaml = format!(
            r#"
command: [sh, -c]
steps:
  implement:
    command: >-
      N=$(cat {counter}) &&
      echo $((N+1)) > {counter} &&
      if [ $N -ge 1 ]; then touch {output}; fi
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#,
            counter = counter_file.display(),
            output = output_file.display()
        );
        // When: executed with sufficient retries
        let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow proceeds after retry (snapshot was per-attempt, not global)
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let r = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.run, 3, "implement (*2 attempts) + done = 3 executions");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_file_changed_and_no_file_changes_retry_combo_unchanged() {
        // Given: a step with BOTH if.file-changed (jump) and if.no-file-changes: retry,
        // where the first attempt does NOT change any tracked files -> no-file-changes: retry fires.
        // Counter is stored OUTSIDE the tracked dir so it doesn't cause spurious change detection.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let counter_dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}")); // not tracked
        let output_file = dir.path().join("output.txt");
        let counter_file = counter_dir.path().join("count.txt");
        std::fs::write(&counter_file, "0").unwrap_or_else(|e| panic!("{e:?}"));
        // Attempt 1: N=0 -> counter increments (untracked), no output.txt -> nfc retry fires.
        // Attempt 2: N=1 -> counter increments (untracked), output.txt created (tracked) -> proceed.
        // (file-changed snapshot is suppressed when no-file-changes is set; step exits to done.)
        let yaml = format!(
            r#"
command: [sh, -c]
steps:
  implement:
    command: >-
      N=$(cat {counter}) &&
      echo $((N+1)) > {counter} &&
      if [ $N -ge 1 ]; then touch {output}; fi
    if:
      file-changed: implement
      no-file-changes: retry
  done:
    command: "echo done"
"#,
            counter = counter_file.display(),
            output = output_file.display()
        );
        // When: executed (nfc retry fires on first attempt, then files change, then done)
        let result = run_config_with_tracker(&yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow succeeds
        assert!(
            result.is_ok(),
            "expected Ok after retry on unchanged: {result:?}"
        );
        assert_eq!(
            result.unwrap_or_else(|e| panic!("{e:?}")).run,
            3,
            "implement (*2 attempts) + done = 3 executions"
        );
    }

    // -- regression: prompt/command step relative-path and nfc ----------------

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_no_file_changes_retry_not_triggered_for_prompt_step_relative_path() {
        // Given: a prompt step whose LLM subprocess creates a file via a relative path.
        // The subprocess must run with cwd = tracker_root so the file lands inside the
        // tracked directory; without working_dir the file lands in the test-runner cwd
        // and no-file-changes: retry fires.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        // sh -c "touch output.txt && cat":
        //   - creates output.txt in the subprocess cwd (= tracker_root after fix)
        //   - echoes the prompt text via cat so run_prompt receives a non-empty output
        let yaml = r#"
command: [sh, -c, "touch output.txt && cat"]
steps:
  implement:
    prompt: "work"
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#;
        // When: executed with tracker_root = dir
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow completes without retry (file created in tracker_root -> nfc does not fire)
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let r = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.run, 2, "implement + done = 2 executions (no nfc retry)");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_if_no_file_changes_retry_not_triggered_for_command_step_relative_path() {
        // Given: a command step that creates a file via a relative path.
        // The subprocess must run with cwd = tracker_root so the file lands inside the
        // tracked directory; without working_dir the file lands in the test-runner cwd
        // and no-file-changes: retry fires.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  implement:
    command: "touch output.txt"
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#;
        // When: executed with tracker_root = dir
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: workflow completes without retry (file created in tracker_root -> nfc does not fire)
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let r = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(r.run, 2, "implement + done = 2 executions (no nfc retry)");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mixed_command_candidate_no_file_changes_marker_disables_failure() {
        // Given: a mixed candidate chain whose selected command emits the plain-text
        // intentional-no-change marker and writes no files.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
sdk: jcode
model:
  - model: fixture/command
    command: [sh, -c, 'printf "%s\n" "NO_CHANGES_INTENTIONAL: command backend intentional no-change"']
  - {model: fixture/sdk, sdk: jcode}
steps:
  implement:
    prompt: "work"
    if:
      no-file-changes: failed
  done:
    command: "echo done"
"#;
        // When: executed without changing the workspace
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the command candidate is not rejected and the marker suppresses the failure
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.run, 2, "implement + done = 2 executions");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mixed_command_candidate_no_file_changes_without_declaration_fails() {
        // Given: a mixed candidate chain whose selected command writes no files and
        // does not declare that the no-change result was intentional.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
sdk: jcode
model:
  - model: fixture/command
    command: [sh, -c, 'printf "%s\n" "done without changes"']
  - {model: fixture/sdk, sdk: jcode}
steps:
  implement:
    prompt: "work"
    if:
      no-file-changes: failed
"#;
        // When: executed
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the engine's workspace snapshot, not an SDK tool, detects the missing change
        let Err(error) = result else {
            panic!("expected StepMadeNoFileChanges")
        };
        assert!(
            matches!(error, CruiseError::StepMadeNoFileChanges(_)),
            "expected StepMadeNoFileChanges, got: {error:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn mixed_command_candidate_file_changes_proceed() {
        // Given: a mixed candidate chain whose selected command changes the workspace.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
sdk: jcode
model:
  - model: fixture/command
    command: [sh, -c, 'touch mixed-output.txt; printf "%s\n" "changed"']
  - {model: fixture/sdk, sdk: jcode}
steps:
  implement:
    prompt: "work"
    if:
      no-file-changes: failed
  done:
    command: "echo done"
"#;
        // When: executed
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the file change satisfies the condition and the workflow proceeds
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.run, 2, "implement + done = 2 executions");
        assert!(dir.path().join("mixed-output.txt").is_file());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn strict_mixed_candidate_stops_before_launch_without_bubblewrap() {
        // Given: a required mixed chain on a host where Bubblewrap cannot exist.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
sdk: jcode
model:
  - model: fixture/command
    command: [sh, -c, 'touch strict-must-not-run']
  - {model: fixture/sdk, sdk: jcode}
steps:
  implement:
    prompt: "work"
    require_bubblewrap: true
"#;
        // When: the required step is reached
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: neither the command nor an unconfined SDK starts.
        let Err(error) = result else {
            panic!("expected strict isolation to stop the step")
        };
        assert!(
            matches!(error, CruiseError::InvalidStepConfig(_)),
            "expected InvalidStepConfig, got: {error:?}"
        );
        assert!(
            error.to_string().contains("isolation unavailable on host"),
            "{error}"
        );
        assert!(!dir.path().join("strict-must-not-run").exists());
    }

    // -- NO_CHANGES_INTENTIONAL marker: engine integration ---------------------

    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_changes_marker_at_line_start_disables_retry() {
        // Given: a prompt step with if.no-file-changes: retry whose output
        // declares an intentional no-change via the marker anchored at the start
        // of a line. `command: [cat]` echoes the resolved prompt text back as the
        // "LLM" output, so the prompt text below stands in for a model response.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [cat]
steps:
  implement:
    prompt: "NO_CHANGES_INTENTIONAL: plan says not to add tests here"
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#;
        // When: executed in a dir where no files are ever written
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the retry is suppressed and the workflow proceeds to `done`
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let r = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            r.run, 2,
            "implement (1 attempt, no retry) + done = 2 executions"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_marker_still_retries_and_hits_loop_protection() {
        // Given: the same if.no-file-changes: retry config, but the output has no
        // marker at all (regression check: retry-until-loop-protection must be
        // unchanged for the common no-declaration case). Uses an isolated
        // TempDir (via run_config_with_log) rather than the repo cwd as the
        // tracker root -- unlike a "files changed" assertion, this test needs
        // "no files ever change" to hold for several retries in a row, which a
        // shared cwd cannot guarantee under `cargo test --workspace` (other
        // test binaries may write into the repo concurrently).
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [cat]
steps:
  implement:
    prompt: "done, nothing to change"
    if:
      no-file-changes: retry
"#;
        let captured: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
        // When: executed with max_retries=3 (loop protection kicks in)
        let result =
            run_config_with_log(yaml, "", None, dir.path().to_path_buf(), 3, &[], &captured).await;
        // Then: workflow fails with LoopProtection, exactly as without marker support
        assert!(result.is_err(), "expected Err but got Ok");
        let err = result.map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(
            matches!(err, CruiseError::LoopProtection { .. }),
            "expected LoopProtection, got: {err:?}"
        );
        let lines = captured.into_inner().unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            !lines
                .iter()
                .any(|(_, line)| line.contains("intentional no-changes declared")),
            "no declaration should have been logged without a marker, got: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_changes_marker_mid_line_is_not_detected() {
        // Given: the marker text appears in the output, but not anchored to the
        // start of a line (e.g. mentioned in passing rather than declared) --
        // this must NOT suppress the retry (false-positive protection). Uses an
        // isolated TempDir tracker root for the same reason as the sibling
        // no-marker regression test above.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [cat]
steps:
  implement:
    prompt: "Note: NO_CHANGES_INTENTIONAL: this should not count"
    if:
      no-file-changes: retry
"#;
        let captured: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
        let result =
            run_config_with_log(yaml, "", None, dir.path().to_path_buf(), 3, &[], &captured).await;
        assert!(result.is_err(), "expected Err but got Ok");
        let err = result.map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(
            matches!(err, CruiseError::LoopProtection { .. }),
            "mid-line marker must not be detected; expected LoopProtection, got: {err:?}"
        );
        let lines = captured.into_inner().unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            !lines
                .iter()
                .any(|(_, line)| line.contains("intentional no-changes declared")),
            "a mid-line marker must not be logged as a declaration, got: {lines:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_changes_marker_disables_fail() {
        // Given: if.no-file-changes: failed, with the marker declared
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [cat]
steps:
  implement:
    prompt: "NO_CHANGES_INTENTIONAL: nothing to change per the plan"
    if:
      no-file-changes: failed
"#;
        // When: executed
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the workflow does NOT abort, even though `failed` is set
        assert!(
            result.is_ok(),
            "declared intentional no-changes must suppress if.no-file-changes: failed, \
             got: {result:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_changes_marker_logs_declared_reason() {
        // Given: a marker declaration carrying a specific, greppable reason string
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [cat]
steps:
  implement:
    prompt: "NO_CHANGES_INTENTIONAL: covered by existing integration tests"
    if:
      no-file-changes: retry
  done:
    command: "echo done"
"#;
        let captured: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());
        // When: executed with on_step_log capturing engine progress lines
        let result =
            run_config_with_log(yaml, "", None, dir.path().to_path_buf(), 10, &[], &captured).await;
        // Then: the reason is present in a logged "info" line
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let lines = captured.into_inner().unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            lines.iter().any(|(stream, line)| stream == "info"
                && line.contains("covered by existing integration tests")),
            "expected the declared reason to appear in an info log line, got: {lines:?}"
        );
    }

    // -- detect_no_changes_marker (pure) ----------------------------------------

    #[test]
    fn detect_no_changes_marker_extracts_reason_at_line_start() {
        let out = detect_no_changes_marker(
            "Implemented the change.\nNO_CHANGES_INTENTIONAL: plan says skip tests\nDone.",
        );
        assert_eq!(out.as_deref(), Some("plan says skip tests"));
    }

    #[test]
    fn detect_no_changes_marker_allows_leading_whitespace() {
        let out = detect_no_changes_marker("  NO_CHANGES_INTENTIONAL: indented reason");
        assert_eq!(out.as_deref(), Some("indented reason"));
    }

    #[test]
    fn detect_no_changes_marker_ignores_mid_line_occurrence() {
        let out = detect_no_changes_marker("Note: NO_CHANGES_INTENTIONAL: not a declaration");
        assert_eq!(out, None);
    }

    #[test]
    fn detect_no_changes_marker_returns_none_without_marker() {
        assert_eq!(detect_no_changes_marker("nothing to see here"), None);
    }

    #[test]
    fn detect_no_changes_marker_trims_reason_whitespace() {
        let out = detect_no_changes_marker("NO_CHANGES_INTENTIONAL:    padded reason   ");
        assert_eq!(out.as_deref(), Some("padded reason"));
    }

    #[test]
    fn detect_no_changes_marker_returns_first_match_when_multiple() {
        let out = detect_no_changes_marker(
            "NO_CHANGES_INTENTIONAL: first reason\nNO_CHANGES_INTENTIONAL: second reason",
        );
        assert_eq!(out.as_deref(), Some("first reason"));
    }

    #[test]
    fn detect_no_changes_marker_handles_empty_reason() {
        let out = detect_no_changes_marker("NO_CHANGES_INTENTIONAL:");
        assert_eq!(out.as_deref(), Some(""));
    }

    // -- resolve_declared_no_changes (pure) --------------------------------------

    #[test]
    fn resolve_declared_no_changes_prefers_tool_reason() {
        let out = resolve_declared_no_changes(
            Some("tool reason".to_string()),
            Some("NO_CHANGES_INTENTIONAL: marker reason"),
        );
        assert_eq!(out.as_deref(), Some("tool reason"));
    }

    #[test]
    fn resolve_declared_no_changes_falls_back_to_marker() {
        let out = resolve_declared_no_changes(None, Some("NO_CHANGES_INTENTIONAL: marker reason"));
        assert_eq!(out.as_deref(), Some("marker reason"));
    }

    #[test]
    fn resolve_declared_no_changes_none_when_neither_present() {
        assert_eq!(resolve_declared_no_changes(None, None), None);
        assert_eq!(
            resolve_declared_no_changes(None, Some("no marker here")),
            None
        );
    }

    // -- format_duration -------------------------------------------------------

    #[test]
    fn test_format_duration_zero() {
        assert_eq!(format_duration(std::time::Duration::from_secs(0)), "0.0s");
    }

    #[test]
    fn test_format_duration_sub_minute() {
        assert_eq!(format_duration(std::time::Duration::from_secs(45)), "45.0s");
    }

    #[test]
    fn test_format_duration_exactly_one_minute() {
        assert_eq!(
            format_duration(std::time::Duration::from_mins(1)),
            "1m 0.0s"
        );
    }

    #[test]
    fn test_format_duration_over_one_minute() {
        assert_eq!(
            format_duration(std::time::Duration::from_secs(90)),
            "1m 30.0s"
        );
    }

    #[test]
    fn test_format_duration_multiple_minutes() {
        assert_eq!(
            format_duration(std::time::Duration::from_secs(125)),
            "2m 5.0s"
        );
    }

    #[test]
    fn test_format_duration_fractional_seconds() {
        assert_eq!(
            format_duration(std::time::Duration::from_millis(5500)),
            "5.5s"
        );
    }

    #[tokio::test]
    async fn test_next_pointing_to_nonexistent_step() {
        // Given: a step whose `next` points to a step that doesn't exist
        let yaml = r"
command: [echo]
steps:
  step1:
    command: echo hello
    next: nonexistent
";
        // When: the workflow runs
        let result = run_config(yaml, "test", None).await;
        // Then: StepNotFound error is returned
        assert!(result.is_err(), "expected an error but got Ok");
        let err = result.map_or_else(|e| e, |v| panic!("expected Err, got Ok({v:?})"));
        assert!(
            matches!(err, CruiseError::StepNotFound(ref s) if s == "nonexistent"),
            "expected StepNotFound(\"nonexistent\"), got: {err:?}"
        );
    }

    // --- config_reloader tests ---

    #[tokio::test]
    async fn test_execute_steps_config_reloader_not_triggered_when_no_change() {
        // Given: reloader returns None (no change)
        let yaml = "command: [echo]\nsteps:\n  s1:\n    command: echo hi\n";
        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_clone = call_count.clone();
        let reloader = move || -> Result<Option<ReloadedWorkflow>> {
            count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(None) // no change
        };
        // When: running with reloader that always returns None
        let result = run_config_inner(
            yaml,
            "",
            None,
            std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")),
            10,
            0,
            Some(&reloader),
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        // Then: completes successfully and reloader has been called
        assert!(result.is_ok());
        assert!(
            call_count.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "reloader should have been called at least once"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_config_reloader_returns_last_accepted_workflow() {
        let original_yaml = "create_pr: false\ncommand: [echo]\nsteps:\n  step1:\n    command: echo original\n    next: step2\n  step2:\n    command: echo original extra\n";
        let accepted_yaml = r"
create_pr: true
command: [echo]
retry:
  model_fallback: false
steps:
  step1:
    command: echo updated
    next: step2
  step2:
    command: echo extra
after-pr:
  accepted:
    command: echo accepted
";
        let ignored_yaml =
            "create_pr: false\ncommand: [echo]\nsteps:\n  unrelated:\n    command: echo ignored\n";
        let accepted_config = make_config(accepted_yaml);
        let accepted_retry_policy = crate::retry::policy_for_config(accepted_config.retry.clone());
        let accepted_compiled =
            crate::workflow::compile(accepted_config).unwrap_or_else(|e| panic!("{e:?}"));
        let ignored_compiled =
            crate::workflow::compile(make_config(ignored_yaml)).unwrap_or_else(|e| panic!("{e:?}"));
        let reloads =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::from([
                ReloadedWorkflow {
                    compiled: accepted_compiled,
                    retry_policy: accepted_retry_policy,
                },
                ReloadedWorkflow {
                    compiled: ignored_compiled,
                    retry_policy: None,
                },
            ])));
        let reloader = {
            let reloads = reloads.clone();
            move || -> Result<Option<ReloadedWorkflow>> {
                Ok(reloads
                    .lock()
                    .unwrap_or_else(|e| panic!("{e:?}"))
                    .pop_front())
            }
        };
        let result = run_config_inner(
            original_yaml,
            "",
            None,
            std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")),
            10,
            0,
            Some(&reloader),
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await
        .unwrap_or_else(|e| panic!("expected Ok, got: {e:?}"));
        assert_eq!(result.run, 2);
        let effective = result
            .reloaded_workflow
            .unwrap_or_else(|| panic!("accepted reload must be returned"));
        assert!(
            effective.compiled.create_pr,
            "accepted reload must take precedence over a later ignored reload"
        );
        assert!(effective.compiled.after_pr.contains_key("accepted"));
        assert!(effective.retry_policy.is_some());
    }

    #[tokio::test]
    async fn test_execute_steps_config_reloader_keeps_old_config_when_step_missing() {
        // Given: the currently executing step does not exist in the new config
        let original_yaml = "command: [echo]\nsteps:\n  step1:\n    command: echo original\n";
        // the new config does not contain step1
        let new_yaml = "command: [echo]\nsteps:\n  completely_different:\n    command: echo new\n";
        let new_config = make_config(new_yaml);
        let new_compiled = crate::workflow::compile(new_config).unwrap_or_else(|e| panic!("{e:?}"));
        let new = std::sync::Arc::new(std::sync::Mutex::new(Some(new_compiled)));
        let reloader = {
            let new = new.clone();
            move || -> Result<Option<ReloadedWorkflow>> {
                Ok(new
                    .lock()
                    .unwrap_or_else(|e| panic!("{e:?}"))
                    .take()
                    .map(|compiled| ReloadedWorkflow {
                        compiled,
                        retry_policy: None,
                    }))
            }
        };
        // When: reloader returns a config that does not contain the current step
        let result = run_config_inner(
            original_yaml,
            "",
            None,
            std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")),
            10,
            0,
            Some(&reloader),
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        // Then: retains the old config and completes successfully (step1 is executed)
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.run, 1, "step1 should have run with old config");
        assert!(
            result.reloaded_workflow.is_none(),
            "a reload removing the current step must be ignored"
        );
    }

    // -- Helpers for cancel/option tests ---------------------------------------

    // Run a workflow with an explicit cancel token and option handler.
    async fn run_with_options(
        yaml: &str,
        start: &str,
        cancel_token: Option<&CancellationToken>,
        handler: &dyn OptionHandler,
    ) -> Result<ExecutionResult> {
        run_config_inner(
            yaml,
            "",
            Some(start),
            std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")),
            10,
            0,
            None,
            cancel_token,
            handler,
            &[],
        )
        .await
    }

    // -- CancellationToken integration tests -----------------------------------

    #[tokio::test]
    async fn test_execute_steps_none_cancel_token_runs_all_steps() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo hello"
  step2:
    command: "echo world"
"#;
        let result = run_with_options(yaml, "step1", None, &NoOpOptionHandler).await;
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.run, 2, "both steps should run with no cancel token");
    }

    #[tokio::test]
    async fn test_execute_steps_active_cancel_token_runs_normally() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo hello"
  step2:
    command: "echo world"
"#;
        let token = CancellationToken::new(); // not cancelled
        let result = run_with_options(yaml, "step1", Some(&token), &NoOpOptionHandler).await;
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            result.run, 2,
            "both steps should run with uncancelled token"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_pre_cancelled_token_skips_all_steps() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "touch step1-ran"
  step2:
    command: "touch step2-ran"
"#;
        let tmp = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let token = CancellationToken::new();
        token.cancel();
        let result = run_config_inner(
            yaml,
            "",
            Some("step1"),
            tmp.path().to_path_buf(),
            10,
            0,
            None,
            Some(&token),
            &NoOpOptionHandler,
            &[],
        )
        .await;
        assert!(
            matches!(&result, Err(CruiseError::Interrupted)),
            "pre-cancelled execution must return Interrupted: {result:?}"
        );
        assert!(!tmp.path().join("step1-ran").exists());
        assert!(!tmp.path().join("step2-ran").exists());
    }

    #[tokio::test]
    async fn test_execute_steps_with_dag_cancel_between_steps_stops_at_boundary() {
        // Given: a three-step workflow where the token is cancelled during on_node_start of step2
        // (i.e. after step1 runs, before step2 executes)
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo first"
  step2:
    command: "echo second"
  step3:
    command: "echo third"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));
        let token = CancellationToken::new();
        let token_clone = token.clone();
        // on_node_start is called before the cancel check: cancel on the 2nd call (step2)
        let call_count = std::sync::atomic::AtomicUsize::new(0);
        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries: 10,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: Some(&token),
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };
        // When: execute_steps_with_dag runs; step2's on_node_start triggers cancellation
        let result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|_cp, _dag| {
                if call_count.load(std::sync::atomic::Ordering::Relaxed) >= 1 {
                    // step2 (second call): cancel so the token check fires after on_node_start
                    token_clone.cancel();
                }
                call_count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            },
        )
        .await;
        assert!(
            matches!(&result, Err(CruiseError::Interrupted)),
            "cancellation at the step boundary must interrupt the workflow: {result:?}"
        );
        let step1_id = dag
            .first_node_for_step("step1")
            .unwrap_or_else(|| panic!("step1 not found in dag"));
        let step2_id = dag
            .first_node_for_step("step2")
            .unwrap_or_else(|| panic!("step2 not found in dag"));
        let step3_id = dag
            .first_node_for_step("step3")
            .unwrap_or_else(|| panic!("step3 not found in dag"));
        assert!(
            dag.nodes[step1_id].runtime.visited_at.is_some(),
            "step1 should finish before cancellation"
        );
        assert!(
            dag.nodes[step2_id].runtime.visited_at.is_none(),
            "step2 must not execute after cancellation"
        );
        assert!(
            dag.nodes[step3_id].runtime.visited_at.is_none(),
            "step3 must not be reached after cancellation"
        );
    }

    // -- OptionHandler integration tests ---------------------------------------

    #[tokio::test]
    async fn test_execute_steps_option_handler_not_called_for_command_steps() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo hello"
  step2:
    command: "echo world"
"#;
        let handler = crate::option_handler::FirstChoiceOptionHandler::new();
        let result = run_with_options(yaml, "step1", None, &handler).await;
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        assert_eq!(
            handler.call_count(),
            0,
            "option handler should not be called for command steps"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_option_step_calls_handler() {
        let yaml = r#"
command: [echo]
steps:
  choose:
    option:
      - selector: "Continue"
        next: done
      - selector: "Cancel"
  done:
    command: "echo done"
"#;
        let handler = crate::option_handler::FirstChoiceOptionHandler::new();
        let result = run_with_options(yaml, "choose", None, &handler).await;
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        assert_eq!(
            handler.call_count(),
            1,
            "option handler should be called exactly once for the option step"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_option_step_handler_next_step_followed() {
        let yaml = r#"
command: [echo]
steps:
  choose:
    option:
      - selector: "Skip to final"
        next: final
      - selector: "Go middle"
        next: middle
  middle:
    command: "exit 1"
  final:
    command: "echo reached_final"
"#;
        let handler = crate::option_handler::FirstChoiceOptionHandler::new();
        let result = run_with_options(yaml, "choose", None, &handler).await;
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(
            result.run, 2,
            "choose (option) + final should run; middle should be skipped via next=final"
        );
    }

    #[tokio::test]
    async fn test_execution_result_run_counter_counts_all_executed_steps() {
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo a"
  step2:
    command: "echo b"
  step3:
    command: "echo c"
"#;
        let result = run_config(yaml, "", None).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.run, 3, "all three steps should be counted as run");
        assert_eq!(result.skipped, 0, "no steps should be skipped");
    }

    #[tokio::test]
    async fn test_execution_result_skipped_counter_group_max_retries_zero() {
        let yaml = r#"
command: [echo]
groups:
  my_group:
    max_retries: 0
    steps:
      substep1:
        command: "exit 1"
      substep2:
        command: "exit 1"
steps:
  before:
    command: "echo before"
  group_call:
    group: my_group
  after:
    command: "echo after"
"#;
        let result = run_config(yaml, "", None).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(
            result.skipped, 2,
            "both group steps should be counted as skipped"
        );
        assert_eq!(
            result.run, 2,
            "before and after steps should be counted as run"
        );
    }

    // --- user-selected skipped_steps tests ---

    #[tokio::test]
    async fn test_user_skipped_step_increments_skipped_counter() {
        // Given: a workflow with 3 command steps where step2 would fail if executed
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo step1"
  step2:
    command: "exit 1"
  step3:
    command: "echo step3"
"#;
        // When: step2 is in user-selected skipped_steps
        let result = run_config_with_skipped(yaml, "", None, &["step2"]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: step2 is counted as skipped, step1 and step3 run
        assert_eq!(result.skipped, 1, "one step should be counted as skipped");
        assert_eq!(result.run, 2, "two steps should be counted as run");
    }

    #[tokio::test]
    async fn test_user_skipped_step_is_not_executed() {
        // Given: a workflow where a step would fail if executed
        let yaml = r#"
command: [echo]
steps:
  before:
    command: "echo before"
  should_not_run:
    command: "exit 1"
  after:
    command: "echo after"
"#;
        // When: the failing step is in user-selected skipped_steps
        let result = run_config_with_skipped(yaml, "", None, &["should_not_run"]).await;

        // Then: the workflow succeeds because the failing step was not executed
        assert!(
            result.is_ok(),
            "workflow should succeed when failing step is user-skipped: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_user_skipped_after_pr_step_is_not_executed() {
        // Given: a workflow with an after-pr step that would fail if executed
        let yaml = r#"
command: [echo]
steps:
  build:
    command: "echo build"
after-pr:
  notify:
    command: "exit 1"
"#;
        // When: the after-pr failing step is in user-selected skipped_steps
        let result = run_after_pr_config_with_skipped(yaml, "", &["notify"]).await;

        // Then: the after-pr phase succeeds because the failing step was skipped
        assert!(
            result.is_ok(),
            "after-pr phase should succeed when step is user-skipped: {result:?}"
        );
        let result = result.unwrap_or_else(|e| panic!("after-pr failed: {e:?}"));
        assert_eq!(
            result.skipped, 1,
            "one after-pr step should be counted as skipped"
        );
        assert_eq!(result.run, 0, "no after-pr steps should run");
    }

    #[tokio::test]
    async fn test_user_skip_nonexistent_step_name_is_silently_ignored() {
        // Given: a workflow with 2 steps
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo step1"
  step2:
    command: "echo step2"
"#;
        // When: a step name that does not exist is in skipped_steps
        let result = run_config_with_skipped(yaml, "", None, &["does_not_exist"]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: all steps run normally, skipped counter remains 0
        assert_eq!(result.run, 2, "all steps should run");
        assert_eq!(
            result.skipped, 0,
            "nonexistent step name should not affect skip count"
        );
    }

    #[tokio::test]
    async fn test_yaml_skip_and_user_skip_are_both_respected() {
        // Given: a workflow with one YAML-based skip and one user-selected skip
        let yaml = r#"
command: [echo]
steps:
  yaml_skipped:
    command: "exit 1"
    skip: true
  user_skipped:
    command: "exit 1"
  step3:
    command: "echo done"
"#;
        // When: user_skipped is also in skipped_steps (yaml_skipped is handled by YAML)
        let result = run_config_with_skipped(yaml, "", None, &["user_skipped"]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: both mechanisms each skip one step; step3 runs
        assert_eq!(result.skipped, 2, "both steps should be skipped");
        assert_eq!(result.run, 1, "only step3 should run");
    }

    #[tokio::test]
    async fn test_user_skip_empty_list_runs_all_steps() {
        // Given: a workflow with 2 steps
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo step1"
  step2:
    command: "echo step2"
"#;
        // When: skipped_steps is empty (no user selection)
        let result = run_config_with_skipped(yaml, "", None, &[]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: all steps run, nothing is skipped
        assert_eq!(
            result.run, 2,
            "all steps should run when skipped_steps is empty"
        );
        assert_eq!(result.skipped, 0, "no steps should be skipped");
    }

    #[tokio::test]
    async fn test_user_skip_multiple_steps_all_skipped() {
        // Given: a workflow with 4 steps
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo step1"
  step2:
    command: "exit 1"
  step3:
    command: "exit 1"
  step4:
    command: "echo step4"
"#;
        // When: step2 and step3 are both in user-selected skipped_steps
        let result = run_config_with_skipped(yaml, "", None, &["step2", "step3"]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: step2 and step3 are skipped, step1 and step4 run
        assert_eq!(result.skipped, 2, "two steps should be skipped");
        assert_eq!(result.run, 2, "two steps should run");
    }

    // --- user-selected skipped_steps for grouped steps ---

    #[tokio::test]
    async fn test_user_skipped_grouped_step_is_not_executed() {
        // Given: a workflow with a group call where one substep would fail if executed
        let yaml = r#"
command: [echo]
groups:
  review:
    steps:
      simplify:
        command: "exit 1"
      coderabbit:
        command: "echo coderabbit"
steps:
  before:
    command: "echo before"
  review-pass:
    group: review
  after:
    command: "echo after"
"#;
        // When: the failing substep is in user-selected skipped_steps (expanded ID)
        let result = run_config_with_skipped(yaml, "", None, &["review-pass/simplify"]).await;

        // Then: the workflow succeeds because the failing substep was not executed
        assert!(
            result.is_ok(),
            "workflow should succeed when grouped substep is user-skipped: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_user_skipped_grouped_step_increments_skipped_counter() {
        // Given: a workflow with a group call
        let yaml = r#"
command: [echo]
groups:
  review:
    steps:
      simplify:
        command: "echo simplify"
      coderabbit:
        command: "echo coderabbit"
steps:
  before:
    command: "echo before"
  review-pass:
    group: review
  after:
    command: "echo after"
"#;
        // When: one grouped substep is in user-selected skipped_steps
        let result = run_config_with_skipped(yaml, "", None, &["review-pass/simplify"]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: the grouped substep is counted as skipped
        assert_eq!(
            result.skipped, 1,
            "one grouped step should be counted as skipped"
        );
        assert_eq!(
            result.run, 3,
            "before, other group step, and after should run"
        );
    }

    #[tokio::test]
    async fn test_user_skipped_multiple_grouped_steps() {
        // Given: a workflow with a group call
        let yaml = r#"
command: [echo]
groups:
  review:
    steps:
      simplify:
        command: "exit 1"
      coderabbit:
        command: "exit 1"
steps:
  before:
    command: "echo before"
  review-pass:
    group: review
  after:
    command: "echo after"
"#;
        // When: both substeps are in user-selected skipped_steps
        let result = run_config_with_skipped(
            yaml,
            "",
            None,
            &["review-pass/simplify", "review-pass/coderabbit"],
        )
        .await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: both grouped substeps are skipped, before and after run
        assert_eq!(result.skipped, 2, "both grouped steps should be skipped");
        assert_eq!(result.run, 2, "before and after should run");
    }

    #[tokio::test]
    async fn test_user_skipped_grouped_step_with_non_group_step() {
        // Given: a workflow with both regular and grouped steps
        let yaml = r#"
command: [echo]
groups:
  review:
    steps:
      simplify:
        command: "exit 1"
steps:
  step1:
    command: "echo step1"
  review-call:
    group: review
  step2:
    command: "exit 1"
"#;
        // When: both a regular step and a grouped substep are in skipped_steps
        let result =
            run_config_with_skipped(yaml, "", None, &["step2", "review-call/simplify"]).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));

        // Then: both are skipped, step1 runs
        assert_eq!(result.skipped, 2, "two steps should be skipped");
        assert_eq!(result.run, 1, "one step should run");
    }

    // --- snapshot regression tests for group-level if.file-changed with skipped first step ---

    #[cfg(unix)]
    #[tokio::test]
    async fn test_group_first_step_skipped_snapshot_still_taken() {
        // Regression test: when the first substep of a group is user-skipped,
        // the group-level if.file-changed should still work because the group
        // snapshot needs to be taken even when the first step is skipped.
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let marker_file = dir.path().join("changed.txt");
        let yaml = format!(
            r#"
command: [echo]
groups:
  review:
    max_retries: 1
    if:
      file-changed: bootstrap
    steps:
      first:
        command: "echo first"
      second:
        command: "touch {}"
steps:
  bootstrap:
    command: "echo bootstrap"
  review-pass:
    group: review
  done:
    command: "echo done"
"#,
            marker_file.display()
        );
        // When: first substep is skipped but second substep modifies a file
        // and group-level if.file-changed jumps back to an earlier step
        let skipped: Vec<String> = vec!["review-pass/first".to_string()];
        let result = run_config_inner(
            &yaml,
            "",
            None,
            dir.path().to_path_buf(),
            10,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &skipped,
        )
        .await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        // Then: the group-level if.file-changed should trigger, causing bootstrap
        // to run a second time before the group's retry budget skips the group.
        assert_eq!(
            result.run, 4,
            "expected bootstrap -> second -> bootstrap -> done"
        );
        assert_eq!(
            result.skipped, 3,
            "expected the initial skipped first step plus one skipped group retry"
        );
    }

    // --- timeout and if.fail integration tests ---

    #[cfg(unix)]
    #[tokio::test]
    async fn test_step_timeout_marks_step_failed() {
        let yaml = r#"
command: [echo]
steps:
  slow_step:
    command: "sleep 10"
    timeout: "1"
  next_step:
    command: "echo continued"
"#;
        let result = run_config_with_retries(yaml, "", None, 10, 0).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert!(
            result.failed >= 1,
            "expected timeout to mark step as failed"
        );
        assert!(result.run >= 2, "expected at least 2 steps to run");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_step_timeout_with_if_fail_retry() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  flaky_step:
    command: "sleep 2"
    timeout: "1"
    if:
      fail:
        retry: true
  done:
    command: "echo done"
"#;
        let result = run_config_inner(
            yaml,
            "",
            None,
            dir.path().to_path_buf(),
            3,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        let Err(err) = result else {
            panic!("expected loop protection error")
        };
        let msg = err.to_string();
        assert!(
            msg.contains("loop protection"),
            "expected loop protection after retries, got: {msg}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_step_timeout_preserves_replay_barrier_across_the_graph_deadline() {
        // A candidate-object command prompt that provably started (it wrote a
        // marker) must never be re-dispatched after the step timeout, even
        // with `if.fail.retry`: the drained replay barrier beats the timeout
        // conversion, and the engine aborts instead of looping.
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let marker = dir.path().join("marker");
        let yaml = format!(
            "model:\n  - {{model: timeout-primary, command: [/bin/sh, -c, 'printf x >> \"{marker}\"; sleep 30']}}\nsteps:\n  slow:\n    prompt: do it\n    timeout: \"1\"\n    if:\n      fail:\n        retry: true\n  done:\n    command: \"echo done\"\n",
            marker = marker.display()
        );
        let result = run_config_inner(
            &yaml,
            "",
            None,
            dir.path().to_path_buf(),
            3,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        let Err(error) = result else {
            panic!("a replay-blocked timeout must not complete the workflow")
        };
        assert!(
            error.prompt_replay_blocked(),
            "timeout conversion dropped the replay barrier: {error:?}"
        );
        assert_eq!(
            std::fs::read(&marker).unwrap_or_default().len(),
            1,
            "the started prompt was dispatched again: {error}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_step_timeout_with_if_fail_goto() {
        let yaml = r#"
command: [echo]
steps:
  timed_out:
    command: "sleep 1"
    timeout: "1"
    if:
      fail: recover
  recover:
    command: "echo recovered"
  done:
    command: "echo done"
"#;
        let result = run_config_with_retries(yaml, "", None, 10, 0).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        // recover and done should both run
        assert!(
            result.run >= 2,
            "expected recover and done to run, but only {} steps ran",
            result.run
        );
    }

    #[tokio::test]
    async fn test_step_command_failure_with_if_fail_goto() {
        let yaml = r#"
command: [echo]
steps:
  failing:
    command: "exit 1"
    if:
      fail: recover
  recover:
    command: "echo recovered"
  done:
    command: "echo done"
"#;
        let result = run_config_with_retries(yaml, "", None, 10, 0).await;
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        // recover and done should both run
        assert!(
            result.run >= 2,
            "expected recover and done to run, but only {} steps ran",
            result.run
        );
        assert_eq!(
            result.failed, 0,
            "a failure handled by if.fail: recover is not an unresolved failure"
        );
    }

    #[tokio::test]
    async fn test_step_command_failure_with_if_fail_retry_hits_loop_protection() {
        let dir = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  failing:
    command: "exit 1"
    if:
      fail:
        retry: true
  done:
    command: "echo done"
"#;
        let result = run_config_inner(
            yaml,
            "",
            None,
            dir.path().to_path_buf(),
            3,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        let Err(err) = result else {
            panic!("expected loop protection error")
        };
        let msg = err.to_string();
        assert!(
            msg.contains("loop protection"),
            "expected loop protection after retries, got: {msg}"
        );
    }

    #[tokio::test]
    async fn test_step_prompt_error_with_if_fail_does_not_abort() {
        let yaml = r#"
command: [nonexistent-command-that-will-fail]
steps:
  bad_prompt:
    prompt: "this will fail because the command does not exist"
    if:
      fail:
        retry: true
  done:
    command: "echo should not reach here because retry loops"
"#;
        let result = run_config_with_retries(yaml, "", None, 3, 0).await;
        let err_detail = format!("{result:?}");
        assert!(
            result.is_err(),
            "prompt error with if.fail should eventually fail via loop protection, got: {err_detail}"
        );
    }

    #[tokio::test]
    async fn missing_jcode_model_bypasses_if_fail_recovery_step() {
        let _process = lock_process();
        let home = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
        let mut guards = set_fake_home(home.path());
        #[cfg(unix)]
        {
            let bin = home.path().join("bin");
            guards.push(crate::test_support::install_exiting_jcode_stub(&bin));
        }
        guards.push(EnvGuard::set("JCODE_HOME", home.path().join("jcode-home")));
        guards.push(EnvGuard::remove("JCODE_MODEL"));
        guards.extend(crate::test_support::clear_config_override_envs());
        let yaml = r"
sdk: jcode
steps:
  missing-model:
    prompt: make a change
    if:
      fail: recover
  recover:
    command: echo recovery-ran
";

        let (result, started) = execute_yaml_recording_started_steps(yaml, home.path()).await;

        assert!(
            matches!(result, Err(CruiseError::MissingJcodeModel(_))),
            "missing-model error must retain its type instead of taking if.fail: {result:?}"
        );
        assert_eq!(
            started,
            ["missing-model"],
            "the recovery step must not execute"
        );
        assert!(home.path().join(".config/cruise/default.yaml").is_file());
    }

    #[tokio::test]
    async fn test_when_exists_skipped_step_with_next_proceeds() {
        // Given: an empty temp dir and a when.exists-skipped step with `next:`.
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  wait:
    command: "true"
  fix:
    command: "echo FIXING"
    when:
      exists: "*.definitely-missing"
    next: wait
  merge:
    command: "true"
"#;

        // When: `fix` is skipped because the glob has no matches.
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;

        // Then: execution falls through to `merge` instead of following `next:`.
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.run, 2, "wait and merge should run");
        assert_eq!(result.skipped, 1, "fix should be counted as skipped");
    }

    // when.exists: file present → step runs
    #[tokio::test]
    async fn test_run_when_exists_matching_file_runs_step() {
        // Given: a temp dir with a .rs file, and a step guarded by when.exists: "*.rs"
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("main.rs"), "fn main() {}")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  build:
    command: "echo ok"
    when:
      exists: "*.rs"
"#;
        // When: the workflow runs with tracker rooted at the temp dir
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the step runs because the glob matches
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(result.run, 1, "step with matching files should run");
        assert_eq!(
            result.skipped, 0,
            "step with matching files should not be skipped"
        );
    }

    // when.exists: no matching file → step skipped
    #[tokio::test]
    async fn test_run_when_exists_no_match_skips_step() {
        // Given: an empty temp dir (no .rs files), and a step guarded by when.exists: "*.rs"
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  build:
    command: "exit 1"
    when:
      exists: "*.rs"
  done:
    command: "echo done"
"#;
        // When: the workflow runs
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: build is skipped (no .rs files); done runs
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(
            result.skipped, 1,
            "step without matching files should be skipped"
        );
        assert_eq!(result.run, 1, "done step should still run");
    }

    // skip: true takes priority over when.exists
    #[tokio::test]
    async fn test_run_skip_takes_priority_over_when_exists() {
        // Given: a step with skip:true AND when.exists that would match
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(dir.path().join("main.rs"), "fn main() {}")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  skipped:
    command: "exit 1"
    skip: true
    when:
      exists: "*.rs"
  done:
    command: "echo done"
"#;
        // When: the workflow runs
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: skip:true wins even though when.exists would match → step is skipped
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(
            result.skipped, 1,
            "skip:true should skip step even when when.exists matches"
        );
        assert_eq!(result.run, 1, "done step should run");
    }

    // when.exists with glob matching files in subdirectory
    #[tokio::test]
    async fn test_run_when_exists_recursive_glob_matches_nested_file() {
        // Given: a .rs file in a subdirectory
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e:?}"));
        let subdir = dir.path().join("src");
        std::fs::create_dir(&subdir).unwrap_or_else(|e| panic!("{e:?}"));
        std::fs::write(subdir.join("lib.rs"), "pub fn foo() {}")
            .unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = r#"
command: [echo]
steps:
  build:
    command: "echo ok"
    when:
      exists: "**/*.rs"
"#;
        // When: the workflow runs with tracker rooted at the temp dir
        let result = run_config_with_tracker(yaml, "", None, dir.path().to_path_buf()).await;
        // Then: the step runs because **/*.rs matches src/lib.rs
        let result = result.unwrap_or_else(|e| panic!("workflow failed: {e:?}"));
        assert_eq!(
            result.run, 1,
            "recursive glob should match file in subdirectory"
        );
        assert_eq!(result.skipped, 0, "step should not be skipped");
    }

    // -- NodeCheckpoint -------------------------------------------------------

    #[test]
    fn test_node_checkpoint_exposes_node_id_and_step_name() {
        // Given: a node id and a step name
        let id = "n0042".to_string();

        // When: we construct a NodeCheckpoint
        let cp = NodeCheckpoint {
            node_id: &id,
            step_name: "implement",
        };

        // Then: both fields are accessible
        assert_eq!(cp.node_id, "n0042");
        assert_eq!(cp.step_name, "implement");
    }

    // -- execute_steps_with_dag -----------------------------------------------

    #[tokio::test]
    async fn test_execute_steps_with_dag_runs_all_steps_in_linear_workflow() {
        // Given: a two-step workflow and a DAG built from it
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo hello"
  step2:
    command: "echo world"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));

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
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        // When: we execute the DAG from the start node
        let result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|_cp, _dag| Ok(()),
        )
        .await;

        // Then: both steps run successfully
        assert!(result.is_ok(), "expected Ok but got: {result:?}");
        let result = result.unwrap_or_else(|e| panic!("{e:?}"));
        assert_eq!(result.run, 2, "both steps should have been executed");
        assert_eq!(result.failed, 0);
    }

    #[tokio::test]
    async fn test_execute_steps_with_dag_on_node_start_receives_node_id_and_step_name() {
        // Given: a two-step workflow
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo first"
  step2:
    command: "echo second"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));
        let mut checkpoints: Vec<(String, String)> = Vec::new();
        let checkpoints_ref = std::sync::Mutex::new(&mut checkpoints);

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
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        // When: we execute and capture each NodeCheckpoint
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|cp, graph| {
                if graph.state.completed {
                    return Ok(());
                }
                checkpoints_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push((cp.node_id.clone(), cp.step_name.to_string()));
                Ok(())
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the callback was called twice with the correct node id / step name pairs
        assert_eq!(checkpoints.len(), 2);
        assert_eq!(
            checkpoints[0].0, "step1",
            "first call must receive start node id"
        );
        assert_eq!(checkpoints[0].1, "step1");
        assert_eq!(
            checkpoints[1].0, "step2",
            "second call must receive second node id"
        );
        assert_eq!(checkpoints[1].1, "step2");
    }

    #[tokio::test]
    async fn test_execute_steps_with_dag_resumes_from_non_start_node() {
        // Given: a three-step workflow
        let yaml = r#"
command: [echo]
steps:
  step1:
    command: "echo first"
  step2:
    command: "echo second"
  step3:
    command: "echo third"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        // Find the node for step2 (second node in insertion order)
        let step2_node = dag
            .first_node_for_step("step2")
            .cloned()
            .unwrap_or_else(|| panic!("step2 not in DAG"));
        let mut vars = VariableStore::new(String::new());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));
        let mut visited: Vec<String> = Vec::new();
        let visited_ref = std::sync::Mutex::new(&mut visited);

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
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        // When: execution starts from step2's node
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &step2_node,
            &|cp, graph| {
                if graph.state.completed {
                    return Ok(());
                }
                visited_ref
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(cp.step_name.to_string());
                Ok(())
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: only step2 and step3 ran — step1 was skipped entirely
        assert_eq!(
            visited,
            vec!["step2", "step3"],
            "execution should start at step2, not step1"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_with_dag_writes_runtime_to_node_after_step() {
        // Given: a single-step workflow that echoes a known string
        let yaml = r#"
command: [sh, -c, "echo"]
steps:
  step1:
    prompt: "marker_output"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 10).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new("marker_output".to_string());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));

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
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        // When: we execute the DAG
        execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|_cp, _dag| Ok(()),
        )
        .await
        .unwrap_or_else(|e| panic!("{e:?}"));

        // Then: the start node's runtime has been populated with the step's output
        let runtime = &dag.nodes[&start].runtime;
        assert!(
            runtime.visited_at.is_some(),
            "visited_at should be set after the node executes"
        );
    }

    #[tokio::test]
    async fn test_execute_steps_with_dag_loop_retry_caps_at_max_retries() {
        // Given: a workflow where step1 always fails and retries are capped at 2
        let yaml = r#"
command: [sh, -c, "exit 1"]
steps:
  step1:
    command: "exit 1"
    if:
      fail:
        retry: true
  step2:
    command: "echo done"
"#;
        let _guard = crate::test_support::lock_process();
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut dag = crate::dag::build_dag(&compiled, 2).unwrap_or_else(|e| panic!("{e:?}"));
        let start = dag.start.clone();
        let mut vars = VariableStore::new(String::new());
        let mut tracker =
            FileTracker::with_root(std::env::current_dir().unwrap_or_else(|e| panic!("{e:?}")));

        let ctx = ExecutionContext {
            instructions: None,
            usage_session_id: None,
            compiled: &compiled,
            max_retries: 2,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: None,
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: None,
            skipped_steps: &[],
            flags: &crate::flags::NO_FLAGS,
            on_step_log: None,
        };

        // When: we execute the DAG (step1 will exhaust its retry budget)
        let result = execute_steps_with_dag(
            &ctx,
            &mut vars,
            &mut tracker,
            &mut dag,
            &start,
            &|_cp, _dag| Ok(()),
        )
        .await;

        // Then: the accepted retry traversals are preserved and the next retry
        // request is reported as loop protection rather than successful exit.
        let Err(CruiseError::LoopProtection {
            from,
            to,
            max_retries,
            edge_counts,
            ..
        }) = result
        else {
            panic!("expected LoopProtection after the retry budget was exhausted");
        };
        assert_eq!(from, "step1");
        assert_eq!(to, "step1");
        assert_eq!(max_retries, 2);
        assert!(
            edge_counts.iter().any(|(edge_from, edge_to, count)| {
                edge_from == "step1" && edge_to == "step1" && *count == 2
            }),
            "the diagnostic must report the two accepted self-edge traversals: {edge_counts:?}"
        );
    }

    #[test]
    fn test_execute_steps_with_dag_resume_uses_one_stable_step_node() {
        // Given: a workflow with a retry loop where the same compiled step is
        // visited repeatedly before a checkpoint is persisted.
        let yaml = r#"
command: [sh, -c, "exit 1"]
steps:
  step1:
    command: "exit 1"
    if:
      fail:
        retry: true
  step2:
    command: "echo done"
"#;
        let config = make_config(yaml);
        let compiled = crate::workflow::compile(config).unwrap_or_else(|e| panic!("{e:?}"));
        let mut checkpoint =
            crate::dag::build_dag(&compiled, 3).unwrap_or_else(|e| panic!("{e:?}"));
        let step1_id = checkpoint
            .first_node_for_step("step1")
            .unwrap_or_else(|| panic!("expected step1 in graph"))
            .clone();
        let step1_nodes = checkpoint
            .nodes
            .values()
            .filter(|node| node.step_name == "step1")
            .count();
        assert!(
            step1_nodes == 1,
            "revisiting step1 must not create per-iteration graph nodes"
        );

        checkpoint
            .nodes
            .get_mut(&step1_id)
            .unwrap_or_else(|| panic!("step1 node disappeared before checkpoint"))
            .runtime
            .prev_success = Some(false);
        checkpoint
            .nodes
            .get_mut(&step1_id)
            .unwrap_or_else(|| panic!("step1 node disappeared before checkpoint"))
            .runtime
            .prev_output = Some("failed attempt".to_string());

        let temp = tempfile::TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let path = temp.path().join(crate::dag::DAG_FILE_NAME);
        crate::dag::save_dag(&checkpoint, &path).unwrap_or_else(|e| panic!("{e:?}"));
        let persisted = crate::dag::load_dag(&path).unwrap_or_else(|e| panic!("{e:?}"));

        // When: the session is rebuilt with a different retry ceiling and the
        // persisted checkpoint is adopted.
        let mut resumed =
            crate::dag::build_dag(&compiled, 1_000_000).unwrap_or_else(|e| panic!("{e:?}"));
        let resumed_step1_id = resumed
            .first_node_for_step("step1")
            .unwrap_or_else(|| panic!("expected step1 in resumed graph"))
            .clone();
        assert_eq!(resumed_step1_id, step1_id);
        resumed.adopt_runtime_from(&persisted);

        // Then: the same stable node carries the saved execution context into
        // the resumed run instead of inferring it from an iteration node.
        assert_eq!(
            resumed.nodes[&resumed_step1_id].runtime.prev_success,
            Some(false)
        );
        assert_eq!(
            resumed.nodes[&resumed_step1_id]
                .runtime
                .prev_output
                .as_deref(),
            Some("failed attempt")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn read_only_prompt_step_that_writes_fails_the_run_and_full_step_does_not() {
        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let yaml = |permission: &str| {
            format!(
                "command: [sh, -c, 'cat >/dev/null; echo x > written.txt']\nsteps:\n  review:\n    prompt: review\n    permission: {permission}\n"
            )
        };
        let result = run_config_inner(
            &yaml("read-only"),
            "",
            None,
            dir.path().to_path_buf(),
            0,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        assert!(
            matches!(result, Err(CruiseError::ReadOnlyWorkspaceChanged)),
            "{result:?}"
        );

        let dir = TempDir::new().unwrap_or_else(|e| panic!("{e:?}"));
        let result = run_config_inner(
            &yaml("full"),
            "",
            None,
            dir.path().to_path_buf(),
            0,
            0,
            None,
            None,
            &NoOpOptionHandler,
            &[],
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
    }
}
