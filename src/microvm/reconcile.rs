//! Startup reconciliation: drive every open record that no live driver holds,
//! then sweep VMs that no record claims. Damage is reported, not fatal. One
//! unreadable file or failing record does not stop the others from being
//! cleaned up. Running it repeatedly is safe: a healthy controller converges in
//! one pass, and a second pass issues no launch and no redundant terminate.

use super::controller::{ProbeOutcome, VmId};
use super::ledger::{LaunchState, Ledger, LedgerError};
use super::lifecycle::{Env, Settled, confirm_terminated, list_vms, probe_vm, recover};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciledAction {
    /// An open record was driven to `state`: closed, or waiting for the environment.
    Settled {
        launch_id: String,
        state: LaunchState,
    },
    /// A record's VM is confirmed terminated, but local cleanup failed. The
    /// record stays open and retries cleanup on every pass.
    CleanupFailed { launch_id: String, detail: String },
    /// A live driver holds the launch's lock. It is left alone.
    Busy { launch_id: String },
    /// A VM with no record claim proved the nonce of a record whose identity
    /// was never proven, and was confirmed terminated.
    OrphanTerminated { launch_id: String, vm_id: VmId },
    /// Such a VM was found, but its termination is not confirmed yet.
    OrphanPending { launch_id: String, vm_id: VmId },
    /// A VM proves the nonce of a launch that is still open. That launch's
    /// driver owns it, so the sweep does nothing.
    OwnedByOpenLaunch { launch_id: String, vm_id: VmId },
    /// A live VM that no record claims and that answered with no matching nonce.
    Unclaimed { vm_id: VmId },
    /// A live VM that no record claims and that could not be identified:
    /// a probe was unreachable, or a damaged record might own it.
    Unidentified { vm_id: VmId },
    /// The controller could not list the image, so its VMs are unknown.
    SweepUnavailable { image: String },
}

/// A record or file that could not be processed. The rest were still handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReconcileError {
    pub target: String,
    pub message: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub actions: Vec<ReconciledAction>,
    pub errors: Vec<ReconcileError>,
}

/// Resolve every record left on disk, then sweep.
///
/// # Errors
///
/// Returns an error only if the ledger directory itself cannot be read.
pub async fn reconcile(env: &Env<'_>) -> Result<Report, LedgerError> {
    let mut report = Report::default();
    let scan = env.store.scan()?;
    for fault in &scan.faults {
        report.errors.push(ReconcileError {
            target: fault.path.display().to_string(),
            message: fault.error.to_string(),
        });
    }
    for ledger in scan.ledgers.iter().filter(|ledger| ledger.state.is_open()) {
        match drive_one(env, &ledger.launch_id).await {
            Ok(Some((state, blocked))) => {
                if let Some(detail) = blocked {
                    report.actions.push(ReconciledAction::CleanupFailed {
                        launch_id: ledger.launch_id.clone(),
                        detail,
                    });
                }
                report.actions.push(ReconciledAction::Settled {
                    launch_id: ledger.launch_id.clone(),
                    state,
                });
            }
            Ok(None) => report.actions.push(ReconciledAction::Busy {
                launch_id: ledger.launch_id.clone(),
            }),
            Err(error) => report.errors.push(ReconcileError {
                target: ledger.launch_id.clone(),
                message: error.to_string(),
            }),
        }
    }
    sweep(env, !scan.faults.is_empty(), &mut report).await?;
    Ok(report)
}

/// Claim one launch and recover it. `None` means a live driver holds it. The
/// second element is the cleanup failure the pass ended with, if any.
async fn drive_one(
    env: &Env<'_>,
    launch_id: &str,
) -> Result<Option<(LaunchState, Option<String>)>, LedgerError> {
    let Some(mut launch) = env.store.claim(launch_id)? else {
        return Ok(None);
    };
    let settled = recover(env, &mut launch).await?;
    let state = match settled {
        Settled::Closed(state) | Settled::Waiting(state) => state,
    };
    Ok(Some((state, launch.blocked_by().map(str::to_owned))))
}

/// Match live VMs against the nonces of records whose identity was never
/// proven. Those records may own a VM the record never saw proved, so they
/// stay in the sweep even after they close. `faulty` says some record could not
/// be read. Then every readable image is listed too, since the unreadable
/// record may own a VM in any of them.
async fn sweep(env: &Env<'_>, faulty: bool, report: &mut Report) -> Result<(), LedgerError> {
    let scan = env.store.scan()?;
    let claimed: BTreeSet<String> = scan
        .ledgers
        .iter()
        .filter_map(|ledger| ledger.vm_id.clone())
        .collect();
    let unproven: Vec<&Ledger> = scan
        .ledgers
        .iter()
        .filter(|ledger| !ledger.identity_proven && ledger.state != LaunchState::Rejected)
        .collect();
    let mut images: BTreeSet<&str> = unproven
        .iter()
        .map(|ledger| ledger.image.as_str())
        .collect();
    if faulty {
        images.extend(scan.ledgers.iter().map(|ledger| ledger.image.as_str()));
    }
    for image in images {
        let Ok(candidates) = list_vms(env.controller, image).await else {
            report.actions.push(ReconciledAction::SweepUnavailable {
                image: image.to_owned(),
            });
            continue;
        };
        for vm_id in candidates {
            if claimed.contains(&vm_id) {
                continue;
            }
            let mut owner: Option<&Ledger> = None;
            let mut unreachable = false;
            for ledger in unproven.iter().filter(|ledger| ledger.image == image) {
                match probe_vm(env.controller, &vm_id, &ledger.nonce).await {
                    ProbeOutcome::Match => {
                        owner = Some(ledger);
                        break;
                    }
                    ProbeOutcome::Unreachable => unreachable = true,
                    ProbeOutcome::Mismatch => {}
                }
            }
            let action = match owner {
                Some(ledger) if ledger.state.is_open() => ReconciledAction::OwnedByOpenLaunch {
                    launch_id: ledger.launch_id.clone(),
                    vm_id,
                },
                Some(ledger) => {
                    let launch_id = ledger.launch_id.clone();
                    if confirm_terminated(env.controller, &vm_id).await {
                        ReconciledAction::OrphanTerminated { launch_id, vm_id }
                    } else {
                        ReconciledAction::OrphanPending { launch_id, vm_id }
                    }
                }
                None if unreachable || faulty => ReconciledAction::Unidentified { vm_id },
                None => ReconciledAction::Unclaimed { vm_id },
            };
            report.actions.push(action);
        }
    }
    Ok(())
}
