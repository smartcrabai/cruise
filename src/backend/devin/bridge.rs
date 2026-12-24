//! Private per-session Cruise tool bridge for `sdk: devin`.
//!
//! Devin's ACP agent cannot register Cruise's tools in-process, so they reach
//! the model through a stdio MCP server — a `cruise internal acp-tools` child
//! that Devin spawns from the `McpServerStdio` declaration in the session
//! configuration. That child is a *different process* from the Cruise run,
//! while Cruise's tool handlers capture in-process state (the terminal
//! `ask_user` prompt, the session's plan store, the title store). So the child
//! forwards every `tools/*` request back here over a loopback TCP socket, and
//! [`ToolBridge`] executes the real handler.
//!
//! Security posture:
//! - the listener binds `127.0.0.1` only, never an external interface;
//! - each session generates a fresh 256-bit random token, passed to the child
//!   through its environment ([`TOKEN_ENV`]) and compared in constant time —
//!   a wrong token closes the connection without a reply;
//! - the server is never registered in any user-visible MCP configuration;
//! - this is distinct from the removed `cruise mcp-bridge` subcommand, which
//!   must keep failing fast and is untouched here.
//!
//! Host↔child wire format: newline-delimited JSON, one object per line. The
//! child opens with `{"token": "..."}`; afterwards each request is
//! `{"id": n, "method": "ready"}` (sent once, after the MCP client answered
//! `initialize` and then sent `notifications/initialized`),
//! `{"id": n, "method": "tools/list"}` or
//! `{"id": n, "method": "tools/call", "name": s, "arguments": obj}` and each
//! reply carries the same `id`.

use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::backend::tool::CruiseTool;
use crate::cancellation::CancellationToken;

/// The live tool set for the running turn. The devin runner swaps the contents
/// between turns; the bridge reads it at call time, never caching it.
pub(crate) type ToolSet = Arc<RwLock<Vec<CruiseTool>>>;

/// Environment variable carrying the loopback address of the session's
/// [`ToolBridge`] to the `cruise internal acp-tools` child.
pub(crate) const ADDR_ENV: &str = "CRUISE_ACP_TOOL_ADDR";

/// Environment variable carrying the per-session authentication token to the
/// `cruise internal acp-tools` child.
pub(crate) const TOKEN_ENV: &str = "CRUISE_ACP_TOOL_TOKEN";

/// MCP protocol revision used when the client does not ask for one.
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

/// JSON-RPC "method not found".
const METHOD_NOT_FOUND: i64 = -32601;

/// Shared state behind the accept loop and the per-connection threads.
struct Shared {
    tools: ToolSet,
    token: String,
    shutdown: AtomicBool,
    /// Set once an authenticated connection reported the MCP lifecycle
    /// complete: `initialize` answered, then `notifications/initialized`.
    ready: AtomicBool,
    /// `tools/call` requests received, so a turn knows Devin used a tool.
    tool_calls: AtomicUsize,
    /// Clones of every live connection stream so [`ToolBridge::stop`] can
    /// close them and, where the platform allows it, unblock their reads.
    connections: Mutex<Vec<TcpStream>>,
    /// Read-held while a request is answered, so [`ToolBridge::stop`] can
    /// wait for running handlers without joining their threads.
    in_flight: RwLock<()>,
}

/// Loopback TCP server executing Cruise's tools for one Devin session.
///
/// [`ToolBridge::start`] binds an ephemeral loopback port and spawns an accept
/// loop; [`ToolBridge::mcp_server`] renders the ACP `McpServerStdio` JSON that
/// makes Devin spawn the stdio bridge child. Dropping (or [`ToolBridge::stop`])
/// closes the listener and every live connection and waits for running
/// requests.
pub(crate) struct ToolBridge {
    addr: SocketAddr,
    token: String,
    shared: Arc<Shared>,
    accept_thread: Option<std::thread::JoinHandle<()>>,
}

