//! The launch orchestrator: ties resolved configuration, the ledger, the
//! controller and the workload into one launch, and enforces the host-side
//! limits of DESIGN §5.3 before anything reaches AWS.
//!
//! A session run reaches this module through [`super::session`], which starts
//! the launch's driver task. Tests drive it with a fake controller and a fake
//! transport.

use super::config::ResolvedMicrovm;
use super::controller::Controller;
use super::driver::{
    EndpointSource, Execution, MicrovmWorkload, Transport, WorkloadSettings, homes_root,
};
use super::ledger::{Launch, LedgerError, LedgerStore, Limits, NewIntent};
use super::lifecycle::{self, Clock, Env, Settled};
use super::pack::{BaseSnapshot, ImportOutcome};
use crate::error::{CruiseError, Result};
use std::path::PathBuf;
use std::sync::Arc;

/// Worst-case burst rate for host-side cost estimates: the largest baseline of
/// DESIGN §5.3 (8 GB / 4 vCPU) at a constant 4x burst, in USD per hour. The
/// true size comes from the image, which the host cannot read, so the estimate
/// is deliberately conservative.
pub const BURST_HOURLY_USD: f64 = 2.02;

/// Host-side estimate of `secs` of VM time at the worst-case burst rate.
#[must_use]
pub fn cost_for_secs(secs: u64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "an estimate; seconds stay exact in f64 far beyond any lifetime"
    )]
    let secs = secs as f64;
    secs * BURST_HOURLY_USD / 3600.0
}

/// The unix timestamp of the first instant of the UTC month containing `now`.
#[must_use]
pub fn month_start(now: u64) -> u64 {
    // Howard Hinnant's civil-from-days algorithm.
    let days = i64::try_from(now / 86_400).unwrap_or(i64::MAX);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    // Days from the epoch to the first of (year, month): run the inverse.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).unwrap_or(0) * 86_400
}

/// Everything one launch needs that is not operator configuration.
pub struct LaunchPlan {
    /// The session the launch belongs to; one open launch per session.
    pub session: String,
    /// The host repository the export is imported into.
    pub repo: PathBuf,
    /// The pinned base commit and tree.
    pub base: BaseSnapshot,
    /// The reference the import creates, for example `refs/microvm/<launch>`.
    pub reference: String,
    /// Workspace directory inside the guest.
    pub guest_workdir: String,
}

/// Reserve the worst-case cost of one launch against the month's budget. The
/// reservation of every record created this month counts in full, because the
/// host never learns the true spend. Not a hard cap on AWS spend (DESIGN §5.3).
///
/// # Errors
///
/// Returns an actionable error when the reservation would cross the budget.
pub fn check_budget(
    store: &LedgerStore,
    budget_usd: f64,
    max_lifetime_secs: u64,
    now: u64,
) -> Result<()> {
    let start = month_start(now);
    let ledgers = store
        .list()
        .map_err(|error| CruiseError::Other(format!("microVM ledger: {error}")))?;
    let reserved: f64 = ledgers
        .iter()
        .filter(|ledger| ledger.created_at >= start)
        .map(|ledger| cost_for_secs(ledger.max_lifetime_secs))
        .sum();
    let new = cost_for_secs(max_lifetime_secs);
    if reserved + new > budget_usd {
        return Err(CruiseError::Other(format!(
            "microVM monthly budget would be exceeded: ${reserved:.2} is already reserved this month and this launch reserves ${new:.2} more, over the ${budget_usd:.2} budget; raise microvm.monthly_budget_usd or wait for next month"
        )));
    }
    Ok(())
}

/// The AWS-managed ingress connector the tunnel's endpoint is reached through
/// (DESIGN §3.2). Only the standard partition is supported.
#[must_use]
pub fn http_ingress_connector_arn(region: &str) -> String {
    format!("arn:aws:lambda:{region}:aws:network-connector:aws-network-connector:HTTP_INGRESS")
}

/// Time between two driver passes while a launch is waiting.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// Slack added to a session token's lifetime beyond the launch's maximum.
const TOKEN_MARGIN_MINUTES: u64 = 10;

/// The longest the controller lets a session token live, in minutes.
pub const MAX_TOKEN_MINUTES: u64 = 60;

/// Minutes a session token lives: the launch's maximum lifetime plus a margin,
/// rounded up, clamped to the controller's limit. The tunnel is opened after
/// the launch starts and never outlives it, so a launch the configuration
/// caps at [`MAX_TOKEN_MINUTES`] minus the margin is always covered.
#[must_use]
pub fn token_minutes(max_lifetime_secs: u64) -> i32 {
    let wanted = max_lifetime_secs.div_ceil(60) + TOKEN_MARGIN_MINUTES;
    i32::try_from(wanted.min(MAX_TOKEN_MINUTES)).unwrap_or(60)
}

/// How a launch ended: its ledger settlement and, when the results were
/// collected, the import outcome.
#[derive(Debug)]
pub struct Finished {
    pub settled: Settled,
    pub imported: Option<ImportOutcome>,
}

/// The two ports a launch talks through: the endpoint source and the tunnel
/// transport.
pub struct Ports {
    pub endpoints: Arc<dyn EndpointSource>,
    pub transport: Arc<dyn Transport>,
}

