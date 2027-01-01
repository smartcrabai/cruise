//! The session runtime's connection to the launch driver.
//!
//! A session run does not drive the launch itself: [`start_guest_run`] spawns
//! one driver task per launch, and the run's own task stays in control of the
//! workflow. The workload executor only hands the guest channel over once the
//! launch's `start` hook fires, so the engine runs where it always runs, with
//! every borrowed piece of the session around it, and only the steps' commands
//! and tool calls cross the tunnel. When the engine is over, the caller reports the workflow
//! outcome through [`GuestRun::finish`], and the driver winds the launch down:
//! partial results are collected either way.

use super::aws::{AwsController, AwsEndpointSource, AwsSettings};
use super::config::ResolvedMicrovm;
use super::controller::Controller;
use super::driver::{
    ConnectTransport, EndpointSource, Execution, GuestChannel, PromptSetup, Transport,
};
use super::host_release::HostRelease;
use super::ledger::LedgerStore;
use super::lifecycle::SystemClock;
use super::run::{self, Finished, LaunchPlan};
use crate::error::{CruiseError, Result};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Everything one launch needs, built once per run. Production pieces are the
/// AWS controller, the AWS endpoint source and the connect transport; tests
/// inject fakes.
pub struct LaunchParts {
    pub store: LedgerStore,
    pub controller: Arc<dyn Controller>,
    pub endpoints: Arc<dyn EndpointSource>,
    pub transport: Arc<dyn Transport>,
    pub resolved: ResolvedMicrovm,
    /// Absolute path of the cruise binary that provides the prompt steps'
    /// bridge.
    pub cruise: PathBuf,
}

/// The production pieces for one launch, from the resolved operator
/// configuration. No AWS request is made here: credentials are read when the
/// first call is signed.
///
/// # Errors
///
/// Returns an error when the ledger directory or the connect binary cannot be
/// resolved.
pub async fn launch_parts(resolved: ResolvedMicrovm) -> Result<LaunchParts> {
    if let Some(parts) = override_slot::take() {
        return Ok(parts(resolved));
    }
    production_parts(resolved).await
}

/// The port factory for a launch. Tests install fakes through
/// [`override_slot`]; a process without an override gets the AWS ports.
async fn production_parts(resolved: ResolvedMicrovm) -> Result<LaunchParts> {
    let store = LedgerStore::open_default()
        .map_err(|error| CruiseError::Other(format!("microVM ledger: {error}")))?;
    let controller = AwsController::from_environment_with_probe(
        &resolved.region,
        resolved.profile.as_deref(),
        AwsSettings {
            image_version: resolved.image_version.clone(),
            ..AwsSettings::new(
                resolved.egress_connector_arn.clone(),
                vec![run::http_ingress_connector_arn(&resolved.region)],
            )
        },
    )
    .await;
    let endpoints = Arc::new(AwsEndpointSource::new(
        controller.client().clone(),
        run::token_minutes(resolved.max_duration_secs),
    ));
    let cruise = std::env::current_exe().map_err(|error| {
        CruiseError::Other(format!(
            "microVM connect needs the running binary's path: {error}"
        ))
    })?;
    Ok(LaunchParts {
        store,
        controller: Arc::new(controller),
        endpoints,
        transport: Arc::new(ConnectTransport {
            cruise: cruise.clone(),
        }),
        resolved,
        cruise,
    })
}

/// One launch in flight, driven by its own task. The workflow runs on the
/// caller's side: [`GuestRun::channel`] hands it the guest channel once the
/// VM is up and the base pack is in place, and [`GuestRun::finish`] reports
/// the workflow outcome and waits for the launch to settle. Dropping the run
/// without finishing detaches the driver: the ledger still owns the launch,
/// and its wind-down continues without the workflow.
pub struct GuestRun {
    driver: JoinHandle<Result<Finished>>,
    channel: Option<oneshot::Receiver<GuestChannel>>,
    done: Option<oneshot::Sender<std::result::Result<(), String>>>,
    cancel: crate::cancellation::CancellationToken,
}

