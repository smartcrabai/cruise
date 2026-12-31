//! Where command steps and file-change conditions execute.
//!
//! [`Workspace::Local`] is the ordinary path: commands are child processes of
//! the host, and file and HEAD evidence comes from the local worktree.
//!
//! `Workspace::Guest` runs the same steps inside a `MicroVM` guest. The engine
//! only talks to the guest through [`GuestWorkspace`], so its control flow is
//! identical in both modes. Prompt steps run their model on the host either
//! way; [`ToolPlacement`] says where its tools run.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use std::sync::Arc;

use futures::future::BoxFuture;

use crate::cancellation::CancellationToken;
use crate::error::CruiseError;
use crate::error::Result;
#[cfg(all(unix, feature = "microvm-experimental"))]
use crate::microvm::host_release::HostRelease;
use crate::step::command::{CommandResult, StepLogCallback, run_commands};
use crate::workflow::CompiledWorkflow;

/// Operations a guest workspace must answer over the microVM tunnel.
///
/// Each method maps to one request on the tunnel and one reply. The guest
/// works only in its own workspace directory: no host path is sent.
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

    /// Prepare one model attempt whose tools run in the guest. Must be called
    /// inside an async runtime.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    fn open_prompt(&self) -> Result<GuestPrompt> {
        Err(CruiseError::InvalidStepConfig(
            "this microVM workspace cannot run prompt steps".into(),
        ))
    }
}

/// One model attempt whose tools run in the guest. The model itself runs on the
/// host, and this names its only way to act.
#[cfg(all(unix, feature = "microvm-experimental"))]
pub(crate) struct GuestPrompt {
    pub(crate) release: HostRelease,
    /// The shell command jcode starts as its execution worker.
    pub(crate) worker_command: String,
    pub(crate) workdir: String,
    pub(crate) base_commit: String,
    pub(crate) branch: String,
    pub(crate) end: EndAttempt,
}

/// Ends one attempt and blocks until none of its work is left in the guest.
/// Returns whether a tool that can change something was used.
#[cfg(all(unix, feature = "microvm-experimental"))]
pub(crate) type EndAttempt = Box<dyn FnOnce() -> std::result::Result<bool, String> + Send>;

/// Where the tools of a prompt run. The jcode backend picks its mode from this
/// value alone, so every attempt, retry and fallback of a prompt shares it.
#[derive(Clone, Debug, Default)]
pub(crate) enum ToolPlacement {
    #[default]
    Host,
    /// In the guest. The host offers the model no tool that could act on it.
    Guest(Arc<dyn GuestWorkspace>),
    /// The model gets no tool besides the request's own, because its prompt
    /// holds guest-made text and no guest is left to run one.
    #[cfg(all(unix, feature = "microvm-experimental"))]
    Nowhere(HostRelease),
}

impl ToolPlacement {
    pub(crate) fn on_host(&self) -> bool {
        matches!(self, Self::Host)
    }

    /// The workspace whose files the tools can change.
    pub(crate) fn workspace(&self) -> Workspace {
        match self {
            Self::Guest(guest) => Workspace::Guest(guest.clone()),
            _ => Workspace::Local,
        }
    }
}

/// One command to run in the guest.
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
    /// Built by a `MicroVM` run once its VM is ready; its command steps run in
    /// the guest.
    Guest(Arc<dyn GuestWorkspace>),
}

impl Workspace {
    /// Where a prompt step of this workspace runs its tools.
    pub(crate) fn tool_placement(&self) -> ToolPlacement {
        match self {
            Self::Local => ToolPlacement::Host,
            Self::Guest(guest) => ToolPlacement::Guest(guest.clone()),
        }
    }

    /// Refuse a run this workspace cannot execute, before anything starts.
    ///
    /// # Errors
    ///
    /// Returns [`CruiseError::InvalidStepConfig`] naming the first unsupported
    /// feature when the workspace is a guest.
    pub(crate) fn check_supported(&self, compiled: &CompiledWorkflow, exec: bool) -> Result<()> {
        match self {
            Self::Local => {
                let _ = (compiled, exec);
                Ok(())
            }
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
    pub(crate) async fn head(&self, working_dir: Option<&Path>) -> Result<Option<String>> {
        match self {
            Self::Local => Ok(crate::engine::current_git_head(working_dir)),
            Self::Guest(guest) => guest.head().await,
        }
    }
}

/// Why a guest cannot run this workflow, or `Ok` when it can.
///
/// Steps that look at the host's files (`when.exists`, advisor) and the features
/// that work on a local worktree (after-pr, exec) are refused, and so are prompt
/// steps that a backend other than jcode would run on the host.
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
        check_guest_step(name, config, compiled)?;
    }
    Ok(())
}

/// Whether every model candidate of a prompt step runs through jcode, the only
/// backend whose tools can be sent to a guest.
pub(crate) fn runs_on_jcode_only(
    config: &crate::config::StepConfig,
    compiled: &CompiledWorkflow,
) -> bool {
    use crate::model_selection::{Sdk, select_step_model};
    let executor = crate::executor::Executor::new(compiled.sdk.as_deref(), &compiled.command);
    !matches!(executor, crate::executor::Executor::Unsupported { .. })
        && select_step_model(
            compiled.model.as_ref(),
            config.model.as_deref(),
            executor.default_backend(),
        )
        .iter()
        .all(|candidate| candidate.backend == Sdk::Jcode.into())
}

fn check_guest_step(
    name: &str,
    config: &crate::config::StepConfig,
    compiled: &CompiledWorkflow,
) -> Result<()> {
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
        StepKind::Prompt(_) if config.advisor => Err(CruiseError::InvalidStepConfig(format!(
            "step '{name}': microVM runs do not support advisor steps"
        ))),
        StepKind::Prompt(_) if !runs_on_jcode_only(config, compiled) => {
            Err(CruiseError::InvalidStepConfig(format!(
                "step '{name}': microVM runs support prompt steps only with `sdk: jcode`"
            )))
        }
        StepKind::GitHubReview(_) | StepKind::SquashMerge => Err(CruiseError::InvalidStepConfig(
            format!("step '{name}': microVM runs do not support after-pr steps"),
        )),
        StepKind::Parallel(children) => {
            for (child_name, child) in &children {
                check_guest_step(&format!("{name}/{child_name}"), child, compiled)?;
            }
            Ok(())
        }
        StepKind::Prompt(_) | StepKind::Command(_) | StepKind::Option(_) => Ok(()),
    }
}