impl ToolBridge {
    /// Bind an ephemeral loopback listener and start serving `tools`.
    ///
    /// # Errors
    ///
    /// Returns an error if binding or spawning the accept thread fails.
    pub(crate) fn start(tools: ToolSet) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let addr = listener.local_addr()?;
        // Two UUIDv4s concatenated: 256 bits of randomness, hex-encoded.
        let token = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let shared = Arc::new(Shared {
            tools,
            token: token.clone(),
            shutdown: AtomicBool::new(false),
            ready: AtomicBool::new(false),
            tool_calls: AtomicUsize::new(0),
            connections: Mutex::new(Vec::new()),
            in_flight: RwLock::new(()),
        });
        let accept_shared = Arc::clone(&shared);
        let accept_thread = std::thread::Builder::new()
            .name("devin-tool-bridge-accept".to_string())
            .spawn(move || accept_loop(&listener, &accept_shared))?;
        Ok(Self {
            addr,
            token,
            shared,
            accept_thread: Some(accept_thread),
        })
    }

    /// The ACP `McpServerStdio` declaration launching the stdio bridge child.
    /// `exe` is the path of the current Cruise binary.
    pub(crate) fn mcp_server(&self, exe: &Path) -> serde_json::Value {
        serde_json::json!({
            "name": "cruise",
            "command": exe,
            "args": ["internal", "acp-tools"],
            "env": [
                {"name": ADDR_ENV, "value": self.addr.to_string()},
                {"name": TOKEN_ENV, "value": self.token},
            ],
        })
    }

    /// `true` once the bridge child reported the MCP lifecycle complete
    /// (`initialize` answered, then `notifications/initialized`) on an
    /// authenticated connection. A `tools/list` exchange is not required:
    /// the lifecycle specification does not have the client list tools
    /// before using the server.
    ///
    /// Polls every few milliseconds until then, until `timeout` elapses, or
    /// until `cancel` (when given) is cancelled.
    pub(crate) fn wait_ready(&self, timeout: Duration, cancel: Option<&CancellationToken>) -> bool {
        let start = Instant::now();
        loop {
            if self.shared.ready.load(Ordering::SeqCst) {
                return true;
            }
            if start.elapsed() >= timeout {
                return false;
            }
            if cancel.is_some_and(CancellationToken::is_cancelled) {
                return false;
            }
            std::thread::sleep(
                Duration::from_millis(10).min(timeout.saturating_sub(start.elapsed())),
            );
        }
    }

    /// `tools/call` requests this bridge received so far.
    pub(crate) fn tool_calls(&self) -> usize {
        self.shared.tool_calls.load(Ordering::SeqCst)
    }

    /// Close the listener and all live connections, wait for running
    /// requests, and return the final count of tool calls received.
    pub(crate) fn stop(mut self) -> usize {
        self.shutdown();
        self.tool_calls()
    }

    fn shutdown(&mut self) {
        if self.accept_thread.is_none() {
            return;
        }
        self.shared.shutdown.store(true, Ordering::SeqCst);
        // The accept loop is parked in a blocking `accept()` and only observes
        // the flag once one more connection arrives: dial the listener once to
        // hand it that connection.
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Ok(connections) = self.shared.connections.lock() {
            for stream in connections.iter() {
                let _ = stream.shutdown(Shutdown::Both);
            }
        }
        // Wait for running handlers only. Connection threads are not joined:
        // on Windows `shutdown` does not wake a `recv` that is already
        // blocked, so such a thread lives until its peer closes.
        drop(
            self.shared
                .in_flight
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    }
}

