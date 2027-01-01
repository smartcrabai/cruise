//! Host end of a microVM tunnel. It carries this process's stdin and stdout over
//! one WebSocket to the VM's endpoint, in both directions, and nothing else.
//!
//! The bridge runs it as its guest command. The bridge's command file names
//! `cruise internal microvm-connect --config <file>`, with an absolute path to
//! the cruise binary, because the bridge starts that command with a cleared
//! environment. The token is read from the config file only, never from argv.

use super::GUEST_PORT;
use super::controller::ProbeOutcome;
use super::serve::CHUNK;
use futures::future::BoxFuture;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use std::io::{self, Read as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{Bytes, Message};
use url::{Host, Url};

/// The header that carries the auth token from `CreateMicrovmAuthToken`. HTTP
/// header names are case-insensitive. The lowercase form is what `http` needs
/// for static names.
pub const AUTH_HEADER: &str = "x-aws-proxy-auth";
const IDENTITY_PATH: &str = "/identity";
const PROBE_DEADLINE: Duration = Duration::from_secs(10);
/// A URL and a token, so the config is small.
const MAX_CONFIG: u64 = 16 * 1024;
const CONFIG_REFUSED: &str =
    "the connect config must be a regular file owned by this user with mode 0600";
const PLAINTEXT_REFUSED: &str = "a plaintext tunnel URL is allowed only to loopback";

#[derive(clap::Args, Debug)]
pub struct ConnectArgs {
    /// JSON object `{"url": "wss://…/tunnel", "token": "…"}`: the VM endpoint's
    /// tunnel URL and its auth token. Only this user may read the file (mode 0600).
    #[arg(long)]
    config: PathBuf,
}

/// No `Debug`: the token must never reach a log.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    url: String,
    token: String,
}

/// Relays stdio over the tunnel until either side ends. Returns the exit code,
/// which is 0 only when the VM closed the session normally.
#[must_use]
pub fn run(args: &ConnectArgs) -> i32 {
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .and_then(|runtime| {
            let result = runtime.block_on(connect(args));
            // A read of the real stdin cannot be cancelled, so do not wait for it.
            runtime.shutdown_background();
            result
        });
    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("cruise: microVM connect failed: {error}");
            1
        }
    }
}

async fn connect(args: &ConnectArgs) -> io::Result<()> {
    let config = read_config(&args.config)?;
    let url =
        Url::parse(&config.url).map_err(|_| io::Error::other("the tunnel URL is not valid"))?;
    let host = url
        .host_str()
        .ok_or_else(|| io::Error::other("the tunnel URL has no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = url
        .port_or_known_default()
        .ok_or_else(|| io::Error::other("the tunnel URL has no port"))?;
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|_| io::Error::other("the tunnel URL is not valid"))?;
    request.headers_mut().insert(
        AUTH_HEADER,
        HeaderValue::from_str(&config.token)
            .map_err(|_| io::Error::other("the auth token is not a valid header value"))?,
    );
    // The ingress proxy is measured to require its own subprotocols on the
    // WebSocket handshake: the marker, the credentials, and the guest port.
    // Without the marker the proxy closes opaque 1006 even when the header
    // carries a valid token. The guest serves only GUEST_PORT.
    let subprotocols = format!(
        "lambda-microvms, lambda-microvms.authentication.{}, lambda-microvms.port.{GUEST_PORT}",
        config.token
    );
    request.headers_mut().insert(
        "Sec-WebSocket-Protocol",
        HeaderValue::from_str(&subprotocols)
            .map_err(|_| io::Error::other("the auth token is not subprotocol-legal"))?,
    );
    let tcp = TcpStream::connect((host, port)).await?;
    tcp.set_nodelay(true)?;
    match url.scheme() {
        "ws" if plaintext_allowed(&url) => session(handshake(request, tcp).await?).await,
        "ws" => Err(io::Error::other(PLAINTEXT_REFUSED)),
        "wss" => {
            let name = ServerName::try_from(host.to_owned()).map_err(io::Error::other)?;
            let tls = tls_connector()?.connect(name, tcp).await?;
            session(handshake(request, tls).await?).await
        }
        _ => Err(io::Error::other("the tunnel URL must use ws or wss")),
    }
}

/// Reads the config. Only this user may own the file, and no error repeats its
/// contents.
fn read_config(path: &Path) -> io::Result<Config> {
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| io::Error::other(CONFIG_REFUSED))?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let owner = unsafe { libc::geteuid() };
    if !metadata.is_file() || metadata.uid() != owner || metadata.mode() & 0o777 != 0o600 {
        return Err(io::Error::other(CONFIG_REFUSED));
    }
    let mut text = Vec::new();
    (&mut file).take(MAX_CONFIG + 1).read_to_end(&mut text)?;
    if u64::try_from(text.len()).map_err(io::Error::other)? > MAX_CONFIG {
        return Err(io::Error::other("the connect config is too large"));
    }
    serde_json::from_slice(&text)
        .map_err(|_| io::Error::other("the connect config is not a valid object"))
}

/// Plaintext carries the token in the clear, so it is allowed only to loopback.
/// A config that names any other host with `ws` or `http` is refused.
#[must_use]
pub fn plaintext_allowed(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    }
}

