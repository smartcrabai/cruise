//! Reads of a session that the caller knows was saved. One failed read does not show that
//! the session is lost, so it is repeated a bounded number of times, and every failure is
//! logged with what the filesystem looked like right after it.

use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::error::CruiseError;
use crate::session::{SessionManager, SessionState, StateReadError};

/// Pauses between the reads: five reads within about 750 ms.
const DELAYS: [Duration; 4] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
];
const LISTED_ENTRIES: usize = 20;

pub(crate) enum Read {
    Loaded(Box<SessionState>),
    /// Read again after this pause.
    Retry(Duration),
    Failed(CruiseError),
}

/// The reads of one session for one operation. The caller waits between them, so that it
/// can release its locks.
pub(crate) struct Reads<'a> {
    manager: &'a SessionManager,
    id: &'a str,
    operation: &'a str,
    started: Instant,
    failed: usize,
}

impl<'a> Reads<'a> {
    pub(crate) fn new(manager: &'a SessionManager, id: &'a str, operation: &'a str) -> Self {
        Self {
            manager,
            id,
            operation,
            started: Instant::now(),
            failed: 0,
        }
    }

    pub(crate) fn read(&mut self) -> Read {
        let error = match self.manager.read_state(self.id) {
            Ok((state, _)) => {
                if self.failed > 0 {
                    self.log(&format!(
                        "read {} succeeded after {} ms",
                        self.failed + 1,
                        self.started.elapsed().as_millis()
                    ));
                }
                return Read::Loaded(Box::new(state));
            }
            Err(StateReadError::InvalidId(error)) => return Read::Failed(error),
            Err(error) => error,
        };
        self.failed += 1;
        self.log(&format!(
            "read {} of {} failed: {}. Right after it: {}",
            self.failed,
            self.manager.state_path(self.id).display(),
            describe(&error),
            self.surroundings()
        ));
        match DELAYS.get(self.failed - 1) {
            Some(delay) => Read::Retry(*delay),
            None => Read::Failed(self.failure(error)),
        }
    }

    fn log(&self, message: &str) {
        eprintln!(
            "{} [PID {}] warning: session {} while {}: {message}",
            crate::session::current_iso8601(),
            std::process::id(),
            self.id,
            self.operation
        );
    }

    /// What tells a lost session, an unfinished save and a wrong session root apart.
    fn surroundings(&self) -> String {
        let path = self.manager.state_path(self.id);
        let sessions = self.manager.sessions_dir();
        let directory = sessions.join(self.id);
        format!(
            "state.json {}, session directory {}{}, sessions directory {}",
            presence(&path),
            presence(&directory),
            entries(&directory),
            presence(&sessions)
        )
    }

    /// Keeps the variant and the beginning of the text that a single failed load has.
    fn failure(&self, error: StateReadError) -> CruiseError {
        let directory = self.manager.sessions_dir().join(self.id);
        let reads = format!(
            "{} reads of {} within {} ms while {}, last error: {}",
            self.failed,
            directory.join("state.json").display(),
            self.started.elapsed().as_millis(),
            self.operation,
            describe(&error)
        );
        match error {
            StateReadError::Io(io) if io.kind() == ErrorKind::NotFound => {
                let finding = match presence(&directory).as_str() {
                    "missing" => "The session is gone: its directory does not exist".to_owned(),
                    "exists" => {
                        "Its directory exists, but state.json could not be found".to_owned()
                    }
                    other => format!("Its directory is {other}"),
                };
                CruiseError::SessionNotFound(format!("{}. {finding} ({reads})", self.id))
            }
            StateReadError::InvalidId(error) => error,
            error => match error.into_error(self.id) {
                CruiseError::SessionError(message) => {
                    CruiseError::SessionError(format!("{message} ({reads})"))
                }
                error => error,
            },
        }
    }
}

fn describe(error: &StateReadError) -> String {
    match error {
        StateReadError::InvalidId(error) => error.to_string(),
        StateReadError::Io(error) => format!("{:?}, {error}", error.kind()),
        StateReadError::Parse(error) => format!("invalid JSON, {error}"),
    }
}

fn presence(path: &Path) -> String {
    match std::fs::symlink_metadata(path) {
        Ok(_) => "exists".into(),
        Err(error) if error.kind() == ErrorKind::NotFound => "missing".into(),
        Err(error) => format!("unreadable ({error})"),
    }
}

