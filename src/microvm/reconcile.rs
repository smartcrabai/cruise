//! Startup reconciliation: drive every open record that no live driver holds,
//! then sweep VMs that no record claims. Damage is reported, not fatal. One
//! unreadable file or failing record does not stop the others from being
//! cleaned up. Running it repeatedly is safe: a healthy controller converges in
//! one pass, and a second pass issues no launch and no redundant terminate.

use super::controller::{ProbeOutcome, VmId};
use super::ledger::{LaunchState, Ledger, LedgerError};
use super::lifecycle::{Env, Settled, confirm_terminated, recover};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconciledAction {
    /// An open record was driven to `state`: closed, or waiting for the environment.
    Settled {
        launch_id: String,
        state: LaunchState,
    },
    /// A live driver holds the launch's lock. It is left alone.
    Busy { launch_id: String },
    /// A VM with no record claim proved the nonce of a closed-unconfirmed
    /// launch and was confirmed terminated.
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
            Ok(Some(state)) => report.actions.push(ReconciledAction::Settled {
                launch_id: ledger.launch_id.clone(),
                state,
            }),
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

/// Claim one launch and recover it. `None` means a live driver holds it.
async fn drive_one(env: &Env<'_>, launch_id: &str) -> Result<Option<LaunchState>, LedgerError> {
    let Some(mut launch) = env.store.claim(launch_id)? else {
        return Ok(None);
    };
    let settled = recover(env, &mut launch).await?;
    Ok(Some(match settled {
        Settled::Closed(state) | Settled::Waiting(state) => state,
    }))
}

/// Match live VMs against the nonces of records that may own an unbound VM.
/// `faulty` says some record could not be read, so an unmatched VM might
/// belong to it.
async fn sweep(env: &Env<'_>, faulty: bool, report: &mut Report) -> Result<(), LedgerError> {
    let scan = env.store.scan()?;
    let claimed: BTreeSet<String> = scan
        .ledgers
        .iter()
        .filter_map(|ledger| ledger.vm_id.clone())
        .collect();
    // A record that may have launched a VM it never recorded. Rejected records
    // never launched one.
    let unbound: Vec<&Ledger> = scan
        .ledgers
        .iter()
        .filter(|ledger| ledger.vm_id.is_none() && ledger.state != LaunchState::Rejected)
        .collect();
    let images: BTreeSet<&str> = unbound.iter().map(|ledger| ledger.image.as_str()).collect();
    for image in images {
        let Ok(candidates) = env.controller.list(image).await else {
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
            for ledger in unbound.iter().filter(|ledger| ledger.image == image) {
                match env.controller.probe_identity(&vm_id, &ledger.nonce).await {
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
