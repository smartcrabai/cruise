//! Minimal JSON-RPC 2.0 connection over newline-delimited streams, as used by
//! the Agent Client Protocol stdio transport.
//!
//! One reader thread parses frames and forwards every inbound message —
//! responses, notifications, and agent-to-client requests — through a single
//! channel, so the runner can drive the whole session from one event loop.
//! Stray diagnostic lines are ignored. Unrecognized frame-shaped lines are
//! reported as unknown without aborting the turn, so they cannot prove it quiet.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{Value, json};

/// JSON-RPC "method not found".
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;

/// One inbound message.
#[derive(Debug)]
pub(crate) enum Incoming {
    Response {
        id: u64,
        result: Result<Value, RpcError>,
    },
    Notification {
        method: String,
        params: Value,
    },
    StopReport(StopReport),
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// A frame-shaped line that could not be classified as an RPC message.
    Unknown,
    /// The peer closed its output stream.
    Closed,
}

/// Three independent counters: true is exactly zero, false is nonzero, and
/// None means the counter was missing or not a JSON number.
#[derive(Debug)]
pub(crate) struct StopReport {
    pub(crate) session_id: Option<String>,
    pub(crate) counts: [Option<bool>; 3],
}

impl StopReport {
    /// Counters are read from their own tokens directly under `params.stats`,
    /// because `serde_json` rounds `1e-9999999999` to `0.0`.
    fn parse(params: &Value, line: &str) -> Self {
        #[derive(Deserialize)]
        struct Frame<'a> {
            #[serde(borrow)]
            params: Params<'a>,
        }
        #[derive(Deserialize)]
        struct Params<'a> {
            #[serde(borrow)]
            stats: HashMap<String, &'a RawValue>,
        }
        let stats = serde_json::from_str::<Frame<'_>>(line)
            .map(|frame| frame.params.stats)
            .unwrap_or_default();
        Self {
            session_id: params["sessionId"].as_str().map(str::to_owned),
            counts: ["toolCalls", "filesChanged", "commandsRun"]
                .map(|key| stats.get(key).and_then(|raw| number_is_zero(raw.get()))),
        }
    }
}

/// A JSON number is zero only when every significand digit is zero.
fn number_is_zero(token: &str) -> Option<bool> {
    token
        .starts_with(|first: char| first == '-' || first.is_ascii_digit())
        .then(|| {
            !token
                .bytes()
                .take_while(|byte| !matches!(byte, b'e' | b'E'))
                .any(|byte| matches!(byte, b'1'..=b'9'))
        })
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
    pub(crate) data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)?;
        if let Some(data) = &self.data {
            write!(f, ": {data}")?;
        }
        Ok(())
    }
}

pub(crate) struct Connection {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    incoming: Receiver<Incoming>,
    next_id: u64,
}

impl Connection {
    pub(crate) fn new(
        reader: impl Read + Send + 'static,
        writer: impl Write + Send + 'static,
    ) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || read_frames(BufReader::new(reader), &tx));
        Self {
            writer: Arc::new(Mutex::new(Box::new(writer))),
            incoming: rx,
            next_id: 0,
        }
    }

    /// Send a request and return its id; the response arrives as
    /// [`Incoming::Response`].
    pub(crate) fn request(&mut self, method: &str, params: &Value) -> std::io::Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        Ok(id)
    }

    pub(crate) fn notify(&self, method: &str, params: &Value) -> std::io::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    pub(crate) fn respond(&self, id: &Value, result: &Value) -> std::io::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
    }

    pub(crate) fn respond_error(
        &self,
        id: &Value,
        code: i64,
        message: &str,
    ) -> std::io::Result<()> {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Option<Incoming> {
        match self.incoming.recv_timeout(timeout) {
            Ok(message) => Some(message),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Incoming::Closed),
        }
    }

    fn send(&self, frame: &Value) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(frame)?;
        line.push(b'\n');
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        writer.write_all(&line)?;
        writer.flush()
    }

    /// Close the outbound stream so the peer observes EOF.
    pub(crate) fn close_output(&self) -> std::io::Result<()> {
        let mut writer = self
            .writer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result = writer.flush();
        *writer = Box::new(std::io::sink());
        result
    }
}

fn read_frames(mut reader: impl BufRead, tx: &Sender<Incoming>) {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Err(_) => {
                let _ = tx.send(Incoming::Unknown);
                break;
            }
            Ok(_) => {}
        }
        let Some(message) = parse_frame(line.trim()) else {
            continue;
        };
        if tx.send(message).is_err() {
            return;
        }
    }
    let _ = tx.send(Incoming::Closed);
}

fn parse_frame(line: &str) -> Option<Incoming> {
    if line.starts_with('[') {
        // ACP uses individual frames. Surface batches without dispatching
        // their contents, but still ignore non-JSON bracketed diagnostics.
        return serde_json::from_str::<serde::de::IgnoredAny>(line)
            .is_ok()
            .then_some(Incoming::Unknown);
    }
    if !line.starts_with('{') {
        return None;
    }
    let Ok(mut frame) = serde_json::from_str::<serde_json::Map<String, Value>>(line) else {
        return Some(Incoming::Unknown);
    };
    let params = frame.remove("params").unwrap_or(Value::Null);
    match (frame.remove("method"), frame.remove("id")) {
        (Some(Value::String(method)), Some(id)) => Some(Incoming::Request { id, method, params }),
        (Some(Value::String(method)), None) if method == "_cognition.ai/agent_stopped" => {
            Some(Incoming::StopReport(StopReport::parse(&params, line)))
        }
        (Some(Value::String(method)), None) => Some(Incoming::Notification { method, params }),
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else {
                return Some(Incoming::Unknown);
            };
            let result = match (frame.remove("error"), frame.remove("result")) {
                (Some(error), None) => Err(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown error")
                        .to_owned(),
                    data: error.get("data").cloned().filter(|data| !data.is_null()),
                }),
                (None, Some(result)) => Ok(result),
                _ => return Some(Incoming::Unknown),
            };
            Some(Incoming::Response { id, result })
        }
        _ => Some(Incoming::Unknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_batches_are_unknown_but_bracketed_diagnostics_are_noise() {
        let input = concat!(
            "[debug] ACP started\n",
            "[{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{}}]\n",
            "[]\n",
        );
        let (tx, rx) = channel();
        read_frames(std::io::Cursor::new(input), &tx);
        let messages: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            messages.as_slice(),
            [Incoming::Unknown, Incoming::Unknown, Incoming::Closed]
        ));
    }

    #[test]
    fn frames_are_classified_and_noise_is_skipped() {
        let input = concat!(
            "running 1 test\n",
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n",
            "not json {\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"error\":{\"code\":-32000,\"message\":\"Authentication required\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"x\":1}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":\"a\",\"method\":\"session/request_permission\",\"params\":{}}\n",
        );
        let (tx, rx) = channel();
        read_frames(std::io::Cursor::new(input), &tx);
        let messages: Vec<_> = rx.try_iter().collect();
        assert!(matches!(
            &messages[0],
            Incoming::Response { id: 1, result: Ok(value) } if value["ok"] == true
        ));
        assert!(matches!(
            &messages[1],
            Incoming::Response {
                id: 2,
                result: Err(RpcError { code: -32000, .. })
            }
        ));
        assert!(
            matches!(&messages[2], Incoming::Notification { method, .. } if method == "session/update")
        );
        assert!(
            matches!(&messages[3], Incoming::Request { id, method, .. } if id == "a" && method == "session/request_permission")
        );
        assert!(matches!(messages[4], Incoming::Closed));
        assert_eq!(messages.len(), 5);
    }
}
