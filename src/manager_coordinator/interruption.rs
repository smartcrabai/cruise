//! The blocks for a child whose process stopped without recording a result and for a child
//! whose saved session could not be read, and the explicit Goal resume that leaves them.
//! Recovery makes a stopped child resumable and leaves any other as it is; it starts nothing.

use std::collections::HashSet;
use std::path::Path;

use super::{failed_child_reason, owner, ready_tasks};
use crate::application::{CruiseApplication, OperationClaim, OperationKind};
use crate::error::{CruiseError, Result};
use crate::manager::{self, Goal, GoalStatus, TaskAttempt};
use crate::session::{SessionPhase, SessionState};

// Earlier versions saved records that end with these texts; keep recognizing them.
const LAUNCH: &str = " has an interrupted or uncertain launch; explicit review is required";
const RESUME: &str = " has an interrupted resume dispatch; explicit review is required";
const DISPATCH: &str = " has an uncertain interrupted launch; review required";
const DISPATCH_PREFIX: &str = "Manager dispatch requires attention: ";
const UNREADABLE: &str = "Cannot recover child ";
const UNACCOUNTED: &str = "cannot account for Manager child ";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cause {
    Interrupted,
    /// The state of the child is unknown; it may be running or have finished.
    Unreadable,
}

/// The child a Goal is blocked for, if a Goal resume can leave the block, also when it was
/// paused after the block.
pub(crate) fn blocked_child(goal: &Goal) -> Option<&str> {
    block_cause(goal).map(|(child, _)| child)
}

fn block_cause(goal: &Goal) -> Option<(&str, Cause)> {
    let reason = match goal.status {
        GoalStatus::Blocked => goal.reason.as_deref()?,
        GoalStatus::Paused if goal.execution.paused_from == Some(GoalStatus::Blocked) => {
            goal.execution.paused_reason.as_deref()?
        }
        _ => return None,
    };
    if let Some(child) = unreadable_child(reason) {
        return Some((child, Cause::Unreadable));
    }
    let (child, _) = if let Some(rest) = reason.strip_prefix(DISPATCH_PREFIX) {
        rest.strip_prefix("Manager child ")?.split_once(DISPATCH)?
    } else {
        let rest = reason.strip_prefix("Child ")?;
        rest.split_once(LAUNCH)
            .or_else(|| rest.split_once(RESUME))?
    };
    Some((child, Cause::Interrupted))
}

/// Only a failed read of the session itself, wherever it happened. Earlier versions blocked
/// the Goal with the same beginnings after one such read.
fn unreadable_child(reason: &str) -> Option<&str> {
    let (child, error) = if let Some(rest) = reason.strip_prefix(UNREADABLE).or_else(|| {
        reason
            .strip_prefix(DISPATCH_PREFIX)?
            .strip_prefix(UNACCOUNTED)
    }) {
        rest.split_once(": ")?
    } else {
        let rest = reason.strip_prefix("Child ")?;
        rest.split_once(" finalization requires attention: ")
            .or_else(|| rest.split_once(" integration requires attention: "))?
    };
    [
        "session not found: ",
        "session error: failed to load session ",
        "session error: failed to parse session ",
    ]
    .iter()
    .any(|start| error.starts_with(start))
    .then_some(child)
}

/// Appended to errors of task commands that need an active Goal.
pub(super) fn hint(goal: &Goal) -> String {
    block_cause(goal).map_or_else(String::new, |(child, cause)| {
        let problem = match cause {
            Cause::Interrupted => "was interrupted",
            Cause::Unreadable => "could not be read",
        };
        format!(
            ": child {child} {problem}; run `cruise manager resume {}` first",
            goal.id
        )
    })
}

fn reattach(goal_id: &str) -> String {
    format!(
        "Nothing was relaunched. Once the session can be read again, `cruise manager resume {goal_id}` reattaches to it without starting it again"
    )
}

pub(super) fn unaccounted_error(goal_id: &str, child: &str, error: &CruiseError) -> CruiseError {
    CruiseError::Other(format!(
        "{UNACCOUNTED}{child}: {error}. {}",
        reattach(goal_id)
    ))
}

/// Block the Goal for a child whose session stayed unreadable. The caller holds `CONTROL`.
pub(super) fn block_unreadable(
    anchor: &Path,
    goal: &Goal,
    attempt: &TaskAttempt,
    error: &CruiseError,
    running: bool,
) -> Result<Option<String>> {
    let reason = format!(
        "{UNREADABLE}{}: {error}.{} {}.",
        attempt.session_id,
        if running {
            " This daemon is still running the child."
        } else {
            ""
        },
        reattach(&goal.id)
    );
    save_block(anchor, goal, attempt, reason)
}