/// How long a run waits for its driver to settle, or to wind a cancelled VM
/// down, before the process may exit. The controller's calls each have their
/// own bound.
const SETTLE_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);

/// What a user runs when a launch is still open at the process's exit.
const UNSETTLED: &str =
    "the microVM launch did not settle; run `cruise microvm reap` to terminate any VM it started";

/// Start the driver task of one launch. The executor it installs only relays
/// the channel and the outcome; the workflow itself is the caller's work.
/// `cancel` abandons the workflow even while the VM is still starting, so a
/// cancelled run never bills the VM until its lifetime cutoff.
#[must_use]
pub fn start_guest_run(
    parts: LaunchParts,
    plan: LaunchPlan,
    cancel: crate::cancellation::CancellationToken,
) -> GuestRun {
    let (channel_tx, channel_rx) = oneshot::channel();
    let (done_tx, done_rx) = oneshot::channel::<std::result::Result<(), String>>();
    let executor: Execution = Box::new(move |channel| {
        Box::pin(async move {
            let _ = channel_tx.send(channel);
            // A dropped caller never finishes the workflow. The launch is
            // wound down either way, and the drop is a failure, not a success.
            done_rx
                .await
                .unwrap_or_else(|_| Err("the workflow was abandoned".into()))
        })
    });
    let driver_cancel = cancel.clone();
    let driver = tokio::spawn(async move {
        run::run_launch(
            &parts.store,
            parts.controller.as_ref(),
            run::Ports {
                endpoints: parts.endpoints,
                transport: parts.transport,
            },
            &parts.resolved,
            &plan,
            Some(executor),
            &SystemClock,
            Some(&driver_cancel),
        )
        .await
    });
    GuestRun {
        driver,
        channel: Some(channel_rx),
        done: Some(done_tx),
        cancel,
    }
}

impl GuestRun {
    /// The guest channel once the launch is ready to run the workflow.
    ///
    /// # Errors
    ///
    /// Returns an error when the launch ended before the workflow could start.
    pub async fn channel(&mut self) -> Result<GuestChannel> {
        let Some(receiver) = self.channel.take() else {
            return Err(CruiseError::Other(
                "the microVM guest channel was already taken".into(),
            ));
        };
        let woke = tokio::select! {
            outcome = receiver => Some(match outcome {
                Ok(channel) => Ok(channel),
                Err(_) => {
                    // The sender lives inside the driver future: its drop means
                    // the driver is done or dying. The driver's own error is the
                    // diagnosis, so wait for it rather than blaming the channel.
                    match tokio::time::timeout(SETTLE_LIMIT, &mut self.driver).await {
                        Ok(Ok(Ok(finished))) => Err(CruiseError::Other(format!(
                            "microVM launch settled as {:?} before the workflow started",
                            finished.settled
                        ))),
                        Ok(Ok(Err(error))) => Err(error),
                        Ok(Err(error)) => Err(CruiseError::Other(format!(
                            "microVM launch driver failed: {error}"
                        ))),
                        Err(_) => Err(CruiseError::Other(UNSETTLED.into())),
                    }
                }
            }),
            joined = &mut self.driver => {
                let detail = match joined {
                    Ok(Ok(finished)) => format!("microVM launch settled as {:?} before the workflow started", finished.settled),
                    Ok(Err(error)) => format!("microVM launch failed before the workflow started: {error}"),
                    Err(error) => format!("microVM launch driver failed: {error}"),
                };
                Some(Err(CruiseError::Other(detail)))
            }
            () = self.cancel.cancelled() => None,
        };
        let Some(result) = woke else {
            // The driver abandons the launch and winds its VM down. The wait
            // keeps the process from exiting before the termination was
            // issued; the driver is not cancelled with the run.
            return match tokio::time::timeout(SETTLE_LIMIT, &mut self.driver).await {
                Ok(_) => Err(CruiseError::Interrupted),
                Err(_) => Err(CruiseError::Other(UNSETTLED.into())),
            };
        };
        result
    }

