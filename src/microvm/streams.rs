//! The guest's proxy connections, multiplexed over the tunnel's proxy channel.
//!
//! A message is one kind byte, a big-endian `u32` stream ID and data. Each side
//! sends one data message per stream and then waits for its acknowledgement, so
//! a stalled connection holds up neither the tunnel nor the other connections.

use super::proxy::Relay;
use super::tunnel::{Channel, Frame, MAX_RELAY_FRAME};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::time::{sleep, timeout};

const HEADER: usize = 5;
const MAX_DATA: usize = MAX_RELAY_FRAME - HEADER;
const MAX_STREAMS: usize = 128;
/// Time for a guest program to notice that its connection was closed.
const LINGER: Duration = Duration::from_secs(2);

/// Only the guest opens streams.
const OPEN: u8 = 0;
const DATA: u8 = 1;
/// The last data message was written out.
const ACK: u8 = 2;
/// The guest program sends no more, but still reads.
const END: u8 = 3;
/// The sender forgot the stream. Later messages about it mean nothing.
const CLOSE: u8 = 4;

struct Inbox {
    /// `None` is the peer's `END`.
    data: mpsc::Sender<Option<Vec<u8>>>,
    acks: mpsc::Sender<()>,
    /// Dropped with this entry, which tells the stream that it is gone.
    _open: oneshot::Sender<()>,
}

/// One end of all streams. The peer's messages go to `receive`.
#[derive(Clone)]
pub(super) struct Streams {
    to_peer: mpsc::Sender<Frame>,
    open: Arc<Mutex<HashMap<u32, Inbox>>>,
}

pub(super) struct Stream {
    id: u32,
    streams: Streams,
    data: mpsc::Receiver<Option<Vec<u8>>>,
    acks: mpsc::Receiver<()>,
    /// Resolves once the entry of this stream is removed.
    removed: oneshot::Receiver<()>,
}

fn closed() -> io::Error {
    io::ErrorKind::BrokenPipe.into()
}

impl Streams {
    pub(super) fn new(to_peer: mpsc::Sender<Frame>) -> Self {
        Self {
            to_peer,
            open: Arc::default(),
        }
    }

    fn open(&self) -> MutexGuard<'_, HashMap<u32, Inbox>> {
        self.open.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn insert(&self, id: u32) -> Stream {
        let (data, incoming) = mpsc::channel(1);
        let (acks, acknowledged) = mpsc::channel(1);
        let (open, removed) = oneshot::channel();
        self.open().insert(
            id,
            Inbox {
                data,
                acks,
                _open: open,
            },
        );
        Stream {
            id,
            streams: self.clone(),
            data: incoming,
            acks: acknowledged,
            removed,
        }
    }

    async fn send(&self, kind: u8, id: u32, data: &[u8]) -> io::Result<()> {
        let payload = [&[kind][..], &id.to_be_bytes(), data].concat();
        let frame = Frame {
            channel: Channel::Proxy,
            payload,
        };
        self.to_peer.send(frame).await.map_err(|_| closed())
    }

    /// Take one message without ever waiting for a connection. An error means
    /// that the peer broke the protocol.
    fn receive(&self, payload: &[u8]) -> io::Result<Option<u32>> {
        use mpsc::error::TrySendError;

        let Some((&[kind, a, b, c, d], data)) = payload.split_first_chunk::<HEADER>() else {
            return Err(io::Error::other("incomplete proxy message"));
        };
        let id = u32::from_be_bytes([a, b, c, d]);
        let mut open = self.open();
        let full = match (kind, open.get(&id)) {
            (OPEN, None) if open.len() < MAX_STREAMS => return Ok(Some(id)),
            // Its last messages can cross with the end of a stream.
            (DATA | ACK | END | CLOSE, None) => false,
            (DATA | END, Some(inbox)) => {
                let message = (kind == DATA).then(|| data.to_vec());
                matches!(inbox.data.try_send(message), Err(TrySendError::Full(_)))
            }
            (ACK, Some(inbox)) => matches!(inbox.acks.try_send(()), Err(TrySendError::Full(()))),
            (CLOSE, Some(_)) => {
                open.remove(&id);
                false
            }
            _ => return Err(io::Error::other("unexpected proxy message")),
        };
        if full {
            return Err(io::Error::other("unacknowledged proxy data"));
        }
        Ok(None)
    }

