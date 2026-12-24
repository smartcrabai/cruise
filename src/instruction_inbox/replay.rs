//! Model-based test: replays traces of `tests/formal/instruction_inbox.qnt` against
//! [`RunInbox`], [`Lease`], [`accept`] and [`expire_pending`] on a real ledger file.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use quint_connect::{Driver, Result, State, Step, quint_run, switch};
use serde::Deserialize;
use tempfile::TempDir;

use super::{
    AcceptRequest, DeliveryScope, Lease, Origin, Receipt, RunInbox, RunOutcome, accept,
    expire_pending, summary,
};
use crate::error::CruiseError;
use crate::session::{SessionManager, SessionPhase, SessionState};
use crate::session_config::SessionConfigRef;

const ID: &str = "20261224000001";

/// The specification numbers instructions from 0 and writes -1 for "no instruction yet".
#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Inbox {
    run_open: bool,
    accepted: BTreeSet<i64>,
    pending: BTreeSet<i64>,
    leased: BTreeSet<i64>,
    delivered: BTreeSet<i64>,
    expired: BTreeSet<i64>,
    next_id: i64,
    key0: i64,
    key1: i64,
}

#[derive(Debug, Deserialize, PartialEq)]
struct SpecState {
    s: Inbox,
    /// What the last action reported.
    event: String,
}

#[derive(Default)]
struct InboxDriver {
    world: Option<World>,
}

struct World {
    manager: SessionManager,
    session: SessionState,
    /// The lease of a run outlives one step of a trace, so its inbox is leaked. That is also
    /// how a crash looks: neither `Drop` implementation runs.
    inbox: Option<&'static RunInbox>,
    lease: Option<Lease<'static>>,
    event: String,
    _root: TempDir,
}

fn number(id: u64) -> Result<i64> {
    Ok(i64::try_from(id)? - 1)
}

impl World {
    fn new() -> Result<Self> {
        let root = tempfile::tempdir()?;
        let manager = SessionManager::new(root.path().to_path_buf());
        let session = SessionState::new(
            ID.into(),
            root.path().to_path_buf(),
            SessionConfigRef::BuiltinSnapshot { name: None },
            "replay".into(),
        );
        manager.create(&session)?;
        Ok(Self {
            manager,
            session,
            inbox: None,
            lease: None,
            event: "init".into(),
            _root: root,
        })
    }

    fn sessions(&self) -> PathBuf {
        self.manager.sessions_dir()
    }

    fn ledger(&self) -> PathBuf {
        self.sessions().join(ID).join("instructions.jsonl")
    }

