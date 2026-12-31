//! Tool and relay channels multiplexed over one bidirectional byte stream.
//!
//! A frame is one channel byte, a big-endian `u32` payload length and the
//! payload. Nothing here depends on what carries the bytes.

use std::io::{self, Read};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Holds the largest accepted image batch as base64, plus its text.
pub(super) const MAX_TOOL_FRAME: usize = 48 * 1024 * 1024;
/// The other channels carry byte streams, so their frames only need to be chunks.
/// Short ones let tool frames in between.
pub(super) const MAX_RELAY_FRAME: usize = 64 * 1024;
/// Time for one started frame to cross the stream in either direction.
const FRAME_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Channel {
    /// One JSON message per frame.
    Tool,
    /// Bytes of the newline-delimited relay protocol.
    Relay,
    /// One message about one of the guest's proxy connections.
    Proxy,
    /// The certificate of the host relay's authority. The host's first frame.
    Authority,
}

impl Channel {
    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            1 => Some(Self::Tool),
            2 => Some(Self::Relay),
            3 => Some(Self::Proxy),
            4 => Some(Self::Authority),
            _ => None,
        }
    }

    fn byte(self) -> u8 {
        match self {
            Self::Tool => 1,
            Self::Relay => 2,
            Self::Proxy => 3,
            Self::Authority => 4,
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Tool => MAX_TOOL_FRAME,
            Self::Relay | Self::Proxy | Self::Authority => MAX_RELAY_FRAME,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Frame {
    pub(super) channel: Channel,
    pub(super) payload: Vec<u8>,
}

/// The next frame, or `None` when the stream ended between frames. An idle
/// stream may wait forever, a started frame may not.
async fn read_frame(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Frame>> {
    let mut channel = [0];
    if stream.read(&mut channel).await? == 0 {
        return Ok(None);
    }
    let channel =
        Channel::from_byte(channel[0]).ok_or_else(|| io::Error::other("unknown tunnel channel"))?;
    timeout(FRAME_DEADLINE, async {
        let length = stream.read_u32().await?;
        if usize::try_from(length).map_err(io::Error::other)? > channel.limit() {
            return Err(io::Error::other("oversized tunnel frame"));
        }
        // Grows with the bytes that arrive, never ahead of them.
        let mut payload = Vec::new();
        stream
            .take(u64::from(length))
            .read_to_end(&mut payload)
            .await?;
        if payload.len() as u64 != u64::from(length) {
            return Err(io::Error::other("incomplete tunnel frame"));
        }
        Ok(Some(Frame { channel, payload }))
    })
    .await
    .map_err(|_| io::Error::other("tunnel frame deadline expired"))?
}

async fn write_frame(stream: &mut (impl AsyncWrite + Unpin), frame: &Frame) -> io::Result<()> {
    if frame.payload.len() > frame.channel.limit() {
        return Err(io::Error::other("oversized tunnel frame"));
    }
    let length = u32::try_from(frame.payload.len()).map_err(io::Error::other)?;
    timeout(FRAME_DEADLINE, async {
        stream.write_u8(frame.channel.byte()).await?;
        stream.write_u32(length).await?;
        stream.write_all(&frame.payload).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| io::Error::other("tunnel write deadline expired"))?
}

/// Read frames until the stream ends or fails. A failure is the last item.
/// Runs as its own task, because dropping a partial read would lose its bytes.
pub(super) async fn read_frames(
    mut stream: impl AsyncRead + Unpin,
    frames: mpsc::Sender<io::Result<Frame>>,
) {
    while let Some(frame) = read_frame(&mut stream).await.transpose() {
        let failed = frame.is_err();
        if frames.send(frame).await.is_err() || failed {
            return;
        }
    }
}

/// Write queued frames until every sender is gone.
pub(super) async fn write_frames(
    mut stream: impl AsyncWrite + Unpin,
    mut frames: mpsc::Receiver<Frame>,
) -> io::Result<()> {
    while let Some(frame) = frames.recv().await {
        write_frame(&mut stream, &frame).await?;
    }
    Ok(())
}

/// The relay channel's incoming bytes as a blocking stream.
pub(super) struct RelayReader {
    chunks: mpsc::Receiver<Vec<u8>>,
    current: io::Cursor<Vec<u8>>,
}

impl RelayReader {
    pub(super) fn new(chunks: mpsc::Receiver<Vec<u8>>) -> Self {
        Self {
            chunks,
            current: io::Cursor::default(),
        }
    }
}

impl io::Read for RelayReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let read = Read::read(&mut self.current, buffer)?;
            if read > 0 || buffer.is_empty() {
                return Ok(read);
            }
            match self.chunks.blocking_recv() {
                Some(chunk) => self.current = io::Cursor::new(chunk),
                None => return Ok(0),
            }
        }
    }
}

/// Queues each write as relay frames. Buffer it to avoid tiny frames.
pub(super) struct RelayWriter(pub(super) mpsc::Sender<Frame>);

impl io::Write for RelayWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let payload = &bytes[..bytes.len().min(MAX_RELAY_FRAME)];
        self.0
            .blocking_send(Frame {
                channel: Channel::Relay,
                payload: payload.to_vec(),
            })
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(payload.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One newline-terminated line without its newline, or `None` at the end.
pub(super) async fn read_line(
    input: &mut (impl tokio::io::AsyncBufRead + Unpin),
    limit: usize,
) -> io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncBufReadExt as _;

    let mut line = Vec::new();
    let mut bounded = input.take(limit as u64 + 1);
    if bounded.read_until(b'\n', &mut line).await? == 0 {
        return Ok(None);
    }
    if line.pop() != Some(b'\n') {
        return Err(io::Error::other("oversized or incomplete line"));
    }
    Ok(Some(line))
}

/// Read tool messages until the input ends or fails. A failure is the last item.
pub(super) async fn read_lines(
    mut input: impl tokio::io::AsyncBufRead + Unpin,
    lines: mpsc::Sender<io::Result<Vec<u8>>>,
) {
    while let Some(line) = read_line(&mut input, MAX_TOOL_FRAME).await.transpose() {
        let failed = line.is_err();
        if lines.send(line).await.is_err() || failed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
        result.unwrap_or_else(|error| panic!("{error:?}"))
    }

    fn error<T: std::fmt::Debug>(result: io::Result<T>) -> String {
        match result {
            Ok(value) => panic!("expected an error, got {value:?}"),
            Err(error) => error.to_string(),
        }
    }

    #[tokio::test]
    async fn both_channels_share_one_stream_in_order() {
        let (mut near, mut far) = duplex(16);
        let frames = [
            (Channel::Relay, vec![7; MAX_RELAY_FRAME]),
            (Channel::Tool, b"{}".to_vec()),
            (Channel::Relay, Vec::new()),
        ]
        .map(|(channel, payload)| Frame { channel, payload });
        let write = async {
            for frame in &frames {
                ok(write_frame(&mut near, frame).await);
            }
            drop(near);
        };
        let read = async {
            for frame in &frames {
                assert_eq!(ok(read_frame(&mut far).await).as_ref(), Some(frame));
            }
            assert_eq!(ok(read_frame(&mut far).await), None);
        };
        tokio::join!(write, read);
    }

    #[tokio::test]
    async fn an_oversized_length_is_refused_before_any_payload_arrives() {
        for channel in [Channel::Tool, Channel::Relay] {
            let (mut near, mut far) = duplex(64);
            ok(near.write_u8(channel.byte()).await);
            let length = ok(u32::try_from(channel.limit() + 1));
            ok(near.write_u32(length).await);
            assert_eq!(error(read_frame(&mut far).await), "oversized tunnel frame");
        }
    }

    #[tokio::test]
    async fn unknown_channels_and_cut_frames_are_errors() {
        let (mut near, mut far) = duplex(64);
        ok(near.write_all(&[255]).await);
        assert_eq!(error(read_frame(&mut far).await), "unknown tunnel channel");
        let (mut near, mut far) = duplex(64);
        ok(near.write_all(&[1, 0, 0, 0, 2, b'x']).await);
        drop(near);
        assert_eq!(error(read_frame(&mut far).await), "incomplete tunnel frame");
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_started_frame_has_a_deadline() {
        let (mut near, mut far) = duplex(64);
        assert!(
            timeout(FRAME_DEADLINE * 10, read_frame(&mut far))
                .await
                .is_err(),
            "an idle stream must stay open"
        );
        ok(near.write_all(&[1, 0, 0, 0, 2, b'x']).await);
        assert_eq!(
            error(read_frame(&mut far).await),
            "tunnel frame deadline expired"
        );
    }
}