    /// Host end: take one message and serve a new stream with the relay.
    pub(super) fn receive_from_guest(&self, payload: &[u8], relay: &Arc<Relay>) -> io::Result<()> {
        if let Some(id) = self.receive(payload)? {
            let relay = relay.clone();
            let stream = self.insert(id);
            tokio::spawn(async move {
                stream
                    .serve(async |guest| {
                        // The guest already got a refusal, and the caller its record.
                        let _ = relay.serve(Box::new(guest)).await;
                    })
                    .await;
            });
        }
        Ok(())
    }

    /// Guest end: take one message. The host opens no streams.
    pub(super) fn receive_from_host(&self, payload: &[u8]) -> io::Result<()> {
        match self.receive(payload)? {
            None => Ok(()),
            Some(_) => Err(io::Error::other("the host opened a proxy stream")),
        }
    }

    /// Guest end: carry every connection to this listener.
    pub(super) async fn listen(self, listener: TcpListener) {
        let slots = Arc::new(Semaphore::new(MAX_STREAMS));
        let mut id = 0_u32;
        while let Ok(slot) = slots.clone().acquire_owned().await {
            let Ok((client, _)) = listener.accept().await else {
                // For example, no file descriptor is left right now.
                sleep(Duration::from_millis(100)).await;
                continue;
            };
            id = id.wrapping_add(1);
            let stream = self.insert(id);
            if self.send(OPEN, id, &[]).await.is_err() {
                return;
            }
            tokio::spawn(async move {
                stream.carry(client).await;
                drop(slot);
            });
        }
    }
}

impl Stream {
    /// Carry a guest program's connection until either side is done with it.
    async fn carry(mut self, client: TcpStream) {
        let (mut input, mut output) = client.into_split();
        let send = async {
            upload(&mut input, self.id, &self.streams, &mut self.acks).await?;
            self.streams.send(END, self.id, &[]).await?;
            std::future::pending::<io::Result<()>>().await
        };
        let _ = tokio::select! {
            result = send => result,
            result = download(&mut output, self.id, &self.streams, &mut self.data) => result,
        };
        self.forget().await;
        let _ = output.shutdown().await;
        // Closing with unread input would reset the connection, and the program
        // could lose the end of its response.
        let _ = timeout(LINGER, tokio::io::copy(&mut input, &mut tokio::io::sink())).await;
    }