    /// Report the workflow's outcome and wait for the launch to settle. An
    /// `Err` outcome is a workflow failure: the launch is interrupted, its
    /// partial results collected either way.
    ///
    /// # Errors
    ///
    /// Returns an error when the driver task failed or the launch could not be
    /// driven to its settlement.
    pub async fn finish(mut self, outcome: std::result::Result<(), String>) -> Result<Finished> {
        if let Some(done) = self.done.take() {
            let _ = done.send(outcome);
        }
        let joined = tokio::time::timeout(SETTLE_LIMIT, &mut self.driver)
            .await
            .map_err(|_| CruiseError::Other(UNSETTLED.into()))?;
        joined
            .map_err(|error| CruiseError::Other(format!("microVM launch driver failed: {error}")))?
    }
}

/// What the workflow's steps need from this host inside the guest.
pub(crate) struct StepInputs {
    /// The release that runs prompt steps. Without one they are refused.
    pub(crate) release: Option<HostRelease>,
    /// The session's plan. Its host path means nothing in the guest.
    pub(crate) plan: Option<String>,
}

/// Start a launch and wait until its guest workspace is ready for the steps.
/// The returned [`Workspace`] runs every command and every prompt's tools
/// through the VM; the [`GuestRun`] reports the workflow's outcome once the
/// engine is over. The path is where the guest finds the plan.
///
/// # Errors
///
/// Returns an error when the launch ends before the workflow can start.
///
/// [`Workspace`]: crate::step_workspace::Workspace
pub(crate) async fn connect_guest(
    parts: LaunchParts,
    plan: LaunchPlan,
    cancel: crate::cancellation::CancellationToken,
    inputs: StepInputs,
) -> Result<(GuestRun, crate::step_workspace::Workspace, Option<PathBuf>)> {
    let cruise = parts.cruise.clone();
    let base_commit = plan.base.commit.clone();
    let mut run = start_guest_run(parts, plan, cancel);
    let mut channel = run.channel().await?;
    if let Some(release) = inputs.release {
        channel = channel.with_prompts(PromptSetup {
            release,
            cruise,
            base_commit,
        });
    }
    let plan = match inputs.plan {
        None => None,
        Some(text) => match channel.write_input("plan.md", &text).await {
            Ok(path) => Some(path),
            Err(error) => {
                // The VM is up: wind it down before reporting why.
                let _ = run.finish(Err(error.to_string())).await;
                return Err(error);
            }
        },
    };
    Ok((
        run,
        crate::step_workspace::Workspace::Guest(Arc::new(channel)),
        plan,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cancellation::CancellationToken;
    use crate::engine::{ExecutionContext, execute_steps_with_graph};
    use crate::file_tracker::FileTracker;
    use crate::flags::FlagValues;
    use crate::option_handler::NoOpOptionHandler;
    use crate::step::command::CommandResult;
    use crate::step_workspace::{GuestCommand, GuestWorkspace, Workspace};
    use crate::variable::VariableStore;
    use futures::future::BoxFuture;
    use std::sync::Mutex;

    /// A guest that records every command and reports success for each. It
    /// stands in for the tunnel, which the driver's own tests exercise.
    #[derive(Debug, Default)]
    struct RecordingGuest {
        commands: Mutex<Vec<String>>,
    }

    impl GuestWorkspace for RecordingGuest {
        fn run_command<'a>(
            &'a self,
            request: GuestCommand<'a>,
        ) -> BoxFuture<'a, Result<CommandResult>> {
            Box::pin(async move {
                self.commands
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request.command.to_owned());
                Ok(CommandResult {
                    success: true,
                    stderr: String::new(),
                    exit_code: Some(0),
                    signal: None,
                })
            })
        }

        fn head(&self) -> BoxFuture<'_, Result<Option<String>>> {
            Box::pin(async { Ok(None) })
        }

        fn tree_id(&self) -> BoxFuture<'_, Result<String>> {
            Box::pin(async { Ok("tree".into()) })
        }
    }

    #[tokio::test]
    async fn a_guest_workspace_runs_the_engines_command_steps() {
        let guest = Arc::new(RecordingGuest::default());
        let tracker = FileTracker::with_workspace(
            std::env::temp_dir(),
            Workspace::Guest(guest.clone() as Arc<dyn GuestWorkspace>),
        );
        let compiled = crate::workflow::compile(
            crate::config::WorkflowConfig::from_yaml(
                "command: [echo]\nsteps:\n  build:\n    command: 'cargo build'\n  test:\n    command: 'cargo test'\n",
            )
            .unwrap_or_else(|error| panic!("{error:?}")),
        )
        .unwrap_or_else(|error| panic!("{error:?}"));
        let mut graph =
            crate::graph::build_graph(&compiled, 1).unwrap_or_else(|error| panic!("{error:?}"));
        let mut vars = VariableStore::new(String::new());
        let mut tracker = tracker;
        let token = CancellationToken::new();
        let flags = FlagValues::default();
        let skipped: Vec<String> = Vec::new();
        let ctx = ExecutionContext {
            instructions: None,
            compiled: &compiled,
            usage_session_id: None,
            max_retries: 1,
            rate_limit_retries: 0,
            on_step_start: &|_| Ok(()),
            cancel_token: Some(&token),
            option_handler: &NoOpOptionHandler,
            ask_handler: None,
            config_reloader: None,
            working_dir: None,
            skipped_steps: &skipped,
            flags: &flags,
            on_step_log: None,
        };
        let result =
            execute_steps_with_graph(&ctx, &mut vars, &mut tracker, &mut graph, &|_, _| Ok(()))
                .await
                .unwrap_or_else(|error| panic!("{error:?}"));
        assert_eq!(result.failed, 0);
        assert_eq!(
            *guest
                .commands
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            vec!["cargo build".to_owned(), "cargo test".to_owned()],
            "the engine ran its command steps in the guest, in order"
        );
    }
}

