//! Lends the launch's tunnel to the bridge of one model attempt.
//!
//! A VM serves a single session, and the driver already owns it, so a bridge
//! cannot dial the guest itself. It connects to a socket in the launch's
//! private directory instead. Each socket accepts one bridge, passes only its
//! `Call`, `Cancel` and `ProbeEnv` messages on under tunnel-wide call ids, and
//! returns only the answers to those calls. Proxy traffic, certificates and
//! heartbeats never cross it, and neither does anything of the host's
//! environment.

use super::driver::{Caller, QUEUE, ToolEvent, Tunnel, TunnelInner};
use super::messages::Request;
use super::tunnel::{Channel, Frame, read_frames, write_frames};
use serde_json::json;
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};

/// How long the guest may take to confirm that an abandoned attempt's commands
/// stopped. It answers once no other call is open, and a sibling prompt's own
/// call can run for the longest time a tool call may.
const SETTLE_TIMEOUT_MS: u64 = 600_000;

/// One attempt's bridge socket. Dropping it ends the attempt without waiting.
pub(super) struct Lease {
    stop: oneshot::Sender<()>,
    ended: oneshot::Receiver<Result<bool, String>>,
}

impl Lease {
    /// End the attempt and wait until none of its work is left in the guest.
    /// Returns whether a tool that can change something was sent there. Blocks,
    /// so it must not run on an async executor.
    pub(super) fn end(self) -> Result<bool, String> {
        let _ = self.stop.send(());
        self.ended
            .blocking_recv()
            .unwrap_or_else(|_| Err("the microVM session ended during the attempt".into()))
    }
}

impl Tunnel {
    /// Offer the tunnel to one bridge at `socket`, which must lie in a
    /// directory only this user can enter.
    pub(super) fn lend(&self, socket: PathBuf, workdir: String) -> io::Result<Lease> {
        let listener = UnixListener::bind(&socket)?;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
        let (stop, stopped) = oneshot::channel();
        let (done, ended) = oneshot::channel();
        let attempt = Attempt::new(self.inner.clone(), workdir);
        self.keep(tokio::spawn(async move {
            let _ = done.send(attempt.serve(listener, &socket, stopped).await);
        }));
        Ok(Lease { stop, ended })
    }
}

/// Resolves once the tunnel can carry no further call.
async fn broke(broken: &mut watch::Receiver<bool>) {
    let _ = broken.wait_for(|broken| *broken).await;
}

/// The calls of one attempt. Its bridge numbers them; the tunnel has its own
/// numbers, because the driver and other bridges use it too.
struct Attempt {
    tunnel: Arc<TunnelInner>,
    workdir: String,
    /// Tunnel ids of the open calls, by the bridge's id.
    open: HashMap<u64, u64>,
    /// The bridge's ids of the open calls, by tunnel id.
    bridge_ids: HashMap<u64, u64>,
    events: mpsc::Sender<ToolEvent>,
    replies: mpsc::Receiver<ToolEvent>,
    may_have_changed: bool,
    /// A call was abandoned, so its commands may still run.
    unsettled: bool,
}

impl Attempt {
    fn new(tunnel: Arc<TunnelInner>, workdir: String) -> Self {
        let (events, replies) = mpsc::channel(QUEUE);
        Self {
            tunnel,
            workdir,
            open: HashMap::new(),
            bridge_ids: HashMap::new(),
            events,
            replies,
            may_have_changed: false,
            unsettled: false,
        }
    }

    async fn serve(
        mut self,
        listener: UnixListener,
        socket: &Path,
        mut stop: oneshot::Receiver<()>,
    ) -> Result<bool, String> {
        let mut broken = self.tunnel.broken.subscribe();
        let accepted = tokio::select! {
            _ = &mut stop => None,
            () = broke(&mut broken) => None,
            accepted = listener.accept() => Some(accepted),
        };
        // One attempt has one bridge: a second one could not know what the
        // first one's calls did.
        drop(listener);
        let _ = std::fs::remove_file(socket);
        let Some(accepted) = accepted else {
            return Ok(false);
        };
        let (stream, _) =
            accepted.map_err(|error| format!("the microVM bridge could not connect: {error}"))?;
        // SAFETY: geteuid has no preconditions.
        let user = unsafe { libc::geteuid() };
        if !stream.peer_cred().is_ok_and(|peer| peer.uid() == user) {
            return Err("another user connected to the microVM bridge socket".into());
        }
        self.relay(stream, stop, broken).await;
        self.settle().await
    }