/// Run one launch to its settlement. Blocks for the whole lifetime of the
/// launch; callers run it in a dedicated task.
///
/// # Errors
///
/// Returns an error when the budget or the ledger refuse the intent, or when a
/// ledger write fails mid-flight. Workflow failure is not an error here: it is
/// part of the settlement.
#[expect(clippy::too_many_arguments)]
pub async fn run_launch(
    store: &LedgerStore,
    controller: &dyn Controller,
    ports: Ports,
    resolved: &ResolvedMicrovm,
    plan: &LaunchPlan,
    executor: Option<Execution>,
    clock: &dyn Clock,
    cancel: Option<&crate::cancellation::CancellationToken>,
) -> Result<Finished> {
    let Ports {
        endpoints,
        transport,
    } = ports;
    let now = clock.now();
    // Held until the intent is on disk, so two launches cannot both fit.
    let budget_lock = store
        .lock_budget()
        .map_err(|error| CruiseError::Other(format!("microVM ledger: {error}")))?;
    if let Some(budget) = resolved.monthly_budget_usd {
        check_budget(store, budget, resolved.max_duration_secs, now)?;
    }
    let mut launch = store
        .create_intent(
            &NewIntent {
                session: plan.session.clone(),
                image: resolved.image.clone(),
                base_commit: plan.base.commit.clone(),
                base_tree: plan.base.tree.clone(),
                max_lifetime_secs: resolved.max_duration_secs,
            },
            Limits {
                max_concurrent: resolved.max_concurrent,
            },
            now,
        )
        .map_err(|error| CruiseError::Other(format!("microVM launch refused: {error}")))?;
    drop(budget_lock);
    let launch_id = launch.ledger().launch_id.clone();
    let workload = Arc::new(MicrovmWorkload::new(
        transport,
        endpoints,
        store.clone(),
        WorkloadSettings {
            repo: plan.repo.clone(),
            base: plan.base.clone(),
            reference: plan.reference.clone(),
            home_root: homes_root(store),
            guest_workdir: plan.guest_workdir.clone(),
            network: resolved.network.clone(),
        },
        executor,
    ));
    let env = Env {
        store,
        controller,
        workload: workload.as_ref(),
        clock,
        cancel: cancel.cloned(),
    };
    let ledger_error = |error| {
        CruiseError::Other(format!(
            "microVM launch {launch_id} stopped on a ledger error: {error}"
        ))
    };
    let driven: std::result::Result<_, LedgerError> = async {
        lifecycle::begin(&env, &mut launch).await?;
        // Each pass makes at most one transition or one poll. Between passes the
        // runner waits, so a long workflow is polled, not spun on.
        let mut abandoned = false;
        loop {
            // A cancelled run abandons its workflow even before it starts:
            // waiting it out would bill the VM for nothing.
            if !abandoned
                && cancel.is_some_and(crate::cancellation::CancellationToken::is_cancelled)
            {
                lifecycle::abandon(&env, &mut launch).await?;
                abandoned = true;
            }
            match lifecycle::drive(&env, &mut launch).await? {
                Settled::Closed(state) => return Ok(Settled::Closed(state)),
                Settled::Waiting(state) => {
                    // An abandoned launch the host can wind down returns here, so
                    // its caller can exit; the record stays open by design.
                    if abandoned && lifecycle::wound_down(launch.ledger()) {
                        return Ok(Settled::Waiting(state));
                    }
                    wait_between_passes(cancel, abandoned).await;
                }
            }
        }
    }
    .await;
    let settled = match driven {
        Ok(settled) => settled,
        Err(error) => {
            // The ledger cannot be advanced, but the VM must not stay up.
            if let Some(vm_id) = &launch.ledger().vm_id {
                let _ = lifecycle::terminate_vm(controller, vm_id).await;
            }
            workload.close_session().await;
            return Err(ledger_error(error));
        }
    };
    import_once_terminated(&workload, &launch).await?;
    Ok(Finished {
        settled,
        imported: workload.imported(),
    })
}

/// Wait between two passes. Once abandoned the token has already fired, so
/// the wait is a plain sleep: racing the token again would return at once.
async fn wait_between_passes(
    cancel: Option<&crate::cancellation::CancellationToken>,
    abandoned: bool,
) {
    let wait = tokio::time::sleep(POLL_INTERVAL);
    match cancel {
        Some(token) if !abandoned => {
            tokio::select! {
                () = wait => {}
                () = token.cancelled() => {}
            }
        }
        _ => wait.await,
    }
}

/// Import the export once its VM is confirmed gone, so no git work runs while
/// the VM is up. A failed import fails the run, and the session is closed.
async fn import_once_terminated(workload: &MicrovmWorkload, launch: &Launch) -> Result<()> {
    if !launch.ledger().vm_terminated {
        return Ok(());
    }
    let imported = workload.import_collected().await;
    if imported.is_err() {
        workload.close_session().await;
    }
    imported.map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn month_start_is_the_first_instant() {
        // 2025-12-31 somewhere inside December 2025.
        let now = 1_767_000_000;
        let start = month_start(now);
        assert_eq!(start, 1_764_547_200, "2025-12-01T00:00:00Z");
        assert!(start <= now);
        assert!(now < start + 31 * 86_400);
        // The first instant itself maps to itself.
        assert_eq!(month_start(start), start);
    }

    #[test]
    fn cost_scales_with_seconds() {
        assert!((cost_for_secs(3600) - BURST_HOURLY_USD).abs() < 1e-9);
        assert_eq!(cost_for_secs(0), 0.0);
    }

    #[test]
    fn token_minutes_covers_the_lifetime_within_the_controller_limit() {
        // A launch at the configured cap gets the whole token the controller allows.
        assert_eq!(token_minutes(3600), 60);
        assert_eq!(token_minutes(600), 20);
        assert!(i64::from(token_minutes(3000)) * 60 >= 3000);
    }

    #[test]
    fn no_configured_launch_outlives_its_token() {
        let cap = crate::microvm::config::MAX_DURATION_CAP_SECS;
        assert!(
            cap <= MAX_TOKEN_MINUTES * 60,
            "a launch of {cap}s would outlive its {MAX_TOKEN_MINUTES}-minute token"
        );
    }
}
