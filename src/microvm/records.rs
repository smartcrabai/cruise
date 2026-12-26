//! The bridge's record of which tool calls passed through it.
//!
//! Comparing it with the SDK's tool events finds a tool that ran elsewhere
//! after the fact. It does not prevent one.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;

/// Tells the bridge where to create its record file. Never passed to the guest.
pub(crate) const RECORDS_ENV: &str = "CRUISE_MICROVM_BRIDGE_RECORDS";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    /// Sent to the guest. Its work may still be running.
    Forwarded,
    /// Answered after the guest agent confirmed that no work is left.
    Finished,
    /// Refused before anything reached the guest.
    Refused,
}

#[derive(Serialize, Deserialize)]
struct Record {
    tool_call_id: String,
    state: State,
}

pub(super) struct Recorder(Option<File>);

impl Recorder {
    /// Fails when the file exists: jcode restarts a lost worker for its next
    /// call, and one attempt must not continue in a second guest.
    pub(super) fn from_env() -> io::Result<Self> {
        std::env::var_os(RECORDS_ENV)
            .map(|path| Self::create(Path::new(&path)))
            .transpose()
            .map(Self)
    }

    fn create(path: &Path) -> io::Result<File> {
        OpenOptions::new().append(true).create_new(true).open(path)
    }

    pub(super) fn record(&mut self, tool_call_id: &str, state: State) -> io::Result<()> {
        let Some(file) = &mut self.0 else {
            return Ok(());
        };
        let mut line = serde_json::to_vec(&Record {
            tool_call_id: tool_call_id.to_owned(),
            state,
        })?;
        line.push(b'\n');
        file.write_all(&line)
    }
}

/// The last state of every recorded call. No file means the bridge never ran.
pub(crate) fn read(path: &Path) -> io::Result<HashMap<String, State>> {
    let lines = match std::fs::read_to_string(path) {
        Ok(lines) => lines,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(error) => return Err(error),
    };
    lines
        .lines()
        .map(|line| {
            let record: Record = serde_json::from_str(line)?;
            Ok((record.tool_call_id, record.state))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_keep_the_last_state_and_allow_only_one_bridge() -> io::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("records");
        assert!(read(&path)?.is_empty());
        let mut recorder = Recorder(Some(Recorder::create(&path)?));
        recorder.record("one\n", State::Forwarded)?;
        recorder.record("two", State::Refused)?;
        recorder.record("one\n", State::Finished)?;
        let expected = [("one\n", State::Finished), ("two", State::Refused)];
        assert_eq!(
            read(&path)?,
            expected.map(|(id, state)| (id.to_owned(), state)).into()
        );
        assert!(Recorder::create(&path).is_err());
        Ok(())
    }
}
