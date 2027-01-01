//! Host-side launch ledger. One JSON record per launch, plus one lock file per
//! launch. A process may write a record only while it holds that launch's lock,
//! and every write is checked against the stored revision and refused once the
//! stored record is closed. Each state change is persisted before the controller
//! call it authorizes.

use fs2::FileExt as _;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The format version written into every record. Other versions are refused.
pub const SCHEMA: u32 = 1;
/// The longest lifetime a launch may request (DESIGN §4.1).
pub const MAX_LIFETIME_CAP_SECS: u64 = 28_800;
/// A launch is cut short this long before its maximum lifetime (DESIGN §4.2).
pub const CUTOFF_BEFORE_MAX_LIFETIME_SECS: u64 = 600;
/// Extra time after the maximum lifetime before an overdue launch is flagged.
pub const CONFIRM_MARGIN_SECS: u64 = 300;

/// Launch states. The names are the on-disk values and the Quint model's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchState {
    Intent,
    Launching,
    Accepted,
    Rejected,
    Unknown,
    Verified,
    InputOk,
    Executing,
    WorkflowDone,
    Collected,
    Terminating,
    Terminated,
    Failed,
    Interrupted,
    ClosedUnconfirmed,
    /// An operator released an open record whose identity or termination can
    /// never be confirmed. The VM is not known to be terminated.
    OperatorClosed,
}

impl LaunchState {
    /// Whether the driver may still change the record. Closed records never change.
    #[must_use]
    pub fn is_open(self) -> bool {
        !matches!(
            self,
            Self::Rejected
                | Self::Terminated
                | Self::Failed
                | Self::Interrupted
                | Self::ClosedUnconfirmed
                | Self::OperatorClosed
        )
    }

    /// Whether a record in this state names the VM it created.
    #[must_use]
    pub fn holds_vm(self) -> bool {
        matches!(
            self,
            Self::Accepted
                | Self::Verified
                | Self::InputOk
                | Self::Executing
                | Self::WorkflowDone
                | Self::Collected
                | Self::Terminating
                | Self::Terminated
                | Self::Failed
                | Self::Interrupted
        )
    }
}

/// Why a launch failed, or why it is on a failure path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum FailureReason {
    /// The controller refused the launch definitively. No VM exists.
    Rejected { detail: String },
    /// An unknown launch response was resolved by finding our VM by nonce.
    LaunchUnknownRecovered,
    /// The VM returned by launch did not prove the nonce we sent.
    IdentityMismatch,
    /// The workflow was abandoned before it finished.
    Interrupted {
        /// Why the interruption happened. Empty on records written before the
        /// reason was recorded.
        #[serde(default)]
        detail: String,
    },
    /// The workflow ended, but its results could not be collected.
    CollectFailed { detail: String },
    /// No VM was ever identified, so the launch closed without termination proof.
    Unconfirmed,
    /// An operator released the record. Termination of any VM it names is not confirmed.
    OperatorClosed { detail: String },
}

/// One persisted launch record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ledger {
    pub schema: u32,
    /// Incremented by every successful write. A write must name the revision it replaces.
    pub revision: u64,
    pub launch_id: String,
    pub session: String,
    pub state: LaunchState,
    /// Sent to the controller as the idempotency token; always equal to `launch_id`.
    pub idempotency_token: String,
    /// Random value the VM must prove through its identity probe.
    pub nonce: String,
    pub image: String,
    /// Opaque at this stage; the workspace layer fills these in later.
    pub base_commit: String,
    pub base_tree: String,
    /// The hard lifetime limit sent to the controller.
    pub max_lifetime_secs: u64,
    pub created_at: u64,
    pub updated_at: u64,
    /// Set when the launch is first persisted as `launching`.
    pub launch_started_at: Option<u64>,
    pub vm_id: Option<String>,
    pub failure: Option<FailureReason>,
    /// The identity or the termination is unresolved. An unproven launch is
    /// flagged until its deadline. Past the deadline a flag means a VM that may
    /// be ours could still run. A proven launch is flagged while its termination
    /// is overdue, and it stays open until that termination is confirmed.
    pub unconfirmed: bool,
    /// The VM answered with our nonce. Until this is set, the VM may not be ours.
    pub identity_proven: bool,
    /// The recorded VM's termination was confirmed by a `get`. Persisted before
    /// local cleanup, so a later pass never depends on the controller still knowing the VM.
    pub vm_terminated: bool,
    /// Placeholder for per-host egress refusal counts.
    pub egress_refusals: BTreeMap<String, u64>,
}

