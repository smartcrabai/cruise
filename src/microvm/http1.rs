//! Strict HTTP/1.1 message parsing for the host relay. Whatever two parsers
//! could read differently is an error: `InvalidData` for syntax and framing,
//! `FileTooLarge` for size.

use reqwest::header::{
    CONNECTION, CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue, TRANSFER_ENCODING,
};
use std::io::{self, ErrorKind};
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _};

const MAX_HEAD: usize = 64 * 1024;
const MAX_PIECE: u64 = 64 * 1024;

pub(super) struct Head {
    pub(super) first_line: Vec<u8>,
    pub(super) headers: HeaderMap,
}

/// Read the first line and all headers of one message.
pub(super) async fn read_head(input: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Head> {
    let mut left = MAX_HEAD;
    let first_line = read_line(input, &mut left).await?;
    let mut headers = HeaderMap::new();
    loop {
        let line = read_line(input, &mut left).await?;
        if line.is_empty() {
            return Ok(Head {
                first_line,
                headers,
            });
        }
        // A folded line starts with a space, which no header name can contain.
        let colon = line.iter().position(|&byte| byte == b':');
        let (name, value) = line.split_at(colon.ok_or(ErrorKind::InvalidData)?);
        let name = HeaderName::from_bytes(name).map_err(|_| ErrorKind::InvalidData)?;
        let value =
            HeaderValue::from_bytes(trim(&value[1..])).map_err(|_| ErrorKind::InvalidData)?;
        headers
            .try_append(name, value)
            .map_err(|_| ErrorKind::FileTooLarge)?;
    }
}

/// Without the optional whitespace around a value. Other control characters
/// stay, so that they are refused.
fn trim(mut value: &[u8]) -> &[u8] {
    while let [b' ' | b'\t', rest @ ..] | [rest @ .., b' ' | b'\t'] = value {
        value = rest;
    }
    value
}

/// One line without its CRLF, charged to `left`.
async fn read_line(
    input: &mut (impl AsyncBufRead + Unpin),
    left: &mut usize,
) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut bounded = (&mut *input).take(*left as u64);
    bounded.read_until(b'\n', &mut line).await?;
    *left -= line.len();
    if line.ends_with(b"\r\n") {
        line.truncate(line.len() - 2);
        Ok(line)
    } else if line.ends_with(b"\n") {
        Err(ErrorKind::InvalidData.into())
    } else if *left == 0 {
        Err(ErrorKind::FileTooLarge.into())
    } else {
        Err(ErrorKind::UnexpectedEof.into())
    }
}

/// Whether `Connection` names this option.
pub(super) fn connection_has(headers: &HeaderMap, option: &str) -> bool {
    headers.get_all(CONNECTION).iter().any(|value| {
        value
            .as_bytes()
            .split(|&byte| byte == b',')
            .any(|token| trim(token).eq_ignore_ascii_case(option.as_bytes()))
    })
}

/// A message body as its headers frame it.
pub(super) enum Body {
    /// Bytes left.
    Length(u64),
    /// Bytes left in the current chunk, or `None` before the first one.
    Chunked(Option<u64>),
    UntilClose,
}

impl Body {
    /// `None` when no header frames a body. Repeated and combined framing
    /// headers are errors, even when they agree.
    pub(super) fn framed(headers: &HeaderMap) -> io::Result<Option<Self>> {
        let mut lengths = headers.get_all(CONTENT_LENGTH).iter();
        let mut encodings = headers.get_all(TRANSFER_ENCODING).iter();
        match (
            lengths.next(),
            lengths.next(),
            encodings.next(),
            encodings.next(),
        ) {
            (None, None, None, None) => Ok(None),
            (Some(length), None, None, None) => {
                number(length.as_bytes(), 10).map(|length| Some(Self::Length(length)))
            }
            (None, None, Some(encoding), None)
                if encoding.as_bytes().eq_ignore_ascii_case(b"chunked") =>
            {
                Ok(Some(Self::Chunked(None)))
            }
            _ => Err(ErrorKind::InvalidData.into()),
        }
    }