impl Drop for ToolBridge {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Accept connections until the shutdown flag is set. Each connection runs on
/// its own thread: a handler may block for minutes (`ask_user`), and the accept
/// loop must stay free meanwhile.
fn accept_loop(listener: &TcpListener, shared: &Arc<Shared>) {
    loop {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        if shared.shutdown.load(Ordering::SeqCst) {
            return;
        }
        // Register the stream before its thread runs: `shutdown` joins this
        // loop first, so every accepted connection is closable by then.
        if let Ok(clone) = stream.try_clone() {
            shared
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(clone);
        }
        let conn_shared = Arc::clone(shared);
        // A failed spawn drops the stream; `shutdown` closes the clone.
        let _ = std::thread::Builder::new()
            .name("devin-tool-bridge-conn".to_string())
            .spawn(move || handle_connection(&stream, &conn_shared));
    }
}

/// Constant-time token comparison: no early exit on a differing byte.
fn token_matches(presented: &[u8], expected: &[u8]) -> bool {
    let mut diff = presented.len() ^ expected.len();
    for (a, b) in presented.iter().zip(expected.iter()) {
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

/// Serve one connection, then shut the socket down. The shutdown — not the
/// drop — is what the peer observes: a clone of the stream stays registered in
/// `shared.connections` for [`ToolBridge::stop`], and a merely dropped socket
/// would look open to the peer forever.
fn handle_connection(stream: &TcpStream, shared: &Arc<Shared>) {
    let mut reader = BufReader::new(stream);
    let mut writer = stream;
    run_connection(&mut reader, &mut writer, shared);
    let _ = stream.shutdown(Shutdown::Both);
}

/// Authenticate, then answer requests until EOF or shutdown.
fn run_connection(
    reader: &mut BufReader<&TcpStream>,
    writer: &mut &TcpStream,
    shared: &Arc<Shared>,
) {
    let mut line = String::new();
    // First frame must be the authentication token; anything else closes the
    // connection without a reply.
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let presented = serde_json::from_str::<serde_json::Value>(line.trim_end())
        .ok()
        .and_then(|v| {
            v.get("token")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        });
    let authenticated = presented
        .as_deref()
        .is_some_and(|p| token_matches(p.as_bytes(), shared.token.as_bytes()));
    if !authenticated {
        return;
    }
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let frame = line.trim_end();
        if frame.is_empty() {
            continue;
        }
        let _running = shared
            .in_flight
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shared.shutdown.load(Ordering::SeqCst) {
            return;
        }
        let Some(response) = answer_request(frame, shared) else {
            continue;
        };
        if writer
            .write_all(response.as_bytes())
            .and_then(|()| writer.write_all(b"\n"))
            .and_then(|()| writer.flush())
            .is_err()
        {
            return;
        }
    }
}

/// Answer one host-wire request frame; `None` for unparseable frames.
fn answer_request(frame: &str, shared: &Arc<Shared>) -> Option<String> {
    let request: serde_json::Value = serde_json::from_str(frame).ok()?;
    let id = request
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    match request.get("method").and_then(serde_json::Value::as_str) {
        Some("tools/list") => {
            let tools = shared
                .tools
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.parameters,
                    })
                })
                .collect::<Vec<_>>();
            Some(serde_json::json!({"id": id, "tools": tools}).to_string())
        }
        // The bridge child reports the completed MCP lifecycle here. Only an
        // authenticated connection reaches this handler, and the flag is read
        // once by the launch gate, so a late or repeated report cannot reopen
        // a decided gate.
        Some("ready") => {
            shared.ready.store(true, Ordering::SeqCst);
            Some(serde_json::json!({"id": id}).to_string())
        }
        Some("tools/call") => {
            shared.tool_calls.fetch_add(1, Ordering::SeqCst);
            let name = request
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let arguments = request
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            // Clone the tool out of the lock: handlers may block for minutes
            // and the lock must stay free for a mid-turn tool set swap.
            let tool = shared
                .tools
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .find(|t| t.name == name)
                .cloned();
            let (text, is_error) = match tool {
                Some(tool) => match (tool.handler)(arguments) {
                    Ok(text) => (text, false),
                    Err(message) => (message, true),
                },
                None => (format!("tool `{name}` is not available in this turn"), true),
            };
            Some(serde_json::json!({"id": id, "text": text, "isError": is_error}).to_string())
        }
        _ => None,
    }
}