    fn inbox(&self) -> Result<&'static RunInbox> {
        self.inbox
            .ok_or_else(|| anyhow::anyhow!("no run is in progress"))
    }

    fn set_phase(&mut self, phase: SessionPhase) -> Result {
        self.session.phase = phase;
        Ok(self.manager.save(&self.session)?)
    }

    fn open(&mut self) -> Result {
        let pid = std::process::id();
        self.session.runner_pid = Some(pid);
        self.session.runner_started_at = crate::daemon::instance::process_start_time(pid);
        self.set_phase(SessionPhase::Running)?;
        self.inbox = Some(Box::leak(Box::new(RunInbox::open(&self.sessions(), ID)?)));
        Ok(())
    }

    /// The runner is gone; its session file still says "Running".
    fn crash(&mut self) -> Result {
        std::mem::forget(self.lease.take());
        self.inbox = None;
        self.session.runner_started_at = self.session.runner_started_at.map(|at| at + 1);
        self.set_phase(SessionPhase::Running)
    }

    fn accept(&mut self, key: i64) -> Result<std::result::Result<Receipt, CruiseError>> {
        let dedupe_key = (key >= 0).then(|| format!("key-{key}"));
        let before = summary(&self.sessions(), ID)?;
        let known = dedupe_key.as_ref().and_then(|key| {
            before
                .history
                .iter()
                .find(|entry| entry.dedupe_key.as_ref() == Some(key))
        });
        let outstanding = before
            .history
            .iter()
            .filter(|entry| entry.status == "pending" || entry.status.starts_with("leased("))
            .count();
        let request = AcceptRequest {
            content: format!("instruction {}", before.history.len() + 1),
            origin: Origin::Cli,
            dedupe_key: dedupe_key.clone(),
        };
        let result = accept(&self.sessions(), ID, request);
        if let Ok(receipt) = &result {
            let id = known.map_or(before.history.len() as u64 + 1, |entry| entry.id);
            anyhow::ensure!(receipt.id == id, "the receipt names #{}", receipt.id);
            let added = usize::from(!receipt.duplicate);
            anyhow::ensure!(
                receipt.pending_count == outstanding + added,
                "the receipt counts {} outstanding instructions",
                receipt.pending_count
            );
        }
        Ok(result)
    }

    fn lease(&mut self) -> Result<bool> {
        let pending = summary(&self.sessions(), ID)?.pending;
        let Some(lease) = self.inbox()?.lease("work", DeliveryScope::Sequential) else {
            return Ok(false);
        };
        anyhow::ensure!(
            lease.ids().iter().eq(pending.iter().map(|entry| &entry.id)),
            "the lease is not the pending snapshot"
        );
        for entry in &pending {
            anyhow::ensure!(
                lease.block_text().contains(&entry.content),
                "#{} is missing from the prompt",
                entry.id
            );
        }
        self.lease = Some(lease);
        Ok(true)
    }

    fn take_lease(&mut self) -> Result<Lease<'static>> {
        self.lease
            .take()
            .ok_or_else(|| anyhow::anyhow!("nothing is leased"))
    }

    fn close(&mut self, outcome: &str) -> Result {
        drop(self.lease.take());
        let outstanding = summary(&self.sessions(), ID)?.pending;
        // `close` consumes the inbox, which is leaked here; the ledger is its only state.
        let inbox = RunInbox {
            dir: self.inbox()?.dir.clone(),
            closed: false,
        };
        self.inbox = None;
        let completed = outcome == "completed";
        let outcome = match outcome {
            "completed" => Some(RunOutcome::Completed),
            "failed" => Some(RunOutcome::Failed),
            "suspended" => Some(RunOutcome::Suspended),
            _ => None,
        };
        if let Some(outcome) = outcome {
            let carried = inbox.close(outcome)?;
            let expected: Vec<u64> = outstanding
                .iter()
                .filter(|_| !completed)
                .map(|entry| entry.id)
                .collect();
            anyhow::ensure!(carried == expected, "closing carried {carried:?}");
        } else {
            drop(inbox);
        }
        self.set_phase(if completed {
            SessionPhase::Completed
        } else {
            SessionPhase::Suspended
        })
    }

    /// Cuts the newest event short, as when a process dies while it appends to the ledger.
    fn tear(&self, cut: usize) -> Result {
        let data = fs::read(self.ledger())?;
        let start = data[..data.len() - 1]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |end| end + 1);
        let event = data.len() - 1 - start;
        let kept = match cut {
            1 => 1,
            2 => event / 2,
            _ => event - 1,
        };
        Ok(fs::write(self.ledger(), &data[..start + kept])?)
    }

    fn lose_newline(&self) -> Result {
        match fs::read(self.ledger()) {
            Ok(data) => {
                let kept = data.strip_suffix(b"\n").unwrap_or(&data);
                Ok(fs::write(self.ledger(), kept)?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }
}

impl InboxDriver {
    fn world(&mut self) -> Result<&mut World> {
        self.world
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("the trace did not start with init"))
    }

    fn event(&mut self, event: &str) -> Result {
        event.clone_into(&mut self.world()?.event);
        Ok(())
    }
}

impl Driver for InboxDriver {
    type State = SpecState;

    fn step(&mut self, step: &Step) -> Result {
        switch!(step {
            init => self.world = Some(World::new()?),
            openRun => {
                self.world()?.open()?;
                self.event("open")?;
            },
            accept(key: i64) => {
                let event = match self.world()?.accept(key)? {
                    Ok(receipt) if receipt.duplicate => "duplicate",
                    Ok(_) => "accept",
                    Err(error) => {
                        let message = error.to_string();
                        anyhow::ensure!(message.contains("not running"), "{message}");
                        "rejectClosed"
                    }
                };
                self.event(event)?;
            },
            lease => {
                let leased = self.world()?.lease()?;
                self.event(if leased { "lease" } else { "noLease" })?;
            },
            noLease => {
                let leased = self.world()?.inbox()?.lease("work", DeliveryScope::Sequential);
                self.event(if leased.is_some() { "lease" } else { "noLease" })?;
            },
            ack => {
                anyhow::ensure!(self.world()?.take_lease()?.ack(), "the delivery was not recorded");
                self.event("ack")?;
            },
            release(outcome: String) => {
                let lease = self.world()?.take_lease()?;
                if outcome == "dropped" {
                    drop(lease);
                } else {
                    lease.release("retry");
                }
                self.event("release")?;
            },
            closeRun(outcome: String) => {
                self.world()?.close(&outcome)?;
                self.event(if outcome == "completed" { "completed" } else { "failedOrSuspended" })?;
            },
            expire => {
                let sessions = self.world()?.sessions();
                expire_pending(&sessions, ID, "reset to planned")?;
                self.event("expire")?;
            },
            crash => {
                self.world()?.crash()?;
                self.event("crash")?;
            },
            tornOpen(cut: usize) => {
                let world = self.world()?;
                world.open()?;
                world.tear(cut)?;
                world.crash()?;
                self.event("tornOpen")?;
            },
            tornAccept(fresh: i64, cut: usize) => {
                let world = self.world()?;
                world.accept(fresh)??;
                world.tear(cut)?;
                self.event("tornAccept")?;
            },
            tornLease(cut: usize) => {
                let world = self.world()?;
                anyhow::ensure!(world.lease()?, "nothing was leased");
                world.tear(cut)?;
                world.crash()?;
                self.event("tornLease")?;
            },
            tornAck(cut: usize) => {
                let world = self.world()?;
                anyhow::ensure!(world.take_lease()?.ack(), "the delivery was not recorded");
                world.tear(cut)?;
                world.crash()?;
                self.event("tornAck")?;
            },
            lostNewline => {
                self.world()?.lose_newline()?;
                self.event("lostNewline")?;
            },
        })
    }
}

impl State<InboxDriver> for SpecState {
    fn from_driver(driver: &InboxDriver) -> Result<Self> {
        let world = driver
            .world
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the trace did not start with init"))?;
        let ledger = summary(&world.sessions(), ID)?;
        let ids = |prefix: &str| -> Result<BTreeSet<i64>> {
            ledger
                .history
                .iter()
                .filter(|entry| entry.status.starts_with(prefix))
                .map(|entry| number(entry.id))
                .collect()
        };
        let key = |key: &str| {
            ledger
                .history
                .iter()
                .find(|entry| entry.dedupe_key.as_deref() == Some(key))
                .map_or(Ok(-1), |entry| number(entry.id))
        };
        let run_open = world.inbox.is_some();
        anyhow::ensure!(ledger.open || !run_open, "the ledger closed a live run");
        Ok(Self {
            s: Inbox {
                run_open,
                accepted: ids("")?,
                pending: ids("pending")?,
                leased: ids("leased(")?,
                delivered: ids("delivered@")?,
                expired: ids("expired(")?,
                next_id: i64::try_from(ledger.history.len())?,
                key0: key("key-0")?,
                key1: key("key-1")?,
            },
            event: world.event.clone(),
        })
    }
}

// The seed is fixed so that CI is reproducible. Change it locally to explore other traces.
#[quint_run(
    spec = "tests/formal/instruction_inbox.qnt",
    step = "replayStep",
    max_samples = 200,
    max_steps = 30,
    seed = "57"
)]
#[ignore = "requires Quint; run `bash scripts/check_instruction_inbox_specs.sh`"]
fn inbox_follows_the_instruction_inbox_specification() -> impl Driver {
    InboxDriver::default()
}