/// Test seam for the launch ports. Integration tests install fakes for the
/// next launch of this process, and the guard restores production ports when
/// dropped. Calls are serialized, so overriding tests never overlap.
#[doc(hidden)]
pub mod override_slot {
    use super::{HostRelease, LaunchParts, ResolvedMicrovm};
    use std::sync::{Mutex, MutexGuard, PoisonError};

    type Factory = Box<dyn FnOnce(ResolvedMicrovm) -> LaunchParts + Send>;

    static SLOT: Mutex<Option<Factory>> = Mutex::new(None);
    static HOST_RELEASE: Mutex<Option<HostRelease>> = Mutex::new(None);
    static SERIAL: Mutex<()> = Mutex::new(());

    /// Holds the slot for one test.
    pub struct Guard {
        _serial: MutexGuard<'static, ()>,
    }

    /// Install `factory` as the next launch's ports.
    pub fn install(factory: impl FnOnce(ResolvedMicrovm) -> LaunchParts + Send + 'static) -> Guard {
        let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        *SLOT.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(factory));
        Guard { _serial: serial }
    }

    impl Guard {
        /// Run the model with `release` until this guard is dropped.
        pub fn use_host_release(&self, release: HostRelease) {
            *HOST_RELEASE.lock().unwrap_or_else(PoisonError::into_inner) = Some(release);
        }
    }

    pub(in crate::microvm) fn host_release() -> Option<HostRelease> {
        HOST_RELEASE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            *HOST_RELEASE.lock().unwrap_or_else(PoisonError::into_inner) = None;
            *SLOT.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    pub(super) fn take() -> Option<Factory> {
        SLOT.lock().unwrap_or_else(PoisonError::into_inner).take()
    }
}