/// Parameters for a new intent, validated by [`LedgerStore::create_intent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIntent {
    pub session: String,
    pub image: String,
    pub base_commit: String,
    pub base_tree: String,
    pub max_lifetime_secs: u64,
}

/// Host-wide limits applied when an intent is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_concurrent: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_concurrent: 2 }
    }
}

impl Ledger {
    /// The instant after which an unconfirmed launch is flagged.
    #[must_use]
    pub fn deadline(&self) -> Option<u64> {
        self.launch_started_at
            .map(|start| start + self.max_lifetime_secs + CONFIRM_MARGIN_SECS)
    }

    /// The instant after which a running launch is cut short.
    #[must_use]
    pub fn cutoff(&self) -> Option<u64> {
        self.launch_started_at
            .map(|start| start + self.max_lifetime_secs - CUTOFF_BEFORE_MAX_LIFETIME_SECS)
    }

    /// Checks everything a reader depends on. `stem` is the file name without
    /// `.json`, which must equal the launch id.
    fn validate(&self, stem: &str) -> Result<(), &'static str> {
        if self.schema != SCHEMA {
            return Err("unsupported schema version");
        }
        if self.launch_id != stem {
            return Err("file name does not match the launch id");
        }
        if self.idempotency_token != self.launch_id {
            return Err("idempotency token differs from the launch id");
        }
        if self.revision == 0 {
            return Err("revision must be at least 1");
        }
        if !(CUTOFF_BEFORE_MAX_LIFETIME_SECS + 1..=MAX_LIFETIME_CAP_SECS)
            .contains(&self.max_lifetime_secs)
        {
            return Err("max lifetime is out of range");
        }
        // An operator may close a record that never started.
        if self.state != LaunchState::OperatorClosed
            && (self.state == LaunchState::Intent) != self.launch_started_at.is_none()
        {
            return Err("launch start does not match the state");
        }
        // An operator-closed record keeps the VM id it had, if any, so the
        // operator can still see which VM may be running.
        if self.state != LaunchState::OperatorClosed
            && self.state.holds_vm() != self.vm_id.is_some()
        {
            return Err("VM id does not match the state");
        }
        if self.unconfirmed
            && !matches!(
                self.state,
                LaunchState::Terminating | LaunchState::Failed | LaunchState::OperatorClosed
            )
        {
            return Err("unconfirmed flag outside terminating, failed or operator-closed");
        }
        if (self.identity_proven || self.vm_terminated) && self.vm_id.is_none() {
            return Err("identity or termination is recorded without a VM id");
        }
        let past_proof = matches!(
            self.state,
            LaunchState::Verified
                | LaunchState::InputOk
                | LaunchState::Executing
                | LaunchState::WorkflowDone
                | LaunchState::Collected
                | LaunchState::Terminated
        );
        if past_proof && !self.identity_proven {
            return Err("a launch past verification has no proven identity");
        }
        if self.state == LaunchState::Terminated && !self.vm_terminated {
            return Err("a launch closed as terminated has no recorded termination");
        }
        let failure_ok = match self.state {
            LaunchState::Rejected => matches!(self.failure, Some(FailureReason::Rejected { .. })),
            LaunchState::ClosedUnconfirmed => self.failure == Some(FailureReason::Unconfirmed),
            LaunchState::Interrupted => {
                matches!(self.failure, Some(FailureReason::Interrupted { .. })) && !self.unconfirmed
            }
            LaunchState::Terminated => self.failure.is_none() && !self.unconfirmed,
            LaunchState::Failed => self.failure.is_some() || self.unconfirmed,
            _ => true,
        };
        if !failure_ok {
            return Err("failure reason does not match the state");
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("ledger I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("ledger {path} is not valid JSON: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("ledger {path} is invalid: {reason}")]
    Invalid { path: PathBuf, reason: &'static str },
    #[error("ledger {launch_id} is {state:?} and cannot change")]
    Closed {
        launch_id: String,
        state: LaunchState,
    },
    #[error("ledger {launch_id} is at revision {stored}, a write named {attempted}")]
    Conflict {
        launch_id: String,
        stored: u64,
        attempted: u64,
    },
    #[error("ledger {launch_id} is {found:?}, expected {expected:?}")]
    UnexpectedState {
        launch_id: String,
        expected: LaunchState,
        found: LaunchState,
    },
    #[error("ledger {0} has no VM id")]
    MissingVm(String),
}

#[derive(Debug, thiserror::Error)]
pub enum IntentError {
    #[error("session {session} already has an open launch {launch_id}")]
    SessionBusy { session: String, launch_id: String },
    #[error("{open} launches are open, at the limit of {limit}")]
    AtLimit { open: usize, limit: usize },
    #[error("invalid intent: {0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Ledger(#[from] LedgerError),
}

/// A record that could not be read, with the path that holds it.
#[derive(Debug)]
pub struct Fault {
    pub path: PathBuf,
    pub error: LedgerError,
}

/// Every readable record, plus the files that could not be read.
#[derive(Debug)]
pub struct Scan {
    pub ledgers: Vec<Ledger>,
    pub faults: Vec<Fault>,
}

/// Directory of ledgers under `<state_root>/microvm`.
#[derive(Debug, Clone)]
pub struct LedgerStore {
    dir: PathBuf,
    /// Test seam: the next directory sync fails after its rename has happened.
    fail_sync: Arc<AtomicBool>,
}

/// A launch this process owns: its record and the exclusive lock on it. The
/// lock is taken before the record becomes visible and is released when this
/// value is dropped, including when the driver is torn down mid-await.
#[derive(Debug)]
pub struct Launch {
    store: LedgerStore,
    _lock: File,
    ledger: Ledger,
    /// A cleanup failure from the last pass. Not persisted: it is for the report.
    blocked: Option<String>,
    /// The workload's start hook succeeded in this process. Not persisted: a
    /// record that says executing without it is wound down, never polled.
    pub(crate) started: bool,
}

impl Launch {
    #[must_use]
    pub fn ledger(&self) -> &Ledger {
        &self.ledger
    }

    /// Why the last pass could not finish local cleanup, if it could not.
    #[must_use]
    pub fn blocked_by(&self) -> Option<&str> {
        self.blocked.as_deref()
    }

    pub(crate) fn set_blocked(&mut self, detail: Option<String>) {
        self.blocked = detail;
    }

    /// Persist `next` as this launch's record. A failed write can still have
    /// reached the disk (the rename happens before the directory sync), so the
    /// record is reloaded under the lock. Memory then matches what is stored, and
    /// a retry runs against the current revision.
    pub(crate) fn commit(&mut self, next: Ledger) -> Result<(), LedgerError> {
        match self.store.persist(next) {
            Ok(stored) => {
                self.ledger = stored;
                Ok(())
            }
            Err(error) => {
                if let Ok(current) = self.store.load(&self.ledger.launch_id) {
                    self.ledger = current;
                }
                Err(error)
            }
        }
    }
}

const INTENT_LOCK: &str = ".intent.lock";

fn lock_name(launch_id: &str) -> String {
    format!("{launch_id}.lock")
}

fn decode(path: &Path, bytes: &[u8], stem: &str) -> Result<Ledger, LedgerError> {
    let ledger: Ledger = serde_json::from_slice(bytes).map_err(|source| LedgerError::Parse {
        path: path.to_path_buf(),
        source,
    })?;
    ledger
        .validate(stem)
        .map_err(|reason| LedgerError::Invalid {
            path: path.to_path_buf(),
            reason,
        })?;
    Ok(ledger)
}

impl LedgerStore {
    /// Open (creating if needed) the ledger directory under `state_root`. Every
    /// directory this creates is fsynced into its parent, so the record of a
    /// launch cannot vanish on power loss.
    ///
    /// # Errors
    ///
    /// Returns an error if a directory cannot be created or synced.
    pub fn open(state_root: &Path) -> io::Result<Self> {
        let dir = state_root.join("microvm");
        ensure_durable_dir(&dir)?;
        Ok(Self {
            dir,
            fail_sync: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Open the production ledger directory, `$XDG_STATE_HOME/cruise/microvm`.
    ///
    /// # Errors
    ///
    /// Returns an error if the state directory cannot be determined or created.
    pub fn open_default() -> Result<Self, LedgerError> {
        let root = crate::paths::state_dir().map_err(io::Error::other)?;
        Ok(Self::open(&root)?)
    }

    /// Test seam: make the next commit fail at its directory sync, after the
    /// rename has already replaced the record.
    pub fn fail_next_directory_sync(&self) {
        self.fail_sync.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path_of(&self, launch_id: &str) -> PathBuf {
        self.dir.join(format!("{launch_id}.json"))
    }

    /// Read every record. A file that cannot be read or validated is reported
    /// in `faults` and does not hide the others. Only a failure to list the
    /// directory is an error.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory cannot be read.
    pub fn scan(&self) -> Result<Scan, LedgerError> {
        let mut ledgers = Vec::new();
        let mut faults = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                faults.push(Fault {
                    error: LedgerError::Invalid {
                        path: path.clone(),
                        reason: "file name is not UTF-8",
                    },
                    path,
                });
                continue;
            };
            let stem = stem.to_owned();
            match std::fs::read(&path)
                .map_err(LedgerError::from)
                .and_then(|bytes| decode(&path, &bytes, &stem))
            {
                Ok(ledger) => ledgers.push(ledger),
                Err(error) => faults.push(Fault { path, error }),
            }
        }
        ledgers.sort_by(|a, b| a.launch_id.cmp(&b.launch_id));
        Ok(Scan { ledgers, faults })
    }

    /// Every record, failing if any file is unreadable. Intent creation uses
    /// this, so it refuses to proceed while the store is damaged.
    ///
    /// # Errors
    ///
    /// Returns the first fault, or an error if the directory cannot be read.
    pub fn list(&self) -> Result<Vec<Ledger>, LedgerError> {
        let scan = self.scan()?;
        if let Some(fault) = scan.faults.into_iter().next() {
            return Err(fault.error);
        }
        Ok(scan.ledgers)
    }

    /// Load one record.
    ///
    /// # Errors
    ///
    /// Returns an error if the record is missing, unreadable, or invalid.
    pub fn load(&self, launch_id: &str) -> Result<Ledger, LedgerError> {
        let path = self.path_of(launch_id);
        let bytes = std::fs::read(&path)?;
        decode(&path, &bytes, launch_id)
    }

    /// Take the launch's lock and load its record. `Ok(None)` means another
    /// live process holds the lock, so the launch is left to that driver.
    ///
    /// # Errors
    ///
    /// Returns an error if the lock file or record cannot be opened or read.
    pub fn claim(&self, launch_id: &str) -> Result<Option<Launch>, LedgerError> {
        let lock = self.open_lock_file(&lock_name(launch_id))?;
        match lock.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        }
        let ledger = self.load(launch_id)?;
        Ok(Some(Launch {
            store: self.clone(),
            _lock: lock,
            ledger,
            blocked: None,
            started: false,
        }))
    }

    /// Write `next` in place of the stored record. It is refused if the stored
    /// record is closed, if `next.revision` is not the stored revision, or if
    /// `next` is invalid. On success the returned record carries the new revision.
    ///
    /// Callers hold the launch lock. The revision check still catches a stale
    /// copy written by a process that does not.
    ///
    /// # Errors
    ///
    /// Returns [`LedgerError::Closed`] or [`LedgerError::Conflict`] when the write
    /// would be unsafe, [`LedgerError::Invalid`] for a bad record, or an I/O error.
    pub fn persist(&self, mut next: Ledger) -> Result<Ledger, LedgerError> {
        let path = self.path_of(&next.launch_id);
        let stored = match std::fs::read(&path) {
            Ok(bytes) => {
                let current = decode(&path, &bytes, &next.launch_id)?;
                if !current.state.is_open() {
                    return Err(LedgerError::Closed {
                        launch_id: next.launch_id.clone(),
                        state: current.state,
                    });
                }
                current.revision
            }
            Err(error) if error.kind() == ErrorKind::NotFound => 0,
            Err(error) => return Err(error.into()),
        };
        if next.revision != stored {
            return Err(LedgerError::Conflict {
                launch_id: next.launch_id.clone(),
                stored,
                attempted: next.revision,
            });
        }
        next.revision = stored + 1;
        next.validate(&next.launch_id)
            .map_err(|reason| LedgerError::Invalid {
                path: path.clone(),
                reason,
            })?;
        let bytes = serde_json::to_vec_pretty(&next).map_err(io::Error::other)?;
        write_atomically(&self.dir, &path, &bytes, &self.fail_sync)?;
        Ok(next)
    }

    /// Create a new intent in state `intent`, holding its launch lock. The
    /// host-wide limit and the one-open-launch-per-session rule are checked
    /// under an exclusive intent lock. The lock file exists before the record
    /// does, so no other process can claim the launch in between.
    ///
    /// # Errors
    ///
    /// Returns [`IntentError::SessionBusy`] or [`IntentError::AtLimit`] when the
    /// intent must not be created, [`IntentError::Invalid`] for parameters
    /// outside the allowed range, and a ledger error if the store is damaged.
    pub fn create_intent(
        &self,
        intent: &NewIntent,
        limits: Limits,
        now: u64,
    ) -> Result<Launch, IntentError> {
        validate_intent(intent)?;
        let intent_lock = self.lock_file(INTENT_LOCK).map_err(LedgerError::from)?;
        let open: Vec<Ledger> = self
            .list()?
            .into_iter()
            .filter(|ledger| ledger.state.is_open())
            .collect();
        if let Some(existing) = open.iter().find(|ledger| ledger.session == intent.session) {
            return Err(IntentError::SessionBusy {
                session: intent.session.clone(),
                launch_id: existing.launch_id.clone(),
            });
        }
        if open.len() >= limits.max_concurrent {
            return Err(IntentError::AtLimit {
                open: open.len(),
                limit: limits.max_concurrent,
            });
        }
        let launch_id = uuid::Uuid::new_v4().to_string();
        let lock = self
            .lock_file(&lock_name(&launch_id))
            .map_err(LedgerError::from)?;
        let ledger = Ledger {
            schema: SCHEMA,
            revision: 0,
            idempotency_token: launch_id.clone(),
            nonce: uuid::Uuid::new_v4().to_string(),
            launch_id,
            session: intent.session.clone(),
            state: LaunchState::Intent,
            image: intent.image.clone(),
            base_commit: intent.base_commit.clone(),
            base_tree: intent.base_tree.clone(),
            max_lifetime_secs: intent.max_lifetime_secs,
            created_at: now,
            updated_at: now,
            launch_started_at: None,
            vm_id: None,
            failure: None,
            unconfirmed: false,
            identity_proven: false,
            vm_terminated: false,
            egress_refusals: BTreeMap::new(),
        };
        let stored = self.persist(ledger)?;
        drop(intent_lock);
        Ok(Launch {
            store: self.clone(),
            _lock: lock,
            ledger: stored,
            blocked: None,
            started: false,
        })
    }

    /// Operator release valve: close an open record with no termination proof.
    /// The record keeps the VM id it had, so the operator can still see which
    /// VM may be running; nothing here claims the VM is terminated. `Ok(None)`
    /// means a live driver holds the lock and owns the launch.
    ///
    /// # Errors
    ///
    /// Returns [`LedgerError::Closed`] if the record is already closed, or a
    /// ledger error if the store is damaged.
    pub fn operator_close(
        &self,
        launch_id: &str,
        detail: &str,
        now: u64,
    ) -> Result<Option<Ledger>, LedgerError> {
        let Some(mut launch) = self.claim(launch_id)? else {
            return Ok(None);
        };
        if !launch.ledger.state.is_open() {
            return Err(LedgerError::Closed {
                launch_id: launch_id.to_owned(),
                state: launch.ledger.state,
            });
        }
        let mut next = launch.ledger.clone();
        next.state = LaunchState::OperatorClosed;
        next.failure = Some(FailureReason::OperatorClosed {
            detail: detail.to_owned(),
        });
        next.unconfirmed = next.vm_id.is_some() && !next.vm_terminated;
        next.updated_at = now;
        launch.commit(next)?;
        Ok(Some(launch.ledger.clone()))
    }

    /// Open or create a lock file without locking it.
    fn open_lock_file(&self, name: &str) -> io::Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join(name))
    }

    /// Serializes the monthly budget check with the intent it admits.
    pub(crate) fn lock_budget(&self) -> io::Result<File> {
        self.lock_file("budget.lock")
    }

    /// Open or create a lock file and take it exclusively, blocking if needed.
    fn lock_file(&self, name: &str) -> io::Result<File> {
        let file = self.open_lock_file(name)?;
        file.lock_exclusive()?;
        Ok(file)
    }
}

fn validate_intent(intent: &NewIntent) -> Result<(), IntentError> {
    if intent.session.is_empty() {
        return Err(IntentError::Invalid("session is empty"));
    }
    if intent.image.is_empty() {
        return Err(IntentError::Invalid("image is empty"));
    }
    if !(CUTOFF_BEFORE_MAX_LIFETIME_SECS + 1..=MAX_LIFETIME_CAP_SECS)
        .contains(&intent.max_lifetime_secs)
    {
        return Err(IntentError::Invalid(
            "max lifetime must be above the cut-off margin and at most 28800 seconds",
        ));
    }
    Ok(())
}

/// Replace `dest` with `bytes` so that readers see either the old or the new
/// record, and the rename is durable once this returns.
fn write_atomically(
    dir: &Path,
    dest: &Path,
    bytes: &[u8],
    fail_sync: &AtomicBool,
) -> io::Result<()> {
    let temp = dir.join(format!(".ledger-{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, dest)?;
        if fail_sync.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("injected directory sync failure"));
        }
        sync_directory(dir)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Create `path` and any missing parents. Each directory created is fsynced
/// into its parent before this returns.
fn ensure_durable_dir(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        ensure_durable_dir(parent)?;
    }
    match std::fs::create_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists && path.is_dir() => return Ok(()),
        Err(error) => return Err(error),
    }
    if let Some(parent) = path.parent() {
        sync_directory(parent)?;
    }
    Ok(())
}