pub(super) fn dispatch_error(goal: &Goal, attempt: &TaskAttempt) -> CruiseError {
    CruiseError::Other(format!(
        "Manager child {}{DISPATCH}; run `cruise manager resume {}`",
        attempt.session_id, goal.id
    ))
}

/// Block the Goal if `child` stopped without a result. The caller holds `CONTROL`, reconciled
/// the session and found no owner. Returns whether the Goal was blocked.
pub(super) fn block(
    anchor: &Path,
    goal: &Goal,
    attempt: &TaskAttempt,
    child: &SessionState,
    interrupted_resumes: Option<&HashSet<String>>,
) -> Result<Option<String>> {
    let resume = attempt.resume_starting
        && interrupted_resumes.is_some_and(|ids| ids.contains(&attempt.session_id))
        && !matches!(child.phase, SessionPhase::Completed);
    if !resume && !stopped_while_running(child) {
        return Ok(None);
    }
    let (goal_id, task) = (&goal.id, &attempt.task_id);
    let reason = format!(
        "Child {}{}. The process running task {task} stopped before it recorded a result. The worktree is kept and nothing was relaunched. Run `cruise manager resume {goal_id}`, then `cruise manager resume {goal_id} {task}` to continue in the same worktree.",
        attempt.session_id,
        if resume { RESUME } else { LAUNCH },
    );
    save_block(anchor, goal, attempt, reason)
}

fn save_block(
    anchor: &Path,
    goal: &Goal,
    attempt: &TaskAttempt,
    reason: String,
) -> Result<Option<String>> {
    manager::update_goal(anchor, &goal.id, |current| {
        // `goal` was read before the caller took `CONTROL`.
        let same = current
            .latest_attempt(&attempt.task_id)
            .is_some_and(|latest| latest.session_id == attempt.session_id);
        if current.status != GoalStatus::Active || !same {
            return Ok(None);
        }
        current.status = GoalStatus::Blocked;
        current.reason = Some(reason.clone());
        Ok(Some(reason))
    })
}

/// A regular stop clears the runner, so a suspended child that still names one was reconciled
/// after its process died.
fn stopped_while_running(child: &SessionState) -> bool {
    match child.phase {
        SessionPhase::Planned | SessionPhase::Running => true,
        SessionPhase::Suspended => child.runner_pid.is_some(),
        _ => false,
    }
}

/// The process that executes the child, or that cannot be ruled out.
fn possible_owner(application: &CruiseApplication, child: &SessionState) -> Result<Option<u32>> {
    let this = std::process::id();
    if application.runtime().active_operation(&child.id).is_some() {
        return Ok(Some(this));
    }
    // Without a claim, this daemon does not execute the child.
    let Some(pid) = child.runner_pid.filter(|pid| *pid != this) else {
        return Ok(None);
    };
    if crate::daemon::instance::process_has_exited(pid) {
        return Ok(None);
    }
    let mut system = sysinfo::System::new().map_err(|error| {
        CruiseError::Other(format!(
            "cannot check whether PID {pid} still runs child {}: {error}",
            child.id
        ))
    })?;
    let id = sysinfo::Pid::from_u32(pid);
    system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[id]), true);
    Ok(system
        .process(id)
        .is_some_and(|process| {
            child
                .runner_started_at
                .is_none_or(|started| started == process.start_time())
        })
        .then_some(pid))
}

fn other<T>(message: String) -> Result<T> {
    Err(CruiseError::Other(message))
}

