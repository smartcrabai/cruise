//! Where command steps and file-change conditions execute.
//!
//! [`Workspace::Local`] is the ordinary path: commands are child processes of
//! the host, and file and HEAD evidence comes from the local worktree.
//!
//! `Workspace::Guest` runs the same steps inside a `MicroVM` guest. The engine
//! only talks to the guest through [`GuestWorkspace`], so its control flow is
//! identical in both modes. Only test builds construct a guest until the tunnel
//! implementation is wired.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

#[cfg(test)]
use std::sync::Arc;

#[cfg(test)]
use futures::future::BoxFuture;

use crate::cancellation::CancellationToken;
#[cfg(test)]
use crate::error::CruiseError;
use crate::error::Result;
use crate::step::command::{CommandResult, StepLogCallback, run_commands};
use crate::workflow::CompiledWorkflow;

/// Operations a guest workspace must answer over the microVM tunnel.
///
/// Each method maps to one request on the tunnel and one reply. The guest
/// works only in its own workspace directory: no host path is sent.
#[cfg(test)]
pub(crate) trait GuestWorkspace: Send + Sync + std::fmt::Debug {
    /// Run `request.command` once through the guest's shell, with
    /// `request.env` added to the environment. Output lines go to
    /// `request.on_step_log` as they arrive. Must return only after the
    /// process and its children have exited, or fail.
    fn run_command<'a>(&'a self, request: GuestCommand<'a>)
    -> BoxFuture<'a, Result<CommandResult>>;

    /// The commit at the guest's `HEAD`, or `None` when HEAD is unborn.
    fn head(&self) -> BoxFuture<'_, Result<Option<String>>>;

    /// Tree object id of the guest workspace's current contents: tracked and
    /// untracked files, without ignored ones. Computed by the guest without
    /// touching the real index.
    fn tree_id(&self) -> BoxFuture<'_, Result<String>>;
}

/// One command to run in the guest.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct GuestCommand<'a> {
    pub(crate) command: &'a str,
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) on_step_log: Option<&'a StepLogCallback<'a>>,
    pub(crate) cancel_token: Option<&'a CancellationToken>,
}

/// Host-side settings for one local command run.
pub(crate) struct CommandRun<'a> {
    pub(crate) max_rate_limit_retries: usize,
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) working_dir: Option<&'a Path>,
    pub(crate) timeout: Option<Duration>,
    pub(crate) on_step_log: Option<&'a StepLogCallback<'a>>,
    pub(crate) cancel_token: Option<&'a CancellationToken>,
}

#[derive(Clone, Debug, Default)]
pub(crate) enum Workspace {
    #[default]
    Local,
    #[cfg(test)]
    Guest(Arc<dyn GuestWorkspace>),
}

impl Workspace {
    /// Refuse a run this workspace cannot execute, before anything starts.
    ///
    /// # Errors
    ///
    /// Returns [`CruiseError::InvalidStepConfig`] naming the first unsupported
    /// feature when the workspace is a guest.
    #[cfg_attr(
        not(test),
        expect(clippy::unnecessary_wraps, reason = "only the guest arm can refuse")
    )]
    pub(crate) fn check_supported(&self, compiled: &CompiledWorkflow, exec: bool) -> Result<()> {
        match self {
            Self::Local => {
                let _ = (compiled, exec);
                Ok(())
            }
            #[cfg(test)]
            Self::Guest(_) => guest_refusal(compiled, exec),
        }
    }

    /// Run one command. Rate-limit retries apply only to local runs; a guest
    /// run is a single attempt.
    pub(crate) async fn run_command(
        &self,
        command: &str,
        run: CommandRun<'_>,
    ) -> Result<CommandResult> {
        match self {
            Self::Local => {
                run_commands(
                    std::slice::from_ref(&command.to_owned()),
                    run.max_rate_limit_retries,
                    run.env,
                    run.working_dir,
                    run.timeout,
                    run.on_step_log,
                    run.cancel_token,
                )
                .await
            }
            #[cfg(test)]
            Self::Guest(guest) => {
                guest
                    .run_command(GuestCommand {
                        command,
                        env: run.env,
                        timeout: run.timeout,
                        on_step_log: run.on_step_log,
                        cancel_token: run.cancel_token,
                    })
                    .await
            }
        }
    }

    /// The HEAD commit, `None` when unborn or unreadable locally.
    #[cfg_attr(
        not(test),
        expect(
            clippy::unused_async,
            clippy::unused_async_trait_impl,
            reason = "only the guest arm awaits"
        )
    )]
    pub(crate) async fn head(&self, working_dir: Option<&Path>) -> Result<Option<String>> {
        match self {
            Self::Local => Ok(crate::engine::current_git_head(working_dir)),
            #[cfg(test)]
            Self::Guest(guest) => guest.head().await,
        }
    }
}

/// Why a guest cannot run this workflow, or `Ok` when it can.
///
/// Prompt steps run through the jcode backend, which is not wired to a guest
/// yet. Steps that look at the host's files (`when.exists`) and the features
/// that work on a local worktree (after-pr, exec) are refused.
#[cfg(test)]
fn guest_refusal(compiled: &CompiledWorkflow, exec: bool) -> Result<()> {
    let refuse = |what: &str| {
        Err(CruiseError::InvalidStepConfig(format!(
            "microVM runs do not support {what} yet"
        )))
    };
    if exec {
        return refuse("exec mode");
    }
    if !compiled.after_pr.is_empty() {
        return refuse("after-pr steps");
    }
    for (name, config) in &compiled.steps {
        check_guest_step(name, config)?;
    }
    Ok(())
}

#[cfg(test)]
fn check_guest_step(name: &str, config: &crate::config::StepConfig) -> Result<()> {
    use crate::step::StepKind;
    if config
        .when
        .as_ref()
        .is_some_and(|when| when.exists.is_some())
    {
        return Err(CruiseError::InvalidStepConfig(format!(
            "step '{name}': microVM runs do not support when.exists yet"
        )));
    }
    match StepKind::try_from(config.clone())? {
        StepKind::Prompt(_) => Err(CruiseError::InvalidStepConfig(format!(
            "step '{name}': microVM runs do not support prompt steps yet"
        ))),
        StepKind::GitHubReview(_) | StepKind::SquashMerge => Err(CruiseError::InvalidStepConfig(
            format!("step '{name}': microVM runs do not support after-pr steps"),
        )),
        StepKind::Parallel(children) => {
            for (child_name, child) in &children {
                check_guest_step(&format!("{name}/{child_name}"), child)?;
            }
            Ok(())
        }
        StepKind::Command(_) | StepKind::Option(_) => Ok(()),
    }
}