fn entries(directory: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return String::new();
    };
    let mut names: Vec<_> = entries
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let more = names.len().saturating_sub(LISTED_ENTRIES);
    names.truncate(LISTED_ENTRIES);
    if more > 0 {
        names.push(format!("{more} more"));
    }
    format!(" with [{}]", names.join(", "))
}

impl SessionManager {
    /// [`Self::load`] for a session that is known to have been saved. Blocks between the
    /// reads.
    pub(crate) fn load_saved(
        &self,
        id: &str,
        operation: &str,
    ) -> crate::error::Result<SessionState> {
        self.load_saved_with(id, operation, std::thread::sleep)
    }

    fn load_saved_with(
        &self,
        id: &str,
        operation: &str,
        mut wait: impl FnMut(Duration),
    ) -> crate::error::Result<SessionState> {
        let mut reads = Reads::new(self, id, operation);
        loop {
            match reads.read() {
                Read::Loaded(state) => return Ok(*state),
                Read::Retry(delay) => wait(delay),
                Read::Failed(error) => return Err(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_config::SessionConfigRef;

    fn saved() -> (tempfile::TempDir, SessionManager) {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let manager = SessionManager::new(dir.path().to_path_buf());
        let state = SessionState::new(
            "child".into(),
            dir.path().to_path_buf(),
            SessionConfigRef::InlineSnapshot,
            "input".into(),
        );
        manager.create(&state).unwrap_or_else(|e| panic!("{e}"));
        (dir, manager)
    }

    #[test]
    fn a_state_that_is_missing_once_is_read_again() {
        let (_dir, manager) = saved();
        let path = manager.state_path("child");
        let hidden = path.with_extension("hidden");
        std::fs::rename(&path, &hidden).unwrap_or_else(|e| panic!("{e}"));
        let mut waits = Vec::new();
        let state = manager
            .load_saved_with("child", "testing", |delay| {
                waits.push(delay);
                std::fs::rename(&hidden, &path).unwrap_or_else(|e| panic!("{e}"));
            })
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(state.id, "child");
        assert_eq!(waits, DELAYS[..1]);
    }

    #[test]
    fn a_lasting_failure_is_bounded_and_says_what_is_missing() {
        let (_dir, manager) = saved();
        let directory = manager.sessions_dir().join("child");
        let read = || {
            let mut waits = Vec::new();
            let error = manager
                .load_saved_with("child", "testing", |delay| waits.push(delay))
                .err()
                .unwrap_or_else(|| panic!("the read must fail"));
            assert_eq!(waits, DELAYS);
            error
        };

        std::fs::write(directory.join("state.json"), "{").unwrap_or_else(|e| panic!("{e}"));
        let error = read();
        assert!(matches!(error, CruiseError::SessionError(_)), "{error}");
        assert!(error.to_string().contains("failed to parse session child"));

        std::fs::remove_file(directory.join("state.json")).unwrap_or_else(|e| panic!("{e}"));
        let error = read();
        assert!(matches!(error, CruiseError::SessionNotFound(_)), "{error}");
        let text = error.to_string();
        assert!(
            text.starts_with("session not found: child. Its directory exists"),
            "{text}"
        );
        for part in ["5 reads", "NotFound", "while testing", "state.json"] {
            assert!(text.contains(part), "{part}: {text}");
        }

        std::fs::remove_dir_all(&directory).unwrap_or_else(|e| panic!("{e}"));
        let text = read().to_string();
        assert!(
            text.starts_with("session not found: child. The session is gone"),
            "{text}"
        );
    }

    #[test]
    fn the_log_shows_the_files_next_to_a_missing_state() {
        let (_dir, manager) = saved();
        let directory = manager.sessions_dir().join("child");
        std::fs::rename(directory.join("state.json"), directory.join(".state.1.tmp"))
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(
            Reads::new(&manager, "child", "testing").surroundings(),
            "state.json missing, session directory exists with [.state.1.tmp], sessions directory exists"
        );
        assert_eq!(
            Reads::new(&manager, "other", "testing").surroundings(),
            "state.json missing, session directory missing, sessions directory exists"
        );
    }
}