/// Suspend every interrupted child of the Goal, the `named` one first. The returned claims
/// keep them from starting. Without `named`, any child may be running or have finished.
fn suspend_interrupted<'a>(
    application: &CruiseApplication,
    goal: &'a Goal,
    named: Option<&str>,
) -> Result<(Vec<&'a TaskAttempt>, Vec<OperationClaim>)> {
    let mut claims = Vec::new();
    let mut interrupted: Vec<&TaskAttempt> = Vec::new();
    for attempt in &goal.execution.attempts {
        let latest = goal
            .latest_attempt(&attempt.task_id)
            .is_some_and(|latest| latest.session_id == attempt.session_id);
        if !latest
            || attempt.integrated
            || goal.task_resolved(&attempt.task_id)
            || attempt.launch_started == Some(false)
        {
            continue;
        }
        let store = application.managed_session_store();
        let mut child = store.load_saved(&attempt.session_id, "resuming a Goal")?;
        if child.managed_child.as_ref() != Some(&owner(goal, attempt)) {
            return other(format!("Child {} has a different owner", child.id));
        }
        let is_named = named == Some(child.id.as_str());
        if let Some(pid) = possible_owner(application, &child)? {
            if is_named {
                return other(format!(
                    "Child {} is still running in PID {pid}; nothing was changed. Wait for it to finish or stop it, then run `cruise manager resume {}` again",
                    child.id, goal.id
                ));
            }
            continue;
        }
        // The owner may have saved its outcome between the read and the check.
        child = store.load_saved(&attempt.session_id, "resuming a Goal")?;
        let resume_interrupted =
            attempt.resume_starting && !matches!(child.phase, SessionPhase::Completed);
        if !is_named && !resume_interrupted && !stopped_while_running(&child) {
            continue;
        }
        if attempt.result_sha.is_some()
            || attempt.finalization_intent.is_some()
            || attempt.integration_intent.is_some()
        {
            return other(format!(
                "Child {} has a saved result or an unresolved effect intent; explicit review is required",
                child.id
            ));
        }
        claims.push(application.runtime().try_begin_managed(
            &child.id,
            &owner(goal, attempt),
            OperationKind::Mutate,
        )?);
        if stopped_while_running(&child) {
            child.phase = SessionPhase::Suspended;
            child.clear_runner();
            store.save(&child)?;
        }
        if is_named {
            interrupted.insert(0, attempt);
        } else {
            interrupted.push(attempt);
        }
    }
    Ok((interrupted, claims))
}

/// Make a Goal blocked for an interruption active again and its interrupted children
/// resumable, once no process executes them. After an unreadable session, the coordinator
/// continues with a child that is running or has finished. The caller holds `CONTROL`.
pub(super) fn recover(application: &CruiseApplication, cwd: &Path, goal: &Goal) -> Result<Goal> {
    let Some((child, cause)) = block_cause(goal) else {
        return other("Goal is not blocked for an interrupted or unreadable child".into());
    };
    let named = (cause == Cause::Interrupted).then_some(child);
    if named.is_none()
        && let Err(error) = application
            .managed_session_store()
            .load_saved(child, "resuming a Goal")
    {
        return other(format!(
            "Child {child} still cannot be read, so the Goal stays blocked and nothing was changed: {error}"
        ));
    }
    // As for a retry, validate the attempt identities although the Goal is blocked.
    let mut validation = goal.clone();
    validation.status = GoalStatus::Active;
    ready_tasks(&validation, 1)?;
    // The claims are held until the Goal is saved.
    let (interrupted, _claims) = suspend_interrupted(application, goal, named)?;
    // A dispatch block can name the child of another Goal, which is recovered on its own.
    let own = named.is_some_and(|named| {
        goal.execution
            .attempts
            .iter()
            .any(|a| a.session_id == named)
    });
    if own && interrupted.first().is_none_or(|a| a.session_id != child) {
        return other(format!(
            "Child {child} is no longer the current attempt of its task; explicit review is required"
        ));
    }
    let reason = interrupted.split_first().map(|(first, rest)| {
        let mut reason = failed_child_reason(
            goal,
            first,
            "its process stopped before it recorded a result, and nothing was relaunched",
        );
        reason.push_str(
            " Commands or agents that it started may still be running; check the worktree first.",
        );
        for attempt in rest {
            reason.push_str(" Also interrupted: ");
            reason.push_str(&attempt.task_id);
            reason.push('.');
        }
        reason
    });
    manager::update_goal(cwd, &goal.id, |current| {
        if current.status != goal.status
            || current.reason != goal.reason
            || current.execution.attempts.len() != goal.execution.attempts.len()
        {
            return Err(CruiseError::Other("Goal changed during resume".into()));
        }
        for saved in &mut current.execution.attempts {
            if interrupted.iter().any(|a| a.session_id == saved.session_id) {
                saved.resume_starting = false;
                saved.launch_started = Some(true);
            }
        }
        current.status = GoalStatus::Active;
        current.reason = reason;
        current.execution.paused_from = None;
        current.execution.paused_reason = None;
        Ok(current.clone())
    })
}