/// Entry point of the hidden `cruise internal acp-tools` subcommand: serve MCP
/// on stdin/stdout, forwarding tool requests to the parent run's [`ToolBridge`].
///
/// Exit code 0 when stdin reaches EOF (Devin closing the server), 1 on any
/// error. The token is never written to stderr.
pub(crate) fn run_acp_tools_stdio() -> i32 {
    let (Ok(addr), Ok(token)) = (std::env::var(ADDR_ENV), std::env::var(TOKEN_ENV)) else {
        eprintln!(
            "cruise: {ADDR_ENV} and {TOKEN_ENV} must be set; `cruise internal acp-tools` is \
             spawned by Devin during a cruise run and is not meant to be invoked directly"
        );
        return 1;
    };
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    match serve_mcp(&mut stdin.lock(), &mut stdout, &addr, &token) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cruise: acp tools bridge failed: {error}");
            1
        }
    }
}

/// Serve newline-delimited MCP JSON-RPC 2.0 on `reader`/`writer`, forwarding
/// `tools/list` and `tools/call` to the parent bridge at `addr` and reporting
/// the completed lifecycle (`initialize` answered, then
/// `notifications/initialized`) to it once as `ready`.
///
/// Connects and authenticates to the host at start; a connection failure is an
/// immediate error. Authentication failure cannot be detected until the first
/// forwarded request, because the host closes a mismatched connection silently
/// — that request then fails with `UnexpectedEof`. Requests are handled
/// sequentially — Devin's MCP client is sequential per server.
///
/// # Errors
///
/// Returns an error on EOF of the host socket mid-exchange or on any I/O
/// failure of `reader`/`writer`. EOF of `reader` ends the server with `Ok(())`.
pub(crate) fn serve_mcp(
    reader: impl BufRead,
    mut writer: impl Write,
    addr: &str,
    token: &str,
) -> std::io::Result<()> {
    let mut host = HostConn::connect(addr, token)?;
    let mut next_host_id: u64 = 1;
    // Readiness of this server, reported to the parent bridge exactly once:
    // the `initialize` response must be written before `notifications/initialized`
    // counts, matching the MCP lifecycle ordering.
    let mut initialize_answered = false;
    let mut ready_reported = false;
    let mut reader = reader;
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let frame = line.trim_end();
        if frame.is_empty() {
            continue;
        }
        let request: serde_json::Value = match serde_json::from_str(frame) {
            Ok(v) => v,
            Err(error) => {
                write_line(
                    &mut writer,
                    &serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": serde_json::Value::Null,
                        "error": {"code": -32700, "message": format!("parse error: {error}")},
                    }),
                )?;
                continue;
            }
        };
        let method = request
            .get("method")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let Some(id) = request.get("id") else {
            // Notifications (no id) are never answered. The completion
            // notification is the one lifecycle signal the parent bridge
            // needs; anything earlier or repeated is ignored.
            if method == "notifications/initialized" && initialize_answered && !ready_reported {
                forward(
                    &mut host,
                    &mut next_host_id,
                    serde_json::json!({"method": "ready"}),
                )?;
                ready_reported = true;
            }
            continue;
        };
        let response = dispatch_mcp_request(&request, id, &mut host, &mut next_host_id)?;
        write_line(&mut writer, &response)?;
        if method == "initialize" {
            initialize_answered = true;
        }
    }
}