fn sync_directory(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn intent() -> NewIntent {
        NewIntent {
            session: "session-a".into(),
            image: "image".into(),
            base_commit: "commit".into(),
            base_tree: "tree".into(),
            max_lifetime_secs: 3600,
        }
    }

    #[test]
    fn a_new_launch_leaves_only_its_record_and_lock_files_behind() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("tempdir");
        };
        let Ok(store) = LedgerStore::open(dir.path()) else {
            panic!("open store");
        };
        let Ok(launch) = store.create_intent(&intent(), Limits::default(), 42) else {
            panic!("intent");
        };
        let Ok(entries) = std::fs::read_dir(store.dir()) else {
            panic!("read dir");
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        let launch_id = &launch.ledger().launch_id;
        let mut expected = vec![
            ".intent.lock".to_string(),
            format!("{launch_id}.json"),
            format!("{launch_id}.lock"),
        ];
        expected.sort();
        assert_eq!(names, expected);
        assert!(matches!(store.load(launch_id), Ok(loaded) if loaded == *launch.ledger()));
    }

    #[test]
    fn a_malformed_record_is_reported_as_a_fault_and_not_skipped() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("tempdir");
        };
        let Ok(store) = LedgerStore::open(dir.path()) else {
            panic!("open store");
        };
        let written = std::fs::write(store.dir().join("broken.json"), b"{ not json");
        assert!(written.is_ok());
        let Ok(scan) = store.scan() else {
            panic!("scan");
        };
        assert_eq!(scan.ledgers.len(), 0);
        assert_eq!(scan.faults.len(), 1);
        assert!(matches!(store.list(), Err(LedgerError::Parse { .. })));
    }

    #[test]
    fn an_operator_close_releases_a_record_once() {
        let Ok(dir) = tempfile::tempdir() else {
            panic!("tempdir");
        };
        let Ok(store) = LedgerStore::open(dir.path()) else {
            panic!("open store");
        };
        let Ok(launch) = store.create_intent(&intent(), Limits::default(), 42) else {
            panic!("intent");
        };
        let launch_id = launch.ledger().launch_id.clone();
        // The driver's lock must be released before an operator can claim the record.
        drop(launch);
        let Ok(Some(closed)) = store.operator_close(&launch_id, "released by test", 50) else {
            panic!("operator close");
        };
        assert_eq!(closed.state, LaunchState::OperatorClosed);
        assert_eq!(
            closed.failure,
            Some(FailureReason::OperatorClosed {
                detail: "released by test".into()
            })
        );
        assert!(
            !closed.vm_terminated,
            "an operator close never claims termination"
        );
        assert!(matches!(
            store.operator_close(&launch_id, "again", 51),
            Err(LedgerError::Closed { .. })
        ));
    }
}