    /// The next bytes, or none at the end. A body that ends early is an error.
    pub(super) async fn next(
        &mut self,
        input: &mut (impl AsyncBufRead + Unpin),
    ) -> io::Result<Vec<u8>> {
        if let Self::Chunked(left @ (None | Some(0))) = self {
            let mut limit = MAX_HEAD;
            if left.is_some() && !read_line(input, &mut limit).await?.is_empty() {
                return Err(ErrorKind::InvalidData.into());
            }
            let line = read_line(input, &mut limit).await?;
            let size = line.split(|&byte| byte == b';').next().unwrap_or_default();
            let size = number(size.trim_ascii_end(), 16)?;
            if size == 0 {
                // Nothing uses trailers, so they end here.
                while !read_line(input, &mut limit).await?.is_empty() {}
                *self = Self::Length(0);
            } else {
                *left = Some(size);
            }
        }
        let left = match self {
            Self::Length(left) => Some(left),
            Self::Chunked(left) => left.as_mut(),
            Self::UntilClose => None,
        };
        let wanted = left
            .as_ref()
            .map_or(MAX_PIECE, |left| MAX_PIECE.min(**left));
        if wanted == 0 {
            // Even an empty read could wait for the next message.
            return Ok(Vec::new());
        }
        let mut piece = vec![0; usize::try_from(wanted).map_err(io::Error::other)?];
        let read = input.read(&mut piece).await?;
        piece.truncate(read);
        if let Some(left) = left {
            if read == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            *left -= read as u64;
        }
        Ok(piece)
    }
}

/// Digits only. The standard parser would also take a sign.
pub(super) fn number(digits: &[u8], radix: u32) -> io::Result<u64> {
    std::str::from_utf8(digits)
        .ok()
        .filter(|digits| digits.chars().all(|digit| digit.is_digit(radix)))
        .and_then(|digits| u64::from_str_radix(digits, radix).ok())
        .ok_or_else(|| ErrorKind::InvalidData.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn body(framing: &str, mut raw: &[u8]) -> io::Result<Vec<u8>> {
        let head = format!("first\r\n{framing}\r\n");
        let head = read_head(&mut head.as_bytes()).await?;
        let mut body = Body::framed(&head.headers)?.unwrap_or(Body::UntilClose);
        let mut whole = Vec::new();
        loop {
            let piece = body.next(&mut raw).await?;
            if piece.is_empty() {
                return Ok(whole);
            }
            whole.extend(piece);
        }
    }

    #[tokio::test]
    async fn bodies_end_where_their_framing_says() -> io::Result<()> {
        let chunked = "Transfer-Encoding: chunked\r\n";
        assert_eq!(body("Content-Length: 2\r\n", b"okmore").await?, b"ok");
        assert_eq!(body("", b"to the end").await?, b"to the end");
        assert_eq!(
            body(chunked, b"2;a=b\r\nhe\r\n3\r\nllo\r\n0\r\nX: y\r\n\r\nmore").await?,
            b"hello"
        );
        for (framing, raw, expected) in [
            (
                "Content-Length: 3\r\n",
                &b"ok"[..],
                ErrorKind::UnexpectedEof,
            ),
            (chunked, b"2\r\nok\r\n", ErrorKind::UnexpectedEof),
            (chunked, b"2\r\nokay\r\n0\r\n\r\n", ErrorKind::InvalidData),
            (chunked, b"+2\r\nok\r\n0\r\n\r\n", ErrorKind::InvalidData),
            (chunked, b"2\nok\r\n0\r\n\r\n", ErrorKind::InvalidData),
        ] {
            let error = body(framing, raw).await.err();
            assert_eq!(error.map(|error| error.kind()), Some(expected), "{raw:?}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn heads_have_a_size_limit_and_no_bare_line_endings() {
        for (raw, expected) in [
            (vec![b'x'; MAX_HEAD + 1], ErrorKind::FileTooLarge),
            (b"first\nA: b\r\n\r\n".to_vec(), ErrorKind::InvalidData),
            (b"first\r\nA: b\r\r\n\r\n".to_vec(), ErrorKind::InvalidData),
            (b"first\r\nA: b\r\n".to_vec(), ErrorKind::UnexpectedEof),
        ] {
            let error = read_head(&mut raw.as_slice()).await.err();
            assert_eq!(error.map(|error| error.kind()), Some(expected));
        }
    }
}