/// Handle one MCP request, forwarding the tool methods to the authenticated
/// host connection.
fn dispatch_mcp_request(
    request: &serde_json::Value,
    id: &serde_json::Value,
    host: &mut HostConn,
    next_host_id: &mut u64,
) -> std::io::Result<serde_json::Value> {
    let method = request
        .get("method")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    match method {
        "initialize" => {
            let requested = request
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            Ok(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "cruise", "version": env!("CARGO_PKG_VERSION")},
                },
            }))
        }
        "ping" => Ok(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        "tools/list" => {
            let reply = forward(
                host,
                next_host_id,
                serde_json::json!({"method": "tools/list"}),
            )?;
            Ok(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": reply.get("tools").cloned().unwrap_or(serde_json::json!([]))},
            }))
        }
        "tools/call" => {
            let params = request
                .get("params")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let name = params
                .get("name")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let reply = forward(
                host,
                next_host_id,
                serde_json::json!({"method": "tools/call", "name": name, "arguments": arguments}),
            )?;
            let text = reply
                .get("text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let is_error = reply
                .get("isError")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Ok(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{"type": "text", "text": text}],
                    "isError": is_error,
                },
            }))
        }
        other => Ok(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": METHOD_NOT_FOUND, "message": format!("method not found: {other}")},
        })),
    }
}

/// An authenticated connection to the parent [`ToolBridge`].
struct HostConn {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl HostConn {
    fn connect(addr: &str, token: &str) -> std::io::Result<Self> {
        let stream = TcpStream::connect(addr)?;
        let reader = BufReader::new(stream.try_clone()?);
        let mut conn = Self {
            reader,
            writer: stream,
        };
        conn.writer
            .write_all(serde_json::json!({"token": token}).to_string().as_bytes())?;
        conn.writer.write_all(b"\n")?;
        conn.writer.flush()?;
        Ok(conn)
    }
}

/// Forward one request to the already authenticated host.
fn forward(
    conn: &mut HostConn,
    next_id: &mut u64,
    mut request: serde_json::Value,
) -> std::io::Result<serde_json::Value> {
    let id = *next_id;
    *next_id += 1;
    request["id"] = serde_json::json!(id);
    conn.writer.write_all(request.to_string().as_bytes())?;
    conn.writer.write_all(b"\n")?;
    conn.writer.flush()?;
    let mut line = String::new();
    if conn.reader.read_line(&mut line)? == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "parent tool bridge closed the connection",
        ));
    }
    serde_json::from_str(line.trim_end()).map_err(std::io::Error::other)
}