    /// Pass messages until the attempt ends, the tunnel breaks, or the bridge
    /// leaves or sends something it must not.
    async fn relay(
        &mut self,
        stream: UnixStream,
        mut stop: oneshot::Receiver<()>,
        mut broken: watch::Receiver<bool>,
    ) {
        let (read, write) = stream.into_split();
        let (to_bridge, outgoing) = mpsc::channel(QUEUE);
        // Both end with the connection: the writer once `to_bridge` is dropped,
        // which closes the bridge's side, and the reader when the bridge exits.
        tokio::spawn(write_frames(write, outgoing));
        let (incoming, mut from_bridge) = mpsc::channel(1);
        tokio::spawn(read_frames(read, incoming));
        loop {
            tokio::select! {
                _ = &mut stop => return,
                () = broke(&mut broken) => return,
                frame = from_bridge.recv() => {
                    let Some(Ok(Frame { channel: Channel::Tool, payload })) = frame else {
                        return;
                    };
                    if self.on_request(&payload).await.is_err() {
                        return;
                    }
                }
                event = self.replies.recv() => {
                    let Some(ToolEvent::Reply(reply)) = event else {
                        return;
                    };
                    let Some(payload) = self.on_reply(reply) else {
                        continue;
                    };
                    let frame = Frame { channel: Channel::Tool, payload };
                    if to_bridge.send(frame).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    async fn on_request(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut request: Request = serde_json::from_slice(payload)?;
        // The bridge confined it already. Nothing here relies on that.
        request
            .confine(&self.workdir)
            .map_err(|reason| io::Error::other(reason.to_owned()))?;
        let bridge_id = request.id();
        let tunnel_id = if matches!(request, Request::Cancel { .. }) {
            let Some(tunnel_id) = self.open.remove(&bridge_id) else {
                return Ok(());
            };
            self.abandon(tunnel_id);
            tunnel_id
        } else {
            if self.open.contains_key(&bridge_id) {
                return Err(io::Error::other("the bridge reused a message ID"));
            }
            self.may_have_changed |= request.may_change_something();
            let tunnel_id = self.tunnel.register(self.events.clone());
            self.open.insert(bridge_id, tunnel_id);
            self.bridge_ids.insert(tunnel_id, bridge_id);
            tunnel_id
        };
        request.set_id(tunnel_id);
        self.tunnel
            .to_guest
            .send(Frame {
                channel: Channel::Tool,
                payload: serde_json::to_vec(&request)?,
            })
            .await
            .map_err(|_| io::Error::other("the guest connection was lost"))
    }

    /// The answer under the bridge's own id, or `None` when its call was
    /// cancelled while the answer was on its way.
    fn on_reply(&mut self, mut reply: super::messages::Reply) -> Option<Vec<u8>> {
        let tunnel_id = reply.id();
        let bridge_id = *self.bridge_ids.get(&tunnel_id)?;
        if reply.is_last() {
            self.bridge_ids.remove(&tunnel_id);
            self.open.remove(&bridge_id);
            self.tunnel.lock().remove(&tunnel_id);
        }
        reply.set_id(bridge_id);
        serde_json::to_vec(&reply).ok()
    }

    fn abandon(&mut self, tunnel_id: u64) {
        self.bridge_ids.remove(&tunnel_id);
        self.unsettled = true;
        // Its answer may still come and must not count as unasked for.
        if let Some(caller) = self.tunnel.lock().get_mut(&tunnel_id) {
            *caller = Caller::Gone;
        }
    }

    /// Cancel what is still open and wait until the guest has stopped it, so
    /// the next attempt or step never runs beside it.
    async fn settle(mut self) -> Result<bool, String> {
        // A tunnel that waits to deliver an answer here must not hold up the
        // others.
        self.replies.close();
        for (_, tunnel_id) in std::mem::take(&mut self.open) {
            self.abandon(tunnel_id);
            let cancel = Frame {
                channel: Channel::Tool,
                payload: json!({"type": "cancel", "id": tunnel_id})
                    .to_string()
                    .into_bytes(),
            };
            if self.tunnel.to_guest.send(cancel).await.is_err() {
                break;
            }
        }
        if self.unsettled {
            // The guest agent holds back every result until no process of an
            // earlier call is left, so any answer is that confirmation.
            self.tunnel
                .call(
                    "bash",
                    json!({
                        "command": "true",
                        "timeout": SETTLE_TIMEOUT_MS,
                        "run_in_background": false,
                    }),
                    SETTLE_TIMEOUT_MS,
                    None,
                )
                .await
                .map_err(|error| {
                    format!(
                        "the guest did not confirm that the attempt's commands stopped: {error}"
                    )
                })?;
        }
        Ok(self.may_have_changed)
    }
}

#[cfg(test)]
mod tests {
    use super::super::driver::TransportSession;
    use super::super::{egress, proxy};
    use super::*;
    use serde_json::Value;
    use tokio::io::DuplexStream;

    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
    }

    /// The far end of a tunnel, without its certificate and heartbeats.
    struct Guest {
        frames: mpsc::Receiver<io::Result<Frame>>,
        to_host: mpsc::Sender<Frame>,
    }

    impl Guest {
        async fn next(&mut self) -> Value {
            loop {
                let frame = ok(self
                    .frames
                    .recv()
                    .await
                    .unwrap_or_else(|| panic!("the tunnel closed")));
                if frame.channel == Channel::Tool {
                    return ok(serde_json::from_slice(&frame.payload));
                }
            }
        }

        async fn send(&self, message: Value) {
            send(&self.to_host, message).await;
        }
    }

    async fn send(to: &mpsc::Sender<Frame>, message: Value) {
        ok(to
            .send(Frame {
                channel: Channel::Tool,
                payload: message.to_string().into_bytes(),
            })
            .await);
    }

    fn ends(read: DuplexStream, write: DuplexStream) -> Guest {
        let (incoming, frames) = mpsc::channel(QUEUE);
        tokio::spawn(read_frames(read, incoming));
        let (to_host, outgoing) = mpsc::channel(QUEUE);
        tokio::spawn(write_frames(write, outgoing));
        Guest { frames, to_host }
    }

    fn tunnel() -> (Tunnel, Guest) {
        let (host_read, guest_write) = tokio::io::duplex(1 << 16);
        let (guest_read, host_write) = tokio::io::duplex(1 << 16);
        let policy = ok(egress::Policy::from_user_settings(&egress::UserSettings {
            mode: Some(egress::Mode::None),
            default_domains: false,
            allow: Vec::new(),
            translation: egress::TranslationSettings::Unknown,
        }));
        let relay = ok(proxy::Relay::new(
            policy,
            proxy::Upstream::system(),
            Box::new(|_| {}),
        ));
        let session = TransportSession {
            read: Box::new(host_read),
            write: Box::new(host_write),
            reaper: Box::new(|| Box::pin(async { Ok(()) })),
        };
        let tunnel = ok(Tunnel::start(session, Arc::new(relay)));
        (tunnel, ends(guest_read, guest_write))
    }

    struct Bridge {
        frames: mpsc::Receiver<io::Result<Frame>>,
        to_driver: mpsc::Sender<Frame>,
    }

    impl Bridge {
        async fn attach(socket: &Path) -> Self {
            let (read, write) = ok(UnixStream::connect(socket).await).into_split();
            let (incoming, frames) = mpsc::channel(QUEUE);
            tokio::spawn(read_frames(read, incoming));
            let (to_driver, outgoing) = mpsc::channel(QUEUE);
            tokio::spawn(write_frames(write, outgoing));
            Self { frames, to_driver }
        }

        async fn call(&self, id: u64, name: &str) {
            send(&self.to_driver, call(id, name)).await;
        }

        /// The next message, or `None` once the driver closed the connection.
        async fn next(&mut self) -> Option<Value> {
            let frame = self.frames.recv().await?.ok()?;
            Some(ok(serde_json::from_slice(&frame.payload)))
        }
    }

    fn call(id: u64, name: &str) -> Value {
        json!({"type": "call", "id": id, "name": name, "input": {"command": "work"},
            "session_id": "s", "message_id": "m", "tool_call_id": format!("t-{id}"),
            "working_dir": "/host/private"})
    }

    fn result(id: &Value, output: &str) -> Value {
        json!({"type": "result", "id": id, "output": output, "error": null})
    }

    async fn end(lease: Lease) -> Result<bool, String> {
        ok(tokio::task::spawn_blocking(move || lease.end()).await)
    }

    #[tokio::test]
    async fn two_bridges_with_the_same_ids_get_only_their_own_answers() {
        let directory = ok(tempfile::tempdir());
        let (tunnel, mut guest) = tunnel();
        let mut leases = Vec::new();
        let mut bridges = Vec::new();
        for name in ["one", "two"] {
            let socket = directory.path().join(name);
            leases.push(ok(tunnel.lend(socket.clone(), "/workspace".into())));
            bridges.push(Bridge::attach(&socket).await);
        }
        let mut seen = Vec::new();
        for bridge in &bridges {
            bridge.call(7, "read").await;
            seen.push(guest.next().await);
        }
        assert_ne!(seen[0]["id"], seen[1]["id"]);
        for request in &seen {
            assert_eq!(request["working_dir"], "/workspace", "{request}");
            assert!(!request.to_string().contains("/host/private"), "{request}");
        }
        guest.send(result(&seen[1]["id"], "second")).await;
        guest.send(result(&seen[0]["id"], "first")).await;
        for (bridge, output) in bridges.iter_mut().zip(["first", "second"]) {
            let reply = bridge
                .next()
                .await
                .unwrap_or_else(|| panic!("the bridge was closed"));
            assert_eq!(
                (&reply["id"], &reply["output"]),
                (&json!(7), &json!(output))
            );
        }
        for lease in leases {
            assert_eq!(end(lease).await, Ok(false), "reading changes nothing");
        }
        assert_eq!(ok(std::fs::read_dir(directory.path())).count(), 0);
    }

    #[tokio::test]
    async fn an_attempt_ends_only_after_the_guest_stopped_its_open_call() {
        let directory = ok(tempfile::tempdir());
        let socket = directory.path().join("socket");
        let (tunnel, mut guest) = tunnel();
        let lease = ok(tunnel.lend(socket.clone(), "/workspace".into()));
        let bridge = Bridge::attach(&socket).await;
        bridge.call(1, "bash").await;
        let open = guest.next().await["id"].clone();
        // jcode died, and its bridge with it.
        drop(bridge);
        assert_eq!(guest.next().await, json!({"type": "cancel", "id": open}));
        let barrier = guest.next().await;
        assert_eq!(barrier["input"]["command"], "true", "{barrier}");
        // An answer that was already on its way must not break the session.
        guest.send(result(&open, "late")).await;
        let ended = tokio::spawn(end(lease));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!ended.is_finished(), "the guest has not confirmed the stop");
        guest.send(result(&barrier["id"], "")).await;
        assert_eq!(ok(ended.await), Ok(true));
        assert!(!*tunnel.inner.broken.borrow());
    }

    #[tokio::test]
    async fn an_unconfirmed_stop_fails_the_attempt() {
        let directory = ok(tempfile::tempdir());
        let socket = directory.path().join("socket");
        let (tunnel, mut guest) = tunnel();
        let lease = ok(tunnel.lend(socket.clone(), "/workspace".into()));
        let bridge = Bridge::attach(&socket).await;
        bridge.call(1, "bash").await;
        guest.next().await;
        // The VM is gone.
        drop(guest);
        assert!(end(lease).await.is_err());
        drop(bridge);
        drop(tunnel);
    }

    #[tokio::test]
    async fn anything_but_a_workspace_tool_message_closes_the_bridge() {
        let proxy = Frame {
            channel: Channel::Proxy,
            payload: vec![0; 5],
        };
        let certificate = Frame {
            channel: Channel::Authority,
            payload: b"certificate".to_vec(),
        };
        let infer = json!({"type": "infer", "id": 1, "messages": []});
        let hook = json!({"type": "run_hook", "id": 1, "command": "true"});
        let tool = |message: &Value| Frame {
            channel: Channel::Tool,
            payload: message.to_string().into_bytes(),
        };
        for frame in [
            proxy,
            certificate,
            tool(&infer),
            tool(&hook),
            tool(&call(1, "webfetch")),
        ] {
            let directory = ok(tempfile::tempdir());
            let socket = directory.path().join("socket");
            let (tunnel, mut guest) = tunnel();
            let lease = ok(tunnel.lend(socket.clone(), "/workspace".into()));
            let mut bridge = Bridge::attach(&socket).await;
            ok(bridge.to_driver.send(frame).await);
            assert_eq!(bridge.next().await, None);
            // A second bridge cannot take over the attempt.
            assert!(UnixStream::connect(&socket).await.is_err());
            assert_eq!(end(lease).await, Ok(false));
            // Nothing arrived before the driver's own next call.
            let own = tunnel.inner.clone();
            tokio::spawn(async move { own.call("bash", json!({}), 1000, None).await.is_ok() });
            assert_eq!(guest.next().await["tool_call_id"], "microvm-call-1");
        }
    }
}