    /// Serve the host end until the server is done or the guest is gone.
    async fn serve(mut self, server: impl AsyncFnOnce(tokio::io::DuplexStream)) {
        let (near, far) = tokio::io::duplex(MAX_DATA);
        let (mut input, mut output) = tokio::io::split(near);
        let serve = async {
            server(far).await;
            // What it wrote last is still on its way through `upload`.
            std::future::pending::<()>().await;
        };
        let receive = async {
            let received = download(&mut output, self.id, &self.streams, &mut self.data).await;
            if received.is_err() {
                // The server reads no more, but may still have written a reply.
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            () = serve => {}
            () = receive => {}
            _ = upload(&mut input, self.id, &self.streams, &mut self.acks) => {}
            // The guest closed the stream. The server may be waiting on an
            // origin, and must not outlive the slot it occupied.
            _ = &mut self.removed => {}
        }
        self.forget().await;
    }

    async fn forget(&self) {
        // Remove it first: the guest may use its slot again after this message.
        self.streams.open().remove(&self.id);
        let _ = self.streams.send(CLOSE, self.id, &[]).await;
    }
}

/// Send everything from `input`, one acknowledged message at a time.
async fn upload(
    input: &mut (impl AsyncRead + Unpin),
    id: u32,
    streams: &Streams,
    acks: &mut mpsc::Receiver<()>,
) -> io::Result<()> {
    let mut buffer = vec![0; MAX_DATA];
    loop {
        let read = input.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        streams.send(DATA, id, &buffer[..read]).await?;
        acks.recv().await.ok_or_else(closed)?;
    }
}

/// Write everything that arrives until the peer closes the stream.
async fn download(
    output: &mut (impl AsyncWrite + Unpin),
    id: u32,
    streams: &Streams,
    data: &mut mpsc::Receiver<Option<Vec<u8>>>,
) -> io::Result<()> {
    while let Some(message) = data.recv().await {
        if let Some(bytes) = message {
            output.write_all(&bytes).await?;
            output.flush().await?;
            streams.send(ACK, id, &[]).await?;
        } else {
            output.shutdown().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(kind: u8, id: u32) -> Vec<u8> {
        [&[kind][..], &id.to_be_bytes()].concat()
    }

    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|error| panic!("{error:?}"))
    }

    /// A server that never reads holds up neither its peer's messages nor the
    /// other streams, and at most one data message waits for it.
    #[tokio::test]
    async fn a_stalled_stream_does_not_block_another() {
        let (to_peer, mut sent) = mpsc::channel(16);
        let streams = Streams::new(to_peer);
        for id in [1, 2] {
            assert_eq!(ok(streams.receive(&message(OPEN, id))), Some(id));
            let stream = streams.insert(id);
            tokio::spawn(stream.serve(async move |mut guest| {
                if id == 1 {
                    std::future::pending::<()>().await;
                }
                let mut request = [0; 2];
                ok(guest.read_exact(&mut request).await);
                ok(guest.write_all(b"reply").await);
            }));
        }
        let data = |id, bytes: &[u8]| [&message(DATA, id), bytes].concat();
        // The first message fills the stalled server's buffer.
        for _ in 0..3 {
            let _ = streams.receive(&data(1, &vec![0; MAX_DATA]));
            tokio::task::yield_now().await;
        }
        assert!(streams.receive(&data(1, b"x")).is_err());
        ok(streams.receive(&data(2, b"hi")));

        let mut replied = Vec::new();
        while replied.last() != Some(&message(CLOSE, 2)) {
            let frame = ok(timeout(Duration::from_secs(5), sent.recv()).await);
            let payload = frame.map(|frame| frame.payload).unwrap_or_default();
            if payload.starts_with(&message(DATA, 2)) {
                ok(streams.receive(&message(ACK, 2)));
            }
            replied.push(payload);
        }
        assert!(replied.contains(&data(2, b"reply")));
        ok(streams.receive(&message(DATA, 2)));
    }

    /// Otherwise a guest could close and reopen streams to collect server tasks
    /// and their upstream connections beyond `MAX_STREAMS`.
    #[tokio::test]
    async fn closing_a_stream_ends_its_server() {
        let (to_peer, _sent) = mpsc::channel(16);
        let streams = Streams::new(to_peer);
        assert_eq!(ok(streams.receive(&message(OPEN, 1))), Some(1));
        let stream = streams.insert(1);
        let served = tokio::spawn(stream.serve(async |_guest| std::future::pending().await));
        // The second message blocks the download on the server's full buffer.
        for _ in 0..2 {
            let data = [&message(DATA, 1), &vec![0; MAX_DATA][..]].concat();
            ok(streams.receive(&data));
            tokio::task::yield_now().await;
        }
        ok(streams.receive(&message(CLOSE, 1)));
        ok(ok(timeout(Duration::from_secs(5), served).await));
    }

    #[tokio::test]
    async fn streams_are_limited_and_unknown_messages_are_errors() {
        let (to_peer, _sent) = mpsc::channel(1);
        let streams = Streams::new(to_peer);
        let last = ok(u32::try_from(MAX_STREAMS));
        let held: Vec<_> = (0..last)
            .filter_map(|id| ok(streams.receive(&message(OPEN, id))))
            .map(|id| streams.insert(id))
            .collect();
        assert_eq!(held.len(), MAX_STREAMS);
        for refused in [message(OPEN, last), message(9, 0), vec![DATA, 0]] {
            assert!(streams.receive(&refused).is_err(), "{refused:?}");
        }
        ok(streams.receive(&message(CLOSE, 0)));
        assert!(streams.receive(&message(OPEN, 1)).is_err(), "still open");
        assert_eq!(ok(streams.receive(&message(OPEN, 0))), Some(0));
        assert!(streams.receive_from_host(&message(OPEN, 0)).is_err());
    }
}