fn write_line(writer: &mut impl Write, value: &serde_json::Value) -> std::io::Result<()> {
    writer.write_all(value.to_string().as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};
    use std::sync::mpsc;

    use super::*;

    fn echo_tool() -> CruiseTool {
        CruiseTool::new(
            "echo",
            "echoes input",
            serde_json::json!({"type": "object", "properties": {}}),
            Arc::new(|input| Ok(format!("echo: {input}"))),
        )
    }

    fn failing_tool() -> CruiseTool {
        CruiseTool::new(
            "failing",
            "always fails",
            serde_json::json!({"type": "object", "properties": {}}),
            Arc::new(|_| Err("boom".to_string())),
        )
    }

    /// Shared writer collecting everything `serve_mcp` emits.
    #[derive(Clone)]
    struct SharedWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Supplies one MCP input frame at a time to the server thread.
    struct ChannelReader {
        messages: mpsc::Receiver<Vec<u8>>,
        current: Cursor<Vec<u8>>,
    }

    impl Read for ChannelReader {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let read = self.current.read(buffer)?;
            if read != 0 || buffer.is_empty() {
                return Ok(read);
            }
            let Ok(next) = self.messages.recv() else {
                return Ok(0);
            };
            self.current = Cursor::new(next);
            self.current.read(buffer)
        }
    }

    /// Collects MCP output and signals when the server flushes a response.
    struct NotifyingWriter {
        output: Arc<Mutex<Vec<u8>>>,
        flushed: mpsc::Sender<()>,
    }

    impl Write for NotifyingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.flushed
                .send(())
                .map_err(|error| std::io::Error::other(error.to_string()))
        }
    }

    fn responses(output: &Arc<Mutex<Vec<u8>>>) -> Vec<serde_json::Value> {
        let bytes = output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes)
            .unwrap_or_else(|e| panic!("utf8: {e}"))
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("json `{l}`: {e}")))
            .collect()
    }

    fn result_of(frames: &[serde_json::Value], id: u64) -> serde_json::Value {
        frames
            .iter()
            .find(|f| f.get("id").and_then(serde_json::Value::as_u64) == Some(id))
            .unwrap_or_else(|| panic!("no response with id {id}: {frames:?}"))
            .clone()
    }

    #[test]
    fn end_to_end_echo_failing_missing_and_ready() {
        let tools: ToolSet = Arc::new(RwLock::new(vec![echo_tool(), failing_tool()]));
        let bridge = ToolBridge::start(Arc::clone(&tools)).unwrap_or_else(|e| panic!("start: {e}"));
        let token = bridge.token.clone();
        let addr = bridge.addr.to_string();

        let script = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"echo","arguments":{"x":1}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"failing","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"missing","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"bogus/method"}"#,
            "\n",
        );
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = SharedWriter(Arc::clone(&output));
        let server = std::thread::spawn(move || {
            serve_mcp(
                Cursor::new(script.as_bytes().to_vec()),
                writer,
                &addr,
                &token,
            )
        });

        server
            .join()
            .unwrap_or_else(|e| panic!("join: {e:?}"))
            .unwrap_or_else(|e| panic!("serve: {e}"));
        let frames = responses(&output);

        // initialize echoes the requested protocol version.
        let init = result_of(&frames, 1);
        assert_eq!(
            init["result"]["protocolVersion"],
            serde_json::json!("2025-03-26")
        );
        assert_eq!(
            init["result"]["serverInfo"]["name"],
            serde_json::json!("cruise")
        );
        assert!(init["result"]["capabilities"]["tools"].is_object());

        // ping answers an empty object.
        assert_eq!(result_of(&frames, 2)["result"], serde_json::json!({}));

        // tools/list carries both tools with their schema.
        let list = result_of(&frames, 3);
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools array: {list}"))
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert!(names.contains(&"echo"), "tools: {names:?}");
        assert!(names.contains(&"failing"), "tools: {names:?}");
        let echo = list["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools"))
            .iter()
            .find(|t| t["name"] == "echo")
            .unwrap_or_else(|| panic!("echo present"));
        assert_eq!(echo["inputSchema"]["type"], serde_json::json!("object"));

        // echo call succeeds.
        let echo_result = result_of(&frames, 4);
        assert_eq!(echo_result["result"]["isError"], serde_json::json!(false));
        assert_eq!(
            echo_result["result"]["content"][0]["text"],
            serde_json::json!(r#"echo: {"x":1}"#)
        );
        assert_eq!(
            echo_result["result"]["content"][0]["type"],
            serde_json::json!("text")
        );

        // failing call surfaces isError.
        let fail_result = result_of(&frames, 5);
        assert_eq!(fail_result["result"]["isError"], serde_json::json!(true));
        assert_eq!(
            fail_result["result"]["content"][0]["text"],
            serde_json::json!("boom")
        );

        // missing tool reports the exact contract message.
        let missing = result_of(&frames, 6);
        assert_eq!(missing["result"]["isError"], serde_json::json!(true));
        assert_eq!(
            missing["result"]["content"][0]["text"],
            serde_json::json!("tool `missing` is not available in this turn")
        );

        // unknown method is -32601.
        let unknown = result_of(&frames, 7);
        assert_eq!(
            unknown["error"]["code"],
            serde_json::json!(METHOD_NOT_FOUND)
        );

        // exactly seven responses: the notification got none.
        assert_eq!(frames.len(), 7, "frames: {frames:?}");
        // The child reported the lifecycle synchronously before it exited.
        assert!(bridge.shared.ready.load(Ordering::SeqCst));
        bridge.stop();
    }

    #[test]
    fn wrong_token_is_rejected_and_ready_stays_false() {
        let tools: ToolSet = Arc::new(RwLock::new(vec![echo_tool()]));
        let bridge = ToolBridge::start(tools).unwrap_or_else(|e| panic!("start: {e}"));

        // Connect with a wrong token: the host closes without a reply.
        let mut conn = TcpStream::connect(bridge.addr).unwrap_or_else(|e| panic!("connect: {e}"));
        conn.write_all(br#"{"token":"wrong"}"#)
            .and_then(|()| conn.write_all(b"\n"))
            .unwrap_or_else(|e| panic!("write: {e}"));
        conn.write_all(br#"{"id":1,"method":"ready"}"#)
            .and_then(|()| conn.write_all(b"\n"))
            .unwrap_or_else(|e| panic!("write: {e}"));
        let mut reader = BufReader::new(conn);
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .unwrap_or_else(|e| panic!("read: {e}"));
        assert_eq!(
            read, 0,
            "wrong token must close the connection, got: {line}"
        );

        assert!(
            !bridge.shared.ready.load(Ordering::SeqCst),
            "a ready report on an unauthenticated connection must be ignored"
        );
        bridge.stop();
    }

    /// Run `serve_mcp` over `script` against a recording host stub and return
    /// every host-wire frame the child sent after its token, in order. The
    /// server reads to EOF and every forward is synchronous, so the result is
    /// final once it returns: no timer decides the outcome.
    fn host_frames(script: &[&str]) -> Vec<serde_json::Value> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap_or_else(|e| panic!("bind: {e}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|e| panic!("addr: {e}"))
            .to_string();
        let host = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap_or_else(|e| panic!("accept: {e}"));
            let mut reader = BufReader::new(&stream);
            let mut writer = &stream;
            let mut frames = Vec::new();
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let frame: serde_json::Value =
                    serde_json::from_str(line.trim_end()).unwrap_or_else(|e| panic!("{e}"));
                if frame.get("id").is_some() {
                    let reply = serde_json::json!({"id": frame["id"], "tools": []});
                    writer
                        .write_all(format!("{reply}\n").as_bytes())
                        .unwrap_or_else(|e| panic!("reply: {e}"));
                }
                frames.push(frame);
                line.clear();
            }
            frames
        });
        let input = script
            .iter()
            .flat_map(|frame| [frame, "\n"])
            .collect::<String>();
        serve_mcp(
            Cursor::new(input.into_bytes()),
            SharedWriter(Arc::new(Mutex::new(Vec::new()))),
            &addr,
            "token",
        )
        .unwrap_or_else(|e| panic!("serve: {e}"));
        let frames = host.join().unwrap_or_else(|e| panic!("join: {e:?}"));
        frames.into_iter().skip(1).collect()
    }

    const DISCOVER: &str = r#"{"jsonrpc":"2.0","id":1,"method":"server/discover"}"#;
    const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}"#;
    const INITIALIZED: &str = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    const LIST: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#;

    fn methods(frames: &[serde_json::Value]) -> Vec<&str> {
        frames
            .iter()
            .filter_map(|frame| frame["method"].as_str())
            .collect()
    }

    #[test]
    fn ready_is_reported_once_after_initialize_then_initialized_without_a_tool_list() {
        // The order Devin 3000.17.16 used: no tools/list before the prompt.
        let frames = host_frames(&[DISCOVER, INITIALIZE, INITIALIZED, INITIALIZED]);
        assert_eq!(methods(&frames), ["ready"]);
        // tools/list stays informational and does not report anything extra.
        let frames = host_frames(&[INITIALIZE, INITIALIZED, LIST, INITIALIZED]);
        assert_eq!(methods(&frames), ["ready", "tools/list"]);
    }

    #[test]
    fn ready_is_not_reported_without_the_ordered_lifecycle() {
        for script in [
            &[][..],
            &[DISCOVER][..],
            &[LIST][..],
            &[INITIALIZE][..],
            &[INITIALIZED, INITIALIZE][..],
            &[DISCOVER, LIST, INITIALIZE][..],
        ] {
            let frames = host_frames(script);
            assert!(
                !methods(&frames).contains(&"ready"),
                "{script:?}: {frames:?}"
            );
        }
    }

    #[test]
    fn a_stopped_bridge_accepts_no_late_ready_report() {
        let tools: ToolSet = Arc::new(RwLock::new(vec![echo_tool()]));
        let bridge = ToolBridge::start(tools).unwrap_or_else(|e| panic!("start: {e}"));
        let (addr, token) = (bridge.addr, bridge.token.clone());
        let shared = Arc::clone(&bridge.shared);
        bridge.stop();
        if let Ok(mut conn) = TcpStream::connect(addr) {
            let _ = conn.write_all(format!("{{\"token\":\"{token}\"}}\n").as_bytes());
            let _ = conn.write_all(b"{\"id\":1,\"method\":\"ready\"}\n");
            let mut line = String::new();
            let read = BufReader::new(conn).read_line(&mut line).unwrap_or(0);
            assert_eq!(read, 0, "a stopped bridge must not answer: {line}");
        }
        assert!(!shared.ready.load(Ordering::SeqCst));
    }

    #[test]
    fn tool_set_swap_between_calls_is_observed() {
        let tools: ToolSet = Arc::new(RwLock::new(vec![echo_tool()]));
        let bridge = ToolBridge::start(Arc::clone(&tools)).unwrap_or_else(|e| panic!("start: {e}"));
        let addr = bridge.addr.to_string();
        let token = bridge.token.clone();
        let (messages_tx, messages_rx) = mpsc::channel();
        let (flushed_tx, flushed_rx) = mpsc::channel();
        let output = Arc::new(Mutex::new(Vec::new()));
        let writer = NotifyingWriter {
            output: Arc::clone(&output),
            flushed: flushed_tx,
        };
        let server = std::thread::spawn(move || {
            serve_mcp(
                BufReader::new(ChannelReader {
                    messages: messages_rx,
                    current: Cursor::new(Vec::new()),
                }),
                writer,
                &addr,
                &token,
            )
        });

        let mut first_call =
            br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#
                .to_vec();
        first_call.push(b'\n');
        messages_tx
            .send(first_call)
            .unwrap_or_else(|e| panic!("send first call: {e}"));
        flushed_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("first call did not complete: {e}"));
        let first = responses(&output);
        assert_eq!(
            result_of(&first, 1)["result"]["content"][0]["text"],
            serde_json::json!("echo: {}")
        );

        let swapped = CruiseTool::new(
            "swapped",
            "replacement",
            serde_json::json!({"type": "object", "properties": {}}),
            Arc::new(|_| Ok("swapped!".to_string())),
        );
        *tools
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = vec![swapped];
        let mut second_call =
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"swapped","arguments":{}}}"#
                .to_vec();
        second_call.push(b'\n');
        messages_tx
            .send(second_call)
            .unwrap_or_else(|e| panic!("send second call: {e}"));
        flushed_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("second call did not complete: {e}"));
        let frames = responses(&output);
        assert_eq!(
            result_of(&frames, 2)["result"]["content"][0]["text"],
            serde_json::json!("swapped!")
        );

        drop(messages_tx);
        server
            .join()
            .unwrap_or_else(|e| panic!("join server: {e:?}"))
            .unwrap_or_else(|e| panic!("serve: {e}"));
        bridge.stop();
    }

    #[test]
    fn stop_joins_promptly() {
        let tools: ToolSet = Arc::new(RwLock::new(vec![echo_tool()]));
        let bridge = ToolBridge::start(tools).unwrap_or_else(|e| panic!("start: {e}"));
        // Hold one idle authenticated connection open so stop must close it.
        let mut conn = TcpStream::connect(bridge.addr).unwrap_or_else(|e| panic!("connect: {e}"));
        conn.write_all(format!(r#"{{"token":"{}"}}"#, bridge.token).as_bytes())
            .and_then(|()| conn.write_all(b"\n"))
            .unwrap_or_else(|e| panic!("write: {e}"));
        // Let the connection thread block in its next read before stopping.
        std::thread::sleep(Duration::from_millis(200));

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            bridge.stop();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|e| panic!("stop did not join promptly: {e}"));
    }
}