fn tls_connector() -> io::Result<TlsConnector> {
    let provider = Arc::new(crypto::aws_lc_rs::default_provider());
    let mut roots = RootCertStore::empty();
    for root in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
        roots.add(root.clone()).map_err(io::Error::other)?;
    }
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(config)))
}

async fn handshake<S>(request: Request, stream: S) -> io::Result<WebSocketStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (socket, _response) = tokio_tungstenite::client_async(request, stream)
        .await
        .map_err(|error| io::Error::other(format!("the tunnel handshake failed: {error}")))?;
    Ok(socket)
}

/// Both directions run until the VM closes the session. Stdin ending closes
/// the tunnel from this side, and the VM then answers with its own close.
async fn session<S>(socket: WebSocketStream<S>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (sink, stream) = socket.split();
    let upload = tokio::spawn(send_stdin(sink));
    let outcome = receive(stream).await;
    upload.abort();
    outcome
}

async fn send_stdin<S>(mut sink: SplitSink<WebSocketStream<S>, Message>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stdin = tokio::io::stdin();
    let mut buffer = vec![0; CHUNK];
    loop {
        let read = stdin.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        sink.send(Message::Binary(Bytes::copy_from_slice(&buffer[..read])))
            .await
            .map_err(io::Error::other)?;
    }
    sink.send(Message::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    })))
    .await
    .map_err(io::Error::other)
}

/// Writes the VM's binary messages to stdout. Only a normal close ends the
/// session without an error.
async fn receive<S>(mut stream: SplitStream<WebSocketStream<S>>) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut stdout = tokio::io::stdout();
    while let Some(message) = stream.next().await {
        match message.map_err(io::Error::other)? {
            Message::Binary(bytes) => {
                stdout.write_all(&bytes).await?;
                stdout.flush().await?;
            }
            Message::Close(Some(frame)) if frame.code == CloseCode::Normal => return Ok(()),
            Message::Close(frame) => {
                // The endpoint puts the guest's own error in the reason. It is the
                // only diagnosis channel, so it must reach the user.
                let detail = frame
                    .and_then(|frame| {
                        let reason = frame.reason.to_string();
                        (!reason.is_empty()).then_some(reason)
                    })
                    .unwrap_or_else(|| "no reason given".to_owned());
                return Err(io::Error::other(format!(
                    "the VM ended the session with an error: {detail}"
                )));
            }
            Message::Text(_) => {
                return Err(io::Error::other("the VM sent a text message"));
            }
            _ => {}
        }
    }
    Err(io::Error::other("the tunnel closed without a close frame"))
}

/// The identity probe for one VM, through its endpoint: `GET /identity` with the
/// auth token. `Match` means the VM answered with `nonce`, `Mismatch` means it
/// answered with something else, and `Unreachable` covers every other outcome,
/// including a 503 from a VM that has not received its run hook yet.
///
/// The controller's `IdentityProbe` resolves `endpoint` and `token` for a VM
/// id, then calls this.
pub fn probe_identity<'a>(
    endpoint: &'a str,
    token: &'a str,
    nonce: &'a str,
) -> BoxFuture<'a, ProbeOutcome> {
    Box::pin(async move {
        // Redirects are refused: the token header would otherwise follow them.
        let Ok(client) = reqwest::Client::builder()
            .timeout(PROBE_DEADLINE)
            .redirect(reqwest::redirect::Policy::none())
            // Loopback probes must not leak the token to a proxy.
            .no_proxy()
            .build()
        else {
            return ProbeOutcome::Unreachable;
        };
        let Ok(url) = Url::parse(endpoint) else {
            return ProbeOutcome::Unreachable;
        };
        match url.scheme() {
            "https" => {}
            "http" if plaintext_allowed(&url) => {}
            _ => return ProbeOutcome::Unreachable,
        }
        let url = format!("{}{IDENTITY_PATH}", endpoint.trim_end_matches('/'));
        let Ok(response) = client.get(url).header(AUTH_HEADER, token).send().await else {
            return ProbeOutcome::Unreachable;
        };
        if !response.status().is_success() {
            return ProbeOutcome::Unreachable;
        }
        // The body is the VM's: never buffer more than a nonce's worth.
        let mut response = response;
        let mut answer = Vec::with_capacity(nonce.len());
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) if answer.len() + chunk.len() <= nonce.len() => {
                    answer.extend_from_slice(&chunk);
                }
                Ok(Some(_)) => return ProbeOutcome::Mismatch,
                Ok(None) => break,
                Err(_) => return ProbeOutcome::Unreachable,
            }
        }
        if answer == nonce.as_bytes() {
            ProbeOutcome::Match
        } else {
            ProbeOutcome::Mismatch
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plaintext_reaches_only_loopback() {
        for loopback in [
            "ws://127.0.0.1:8080/tunnel",
            "http://[::1]:8080/identity",
            "ws://localhost/tunnel",
        ] {
            let url = Url::parse(loopback).unwrap_or_else(|error| panic!("{error:?}"));
            assert!(plaintext_allowed(&url), "{loopback}");
        }
        for remote in [
            "ws://10.0.0.1/tunnel",
            "http://example.com/identity",
            "ws://localhost.example.com/tunnel",
        ] {
            let url = Url::parse(remote).unwrap_or_else(|error| panic!("{error:?}"));
            assert!(!plaintext_allowed(&url), "{remote}");
        }
    }
}
