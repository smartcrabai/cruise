//! What a workflow step remembers about its jcode conversation, so that an
//! attempt after one that may have changed something continues that
//! conversation instead of sending the original prompt again.
//!
//! The record is written beside the session state before the prompt is sent.
//! It stays until the step succeeds or a person resets or deletes the session.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::future::Future;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};

const RECORD_FILE: &str = "jcode-conversations.json";

/// The text a continued conversation receives, and nothing else.
pub(super) const CONTINUATION: &str = "[auto] The previous model request failed and is being continued. Continue the task from where you left off. Do not repeat tool calls or edits that already completed. A tool call that was interrupted may have run partly or completely, even if its result says otherwise. Check the current state before changing anything.";

/// Records written by another Cruise process are not continued.
static PROCESS: LazyLock<String> = LazyLock::new(|| uuid::Uuid::new_v4().simple().to_string());
/// Parallel children share one record file.
static FILE_LOCK: Mutex<()> = Mutex::new(());

tokio::task_local! {
    static CURRENT: Arc<StepConversation>;
}

/// Tools that cannot change anything. A custom tool is never one of these,
/// whatever its name.
const READ_ONLY_TOOLS: &[&str] = &[
    "read",
    "read_file",
    "file_read",
    "Read",
    "agentgrep",
    "grep",
    "file_grep",
    "Grep",
];
/// Tools that change files but cannot leave a command running.
const FILE_EDIT_TOOLS: &[&str] = &[
    "write",
    "write_file",
    "file_write",
    "Write",
    "edit",
    "edit_file",
    "file_edit",
    "Edit",
    "multiedit",
    "MultiEdit",
    "apply_patch",
    "patch",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct Record {
    pub(super) session_id: String,
    /// The jcode home the private session home belongs to.
    pub(super) source_home: PathBuf,
    /// The first request, to check that the saved conversation holds it.
    pub(super) prompt: String,
    /// A tool other than a reading one ran, so the request is never sent again.
    pub(super) used_effects: bool,
    /// One of those tools can start commands.
    pub(super) ran_commands: bool,
    /// Why the conversation cannot be continued.
    pub(super) blocked: Option<String>,
    /// Calls that may have started commands and have not finished.
    pub(super) open_calls: BTreeSet<String>,
    owner: String,
}

/// One step's conversation, shared by the step's attempts.
pub(crate) struct StepConversation {
    step: String,
    session: Option<String>,
    file: Option<PathBuf>,
    record: Mutex<Option<Record>>,
}

impl StepConversation {
    /// `session_dir` is where the record persists; without one it lasts as long
    /// as this value.
    pub(crate) fn open(session: Option<&str>, session_dir: Option<&Path>, step: &str) -> Arc<Self> {
        let file = session_dir
            .filter(|dir| dir.is_dir())
            .map(|dir| dir.join(RECORD_FILE));
        let saved = file.as_deref().and_then(|file| {
            let _guard = lock(&FILE_LOCK);
            load(file)
                .inspect_err(|error| {
                    eprintln!("cruise: warning: unreadable jcode conversation record: {error}");
                })
                .ok()?
                .remove(step)
        });
        let conversation = Arc::new(Self {
            step: step.to_string(),
            session: session.map(str::to_string),
            file,
            record: Mutex::new(None),
        });
        match saved {
            Some(record) if record.owner == *PROCESS => *lock(&conversation.record) = Some(record),
            Some(record) => {
                remove_home(&record);
                conversation.save(None);
            }
            None => {}
        }
        conversation
    }

    /// The conversation the next attempt has to continue.
    pub(super) fn pending(&self) -> Option<Record> {
        lock(&self.record)
            .clone()
            .filter(|record| record.used_effects)
    }

    /// Whether the original prompt must not be sent again.
    pub(crate) fn is_pending(&self) -> bool {
        self.pending().is_some()
    }

    pub(crate) fn ran_commands(&self) -> bool {
        self.pending().is_some_and(|record| record.ran_commands)
    }

    /// Remember a conversation that is about to receive the prompt.
    pub(crate) fn begin(&self, session_id: &str, source_home: &Path, prompt: &str) {
        self.update(|record| {
            *record = Some(Record {
                session_id: session_id.to_string(),
                source_home: source_home.to_path_buf(),
                prompt: prompt.to_string(),
                owner: PROCESS.clone(),
                ..Record::default()
            });
        });
    }

    /// Note a tool the model is using. A `call` that may start commands stays
    /// open until [`Self::call_finished`].
    pub(crate) fn note_tool(&self, call: &str, name: &str, custom: bool) {
        let name = name.strip_prefix("functions.").unwrap_or(name);
        if !custom && READ_ONLY_TOOLS.contains(&name) {
            return;
        }
        let commands = !custom && !FILE_EDIT_TOOLS.contains(&name);
        self.update(|record| {
            if let Some(record) = record {
                record.used_effects = true;
                record.ran_commands |= commands;
                if commands {
                    record.open_calls.insert(call.to_string());
                }
            }
        });
    }

    /// A call returned `output`. jcode also answers for a command it has only
    /// moved to the background, which leaves the call open.
    pub(super) fn call_finished(&self, call: &str, output: &str) {
        if output.contains("to background") || output.contains("in background") {
            return;
        }
        let open = lock(&self.record)
            .as_ref()
            .is_some_and(|record| record.open_calls.contains(call));
        if open {
            self.update(|record| {
                if let Some(record) = record {
                    record.open_calls.remove(call);
                }
            });
        }
    }

    /// An attempt is over. Commands of an open call cannot be traced once the
    /// runtime is gone; otherwise they were stopped along with it.
    pub(super) fn attempt_ended(&self, runtime_lost: bool) {
        let open = lock(&self.record)
            .as_ref()
            .is_some_and(|record| !record.open_calls.is_empty());
        if !open {
            return;
        }
        if runtime_lost {
            self.block(
                "a tool had not finished when jcode exited, so its commands may still be running",
            );
        } else {
            self.update(|record| {
                if let Some(record) = record {
                    record.open_calls.clear();
                }
            });
        }
    }

    /// Give up on continuing. Only a record with effects can be blocked: without
    /// them the next attempt starts over anyway.
    pub(crate) fn block(&self, reason: &str) {
        self.update(|record| {
            if let Some(record) = record.as_mut().filter(|record| record.used_effects) {
                record.blocked = Some(reason.to_string());
            }
        });
    }

    /// Forget a conversation in which nothing happened.
    pub(super) fn forget_unused(&self) {
        self.update(|record| {
            if record.as_ref().is_some_and(|record| !record.used_effects) {
                *record = None;
            }
        });
    }

    /// The error that stops the step, once the conversation cannot be continued.
    pub(crate) fn stop_error(&self) -> Option<crate::error::CruiseError> {
        let reason = self.pending()?.blocked?;
        Some(self.stopped(&reason))
    }

    /// The error for a conversation that cannot be continued for `reason`.
    pub(crate) fn stopped(&self, reason: &str) -> crate::error::CruiseError {
        let resume = self.session.as_deref().map_or_else(
            || "Check the working tree before running the workflow again.".to_string(),
            |id| format!("Check the working tree, then resume with `cruise run {id}`."),
        );
        crate::error::CruiseError::Other(format!(
            "Warning: cannot continue step '{}' in the same jcode conversation: {reason}.\nThe model may already have run tools, so the original prompt will not be sent again.\n{resume}",
            self.step
        ))
        .forbid_prompt_replay()
    }

    /// Said when the attempts are used up and the conversation is kept.
    pub(crate) fn kept_notice(&self) -> Option<String> {
        self.pending()?;
        let resume = self.session.as_deref().map_or_else(String::new, |id| {
            format!("; `cruise run {id}` continues the same jcode conversation")
        });
        Some(format!(
            "Warning: the original prompt of step '{}' will not be sent again{resume}.",
            self.step
        ))
    }

    /// The step succeeded: drop the record and the private session home.
    pub(crate) fn finish(&self) {
        let record = lock(&self.record).take();
        if let Some(record) = record {
            remove_home(&record);
            self.save(None);
        }
    }

    fn update(&self, change: impl FnOnce(&mut Option<Record>)) {
        let mut record = lock(&self.record);
        change(&mut record);
        self.save(record.as_ref());
    }

    fn save(&self, record: Option<&Record>) {
        let Some(file) = &self.file else {
            return;
        };
        let _guard = lock(&FILE_LOCK);
        let saved = load(file).and_then(|mut records| {
            let changed = match record {
                Some(record) => {
                    records.insert(self.step.clone(), record.clone());
                    true
                }
                None => records.remove(&self.step).is_some(),
            };
            if changed {
                store(file, &records)
            } else {
                Ok(())
            }
        });
        if let Err(error) = saved {
            eprintln!("cruise: warning: could not save the jcode conversation record: {error}");
        }
    }
}

/// Run `future` as an attempt of the step that owns `conversation`.
pub(crate) fn scope<F: Future>(
    conversation: Arc<StepConversation>,
    future: F,
) -> impl Future<Output = F::Output> {
    CURRENT.scope(conversation, future)
}

pub(crate) fn current() -> Option<Arc<StepConversation>> {
    CURRENT.try_with(Arc::clone).ok()
}

/// Forget every conversation of a session: it was reset, completed or deleted.
pub(crate) fn clear_session(session_dir: &Path) {
    let file = session_dir.join(RECORD_FILE);
    let _guard = lock(&FILE_LOCK);
    match load(&file) {
        Ok(records) => records.values().for_each(remove_home),
        Err(error) => {
            eprintln!("cruise: warning: unreadable jcode conversation record: {error}");
        }
    }
    if let Err(error) = fs::remove_file(&file)
        && error.kind() != io::ErrorKind::NotFound
    {
        eprintln!("cruise: warning: could not remove the jcode conversation record: {error}");
    }
}

fn remove_home(record: &Record) {
    if let Err(error) = super::cleanup_session_home_at(&record.source_home, &record.session_id) {
        eprintln!("cruise: warning: could not remove a private jcode session home: {error}");
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn load(file: &Path) -> io::Result<BTreeMap<String, Record>> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error),
    }
}

/// Replace the file atomically; it holds prompts, so only the owner reads it.
fn store(file: &Path, records: &BTreeMap<String, Record>) -> io::Result<()> {
    let temporary = file.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = fs::File::create_new(&temporary).and_then(|mut new| {
        super::set_private_file(&temporary)?;
        new.write_all(&serde_json::to_vec(records).map_err(io::Error::other)?)?;
        new.sync_all()?;
        fs::rename(&temporary, file)
    });
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests;
