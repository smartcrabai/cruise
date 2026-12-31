//! Host end of the guest's HTTP proxy: one relay per task, one byte stream per
//! guest connection.
//!
//! The relay ends the guest's TLS, decides every request on its own and sends a
//! rebuilt one over a new connection. It adds no credential and follows no
//! redirect.

use super::egress::{
    GO_CHECKSUM_DB, Policy, REQUEST_BUDGET, Rejection, Request, Target, lock, normalize_name,
    reject,
};
use super::http1::{Body, connection_has, number, read_head};
use super::relay::{MAX_RESPONSE, host_networks, lookup, reserved_header};
use futures::future::BoxFuture;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use reqwest::header::{
    CONNECTION, CONTENT_LENGTH, EXPECT, HOST, HeaderMap, HeaderName, HeaderValue, UPGRADE,
};
use reqwest::{Method, StatusCode};
use std::convert::Infallible;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader,
    ReadBuf,
};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use tokio_rustls::rustls::server::Acceptor;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig, crypto};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector, server::TlsStream};
use url::Position;

/// What the guest's program and the host's user are told about `GO_CHECKSUM_DB`.
pub(super) const GO_CHECKSUM_DB_HELP: &str = "cruise: the default microVM egress rules do not \
let Go verify against the Go checksum database, so go.sum must already list every module that is downloaded. \
Run `go mod tidy` outside the microVM and commit go.sum.\n";
/// Time for one whole request to arrive, including the wait for its start.
const REQUEST_DEADLINE: Duration = Duration::from_secs(60);
/// Time to reach an upstream, and then again until its response head is there.
const UPSTREAM_DEADLINE: Duration = Duration::from_secs(60);
/// Time for one whole response body to reach the guest.
const RESPONSE_DEADLINE: Duration = Duration::from_secs(600);
/// Time for a guest to take a message of the relay itself, or a TLS handshake.
const GUEST_DEADLINE: Duration = Duration::from_secs(10);

pub trait ByteStream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> ByteStream for T {}

pub trait Resolver: Send + Sync {
    /// All addresses of one normalized DNS name. This may block.
    ///
    /// # Errors
    /// Fails when the lookup itself fails.
    fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>>;
}

pub trait Connector: Send + Sync {
    /// Open a plain byte stream to a checked address. It never sees a name.
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn ByteStream>>>;
}

pub trait TrustRoots: Send + Sync {
    /// DER certificates that may sign an upstream's certificate.
    ///
    /// # Errors
    /// Fails when the roots cannot be loaded completely.
    fn certificates(&self) -> io::Result<Vec<Vec<u8>>>;
}

/// What the relay uses to reach the network. Only Rust code can replace a part.
pub struct Upstream {
    pub resolver: Box<dyn Resolver>,
    pub connector: Box<dyn Connector>,
    pub trust_roots: Box<dyn TrustRoots>,
}

impl Upstream {
    /// The host's own DNS and TCP with the built-in Mozilla trust roots, as
    /// every launch uses them.
    #[must_use]
    pub fn system() -> Self {
        Self {
            resolver: Box::new(System),
            connector: Box::new(System),
            trust_roots: Box::new(System),
        }
    }
}

pub(super) struct System;

impl Resolver for System {
    fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        lookup(name)
    }
}

impl Connector for System {
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn ByteStream>>> {
        Box::pin(async move {
            let stream = tokio::net::TcpStream::connect(address).await?;
            stream.set_nodelay(true)?;
            Ok(Box::new(stream) as Box<dyn ByteStream>)
        })
    }
}

/// Neither the environment nor a keychain can change these roots.
impl TrustRoots for System {
    fn certificates(&self) -> io::Result<Vec<Vec<u8>>> {
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS;
        Ok(roots.iter().map(|root| root.to_vec()).collect())
    }
}

/// Receives every rejection with its reason and checked display hostname.
pub type Record = Box<dyn Fn(Rejection) + Send + Sync>;

/// Signs a certificate for each name a guest may reach. Its key never leaves
/// this process and is never written to a file.
struct Authority {
    certificate_pem: String,
    issuer: Issuer<'static, KeyPair>,
    provider: Arc<crypto::CryptoProvider>,
}

fn named(mut params: CertificateParams, name: &str) -> CertificateParams {
    params.distinguished_name = DistinguishedName::new();
    params.distinguished_name.push(DnType::CommonName, name);
    params
}

impl Authority {
    fn new(provider: Arc<crypto::CryptoProvider>) -> io::Result<Self> {
        let mut params = named(CertificateParams::default(), "Cruise microVM egress");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().map_err(io::Error::other)?;
        let certificate = params.self_signed(&key).map_err(io::Error::other)?;
        Ok(Self {
            certificate_pem: certificate.pem(),
            issuer: Issuer::new(params, key),
            provider,
        })
    }

    /// Answer as `name`, in HTTP/1.1 only.
    fn server_config(&self, name: &str) -> io::Result<Arc<ServerConfig>> {
        let params = CertificateParams::new([name.to_owned()]).map_err(io::Error::other)?;
        let mut params = named(params, "Cruise microVM egress origin");
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        // A new key also gives the certificate its own serial number.
        let key = KeyPair::generate().map_err(io::Error::other)?;
        let certificate = params
            .signed_by(&key, &self.issuer)
            .map_err(io::Error::other)?;
        let mut config = ServerConfig::builder_with_provider(self.provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .map_err(io::Error::other)?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }
}

pub struct Relay {
    policy: Arc<Mutex<Policy>>,
    resolver: Arc<dyn Resolver>,
    connector: Box<dyn Connector>,
    upstream_tls: TlsConnector,
    authority: Authority,
    record: Record,
    /// Request bytes held at once for all connections. More than the budget
    /// could never be admitted. The extra byte shows that a body is too long.
    body_bytes: Semaphore,
}

/// The name and port that a tunnel's `CONNECT` was admitted for.
struct Origin {
    name: String,
    port: u16,
}

enum Next {
    Request,
    Tunnel(Origin),
    Close,
}

enum Failure {
    Refused(Rejection),
    /// The upstream gave no usable response.
    Unavailable,
    /// The guest's connection cannot carry another message.
    Lost(io::Error),
}

impl From<Rejection> for Failure {
    fn from(rejection: Rejection) -> Self {
        Self::Refused(rejection)
    }
}

impl Failure {
    /// What an error in the guest's own request means.
    fn of_request(error: io::Error) -> Self {
        match error.kind() {
            ErrorKind::InvalidData => reject("relay_path", None).into(),
            ErrorKind::FileTooLarge => reject("request_budget", None).into(),
            _ => Self::Lost(error),
        }
    }
}

struct Incoming<'a> {
    method: Method,
    target: String,
    /// Some clients still send `CONNECT` as HTTP/1.0 without `Host`.
    old_version: bool,
    headers: HeaderMap,
    body: Vec<u8>,
    /// This body's share of `Relay::body_bytes`.
    held: Option<SemaphorePermit<'a>>,
}

impl Relay {
    /// Start one task's relay with a new certificate authority.
    ///
    /// # Errors
    /// Fails when the authority or the trust roots cannot be set up.
    pub fn new(policy: Policy, upstream: Upstream, record: Record) -> io::Result<Self> {
        let provider = Arc::new(crypto::aws_lc_rs::default_provider());
        let mut roots = RootCertStore::empty();
        for certificate in upstream.trust_roots.certificates()? {
            roots
                .add(CertificateDer::from(certificate))
                .map_err(io::Error::other)?;
        }
        let mut config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            policy: Arc::new(Mutex::new(policy)),
            resolver: upstream.resolver.into(),
            connector: upstream.connector,
            upstream_tls: TlsConnector::from(Arc::new(config)),
            authority: Authority::new(provider)?,
            record,
            body_bytes: Semaphore::new(REQUEST_BUDGET + 1),
        })
    }

    /// The authority's certificate in PEM form, the only part a guest may get.
    #[must_use]
    pub fn ca_certificate_pem(&self) -> &str {
        &self.authority.certificate_pem
    }

    /// Serve one guest proxy connection until it ends.
    pub fn serve(&self, guest: Box<dyn ByteStream>) -> BoxFuture<'_, io::Result<()>> {
        Box::pin(async move {
            let mut guest = BufReader::new(guest);
            loop {
                match self.exchange(&mut guest, None).await? {
                    Next::Request => {}
                    Next::Close => return shut_down(&mut guest).await,
                    Next::Tunnel(origin) => {
                        let mut guest = BufReader::new(self.accept_tls(guest, &origin).await?);
                        while let Next::Request = self.exchange(&mut guest, Some(&origin)).await? {}
                        return shut_down(&mut guest).await;
                    }
                }
            }
        })
    }

    /// Open the tunnel and end the guest's TLS inside it.
    async fn accept_tls(
        &self,
        mut guest: BufReader<Box<dyn ByteStream>>,
        origin: &Origin,
    ) -> io::Result<TlsStream<Recorded>> {
        tell(&mut guest, b"HTTP/1.1 200 Connection established\r\n\r\n").await?;
        let handshake = async {
            let guest = Recorded {
                stream: guest,
                seen: Some(Vec::new()),
            };
            let mut hello = LazyConfigAcceptor::new(Acceptor::default(), guest).await?;
            let seen = hello.io.seen.take().unwrap_or_default();
            let agrees = match hello.client_hello().server_name() {
                Some(name) => normalize_name(name).is_ok_and(|name| name == origin.name),
                None => has_server_name(&seen) == Some(false),
            };
            if !agrees {
                (self.record)(reject("relay_path", Some(&origin.name)));
                return Err(io::Error::other(
                    "the TLS server name differs from the CONNECT name",
                ));
            }
            hello
                .into_stream(self.authority.server_config(&origin.name)?)
                .await
        };
        timeout(GUEST_DEADLINE, handshake).await?
    }

    /// Answer one request. After a refusal nothing else on the connection is
    /// read, because it may be part of what was refused.
    async fn exchange(
        &self,
        guest: &mut (impl AsyncBufRead + AsyncWrite + Send + Unpin),
        tunnel: Option<&Origin>,
    ) -> io::Result<Next> {
        let mut body = "";
        let head = match self.answer(guest, tunnel).await {
            Ok(next) => return Ok(next),
            Err(Failure::Lost(error)) => return Err(error),
            Err(Failure::Unavailable) => "HTTP/1.1 502 Bad Gateway\r\n".to_owned(),
            Err(Failure::Refused(mut rejection)) => {
                // Inside a tunnel the checked name is known, whatever was sent.
                rejection.hostname = rejection
                    .hostname
                    .or_else(|| tunnel.map(|origin| origin.name.clone()));
                let reason = rejection.reason;
                (self.record)(rejection);
                if reason == GO_CHECKSUM_DB {
                    // Go prints a plain text error body to its user.
                    body = GO_CHECKSUM_DB_HELP;
                }
                format!("HTTP/1.1 403 Forbidden\r\nx-deny-reason: {reason}\r\n")
            }
        };
        let kind = if body.is_empty() {
            ""
        } else {
            "content-type: text/plain; charset=utf-8\r\n"
        };
        let length = body.len();
        let reply =
            format!("{head}{kind}content-length: {length}\r\nconnection: close\r\n\r\n{body}");
        tell(guest, reply.as_bytes()).await?;
        Ok(Next::Close)
    }

    async fn answer(
        &self,
        guest: &mut (impl AsyncBufRead + AsyncWrite + Send + Unpin),
        tunnel: Option<&Origin>,
    ) -> Result<Next, Failure> {
        let request = timeout(REQUEST_DEADLINE, self.read_request(guest)).await;
        let Some(request) = request.map_err(|error| Failure::Lost(error.into()))?? else {
            return Ok(Next::Close);
        };
        match (tunnel, request.method == Method::CONNECT) {
            (None, true) => self.open_tunnel(&request).map(Next::Tunnel),
            (Some(origin), true) => Err(reject("relay_path", Some(&origin.name)).into()),
            (Some(origin), false) => {
                if !request.target.starts_with('/') || !names_host(&request.headers, origin) {
                    return Err(reject("relay_path", Some(&origin.name)).into());
                }
                let path = &request.target;
                self.forward(guest, &request, "https", &origin.name, origin.port, path)
                    .await
            }
            (None, false) => {
                // The URL names the destination here. `Host` is only replaced.
                let (host, port, path) =
                    absolute(&request.target).ok_or_else(|| reject("relay_path", None))?;
                self.forward(guest, &request, "http", host, port, &path)
                    .await
            }
        }
    }

    /// `None` when the guest closed the connection instead.
    async fn read_request(
        &self,
        guest: &mut (impl AsyncBufRead + AsyncWrite + Send + Unpin),
    ) -> Result<Option<Incoming<'_>>, Failure> {
        if guest.fill_buf().await.map_err(Failure::Lost)?.is_empty() {
            return Ok(None);
        }
        let malformed = || reject("relay_path", None);
        let head = read_head(guest).await.map_err(Failure::of_request)?;
        let line = String::from_utf8(head.first_line).map_err(|_| malformed())?;
        let mut parts = line.split(' ');
        let (Some(method), Some(target), Some(version), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(malformed().into());
        };
        let method = Method::from_bytes(method.as_bytes()).map_err(|_| malformed())?;
        let connect = method == Method::CONNECT;
        let old_version = connect && version == "HTTP/1.0";
        let headers = head.headers;
        let framed = Body::framed(&headers).map_err(Failure::of_request)?;
        if !(version == "HTTP/1.1" || old_version)
            || !target.bytes().all(|byte| byte.is_ascii_graphic())
            || headers.contains_key(UPGRADE)
            || connection_has(&headers, "upgrade")
            || (connect && framed.is_some())
        {
            return Err(malformed().into());
        }
        let mut request = Incoming {
            method,
            target: target.to_owned(),
            old_version,
            headers,
            body: Vec::new(),
            held: None,
        };
        let Some(mut framed) = framed else {
            return Ok(Some(request));
        };
        let expected = request.headers.get(EXPECT);
        if expected.is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"100-continue")) {
            tell(guest, b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .map_err(Failure::Lost)?;
        }
        // One byte above the budget is enough for the policy to refuse the rest.
        while request.body.len() <= REQUEST_BUDGET {
            let piece = framed.next(guest).await.map_err(Failure::of_request)?;
            if piece.is_empty() {
                break;
            }
            let piece = &piece[..piece.len().min(REQUEST_BUDGET + 1 - request.body.len())];
            let permit = u32::try_from(piece.len())
                .ok()
                .and_then(|bytes| self.body_bytes.try_acquire_many(bytes).ok())
                .ok_or_else(|| reject("request_budget", None))?;
            match &mut request.held {
                Some(permits) => permits.merge(permit),
                None => request.held = Some(permit),
            }
            request.body.extend_from_slice(piece);
        }
        Ok(Some(request))
    }

    fn open_tunnel(&self, request: &Incoming<'_>) -> Result<Origin, Failure> {
        let (host, port) =
            authority(&request.target, None).ok_or_else(|| reject("relay_path", None))?;
        let destination = lock(&self.policy).destination("https", host, port)?;
        let origin = Origin {
            name: destination.name,
            port,
        };
        let unnamed = request.old_version && !request.headers.contains_key(HOST);
        if unnamed || names_host(&request.headers, &origin) {
            Ok(origin)
        } else {
            Err(reject("relay_path", Some(&origin.name)).into())
        }
    }

    /// Decide one request, and send it only to the address that was checked.
    async fn forward(
        &self,
        guest: &mut (impl AsyncWrite + Send + Unpin),
        request: &Incoming<'_>,
        scheme: &str,
        hostname: &str,
        port: u16,
        path_and_query: &str,
    ) -> Result<Next, Failure> {
        let mut headers = Vec::new();
        for (name, value) in end_to_end(&request.headers) {
            let value = value.to_str().map_err(|_| reject("relay_path", None))?;
            if *name != EXPECT && !lock(&self.policy).removes_header(name.as_str(), value) {
                headers.push((name.as_str(), value));
            }
        }
        let checked = lock(&self.policy).check(Request {
            scheme,
            method: request.method.as_str(),
            hostname,
            port,
            path_and_query,
            headers: &headers,
            body: &request.body,
        })?;
        let networks = host_networks().map_err(|_| Failure::Unavailable)?;
        let (resolver, name) = (self.resolver.clone(), checked.name.clone());
        let lookup = tokio::task::spawn_blocking(move || resolver.resolve(&name));
        let Ok(Ok(Ok(answers))) = timeout(UPSTREAM_DEADLINE, lookup).await else {
            return Err(Failure::Unavailable);
        };
        let target = lock(&self.policy).admit(checked, &networks, &answers)?;

        let message = origin_request(&request.method, &target, &headers, &request.body);
        let Ok(Ok(upstream)) = timeout(UPSTREAM_DEADLINE, self.connect(&target)).await else {
            return Err(Failure::Unavailable);
        };
        let (input, mut output) = tokio::io::split(upstream);
        // An upstream may answer before it has read everything.
        let send = async {
            for part in [message.as_bytes(), &request.body] {
                if output.write_all(part).await.is_err() {
                    break;
                }
            }
            let _ = output.flush().await;
            std::future::pending::<Infallible>().await
        };
        let mut input = BufReader::new(input);
        let close = connection_has(&request.headers, "close");
        tokio::select! {
            next = respond(&mut input, guest, request.method == Method::HEAD, close) => next,
            never = send => match never {},
        }
    }

    async fn connect(&self, target: &Target) -> io::Result<Box<dyn ByteStream>> {
        let stream = self.connector.connect(target.socket).await?;
        if target.url.scheme() != "https" {
            return Ok(stream);
        }
        let name = target.url.host_str().unwrap_or_default().to_owned();
        let name = ServerName::try_from(name).map_err(io::Error::other)?;
        Ok(Box::new(self.upstream_tls.connect(name, stream).await?))
    }
}

/// A guest connection that keeps a copy of what is read while `seen` is set.
struct Recorded {
    stream: BufReader<Box<dyn ByteStream>>,
    seen: Option<Vec<u8>>,
}

impl AsyncRead for Recorded {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buffer.filled().len();
        let result = Pin::new(&mut this.stream).poll_read(cx, buffer);
        if let Some(seen) = &mut this.seen {
            seen.extend_from_slice(&buffer.filled()[before..]);
        }
        result
    }
}

impl AsyncWrite for Recorded {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

/// Whether the `ClientHello` in these TLS records has a `server_name` extension,
/// or `None` when it cannot be read. rustls itself accepts an IP address there,
/// but reports it like a missing extension.
fn has_server_name(mut records: &[u8]) -> Option<bool> {
    let mut message = Vec::new();
    // Handshake records only. One message can span several of them.
    while let Some([22, _, _]) = records.split_off(..3) {
        let Some(fragment) = take_vector(&mut records, 2) else {
            break;
        };
        message.extend_from_slice(fragment);
    }
    let mut message = message.as_slice();
    // The message type, which rustls has checked.
    message.split_off(..1)?;
    let mut hello = take_vector(&mut message, 3)?;
    // The version and the random value, then the session ID, the cipher suites
    // and the compression methods.
    hello.split_off(..34)?;
    for prefix in [1, 2, 1] {
        take_vector(&mut hello, prefix)?;
    }
    if hello.is_empty() {
        return Some(false);
    }
    let mut extensions = take_vector(&mut hello, 2)?;
    while !extensions.is_empty() {
        if *extensions.split_off(..2)? == [0, 0] {
            return Some(true);
        }
        take_vector(&mut extensions, 2)?;
    }
    Some(false)
}

/// Take bytes that follow their own big-endian length of `prefix` bytes.
fn take_vector<'a>(input: &mut &'a [u8], prefix: usize) -> Option<&'a [u8]> {
    let mut length = 0;
    for &byte in input.split_off(..prefix)? {
        length = (length << 8) | usize::from(byte);
    }
    input.split_off(..length)
}

/// Write something short that a guest has to take soon.
async fn tell(guest: &mut (impl AsyncWrite + Unpin), message: &[u8]) -> io::Result<()> {
    timeout(GUEST_DEADLINE, async {
        guest.write_all(message).await?;
        guest.flush().await
    })
    .await?
}

async fn shut_down(guest: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
    timeout(GUEST_DEADLINE, guest.shutdown()).await?
}

/// `host:port`, where only a default port may be missing. Userinfo is refused.
fn authority(raw: &str, default_port: Option<u16>) -> Option<(&str, u16)> {
    if raw.contains('@') {
        return None;
    }
    match raw.rsplit_once(':') {
        // A colon inside the brackets of an IPv6 literal is not a port.
        Some((host, port)) if !port.ends_with(']') => {
            Some((host, u16::try_from(number(port.as_bytes(), 10).ok()?).ok()?))
        }
        _ => Some((raw, default_port?)),
    }
}

/// The host, port and path of a plain proxy request.
fn absolute(target: &str) -> Option<(&str, u16, String)> {
    let (scheme, rest) = target.split_at_checked("http://".len())?;
    if !scheme.eq_ignore_ascii_case("http://") {
        return None;
    }
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    let (host, port) = authority(&rest[..end], Some(80))?;
    let slash = if rest[end..].starts_with('/') {
        ""
    } else {
        "/"
    };
    Some((host, port, format!("{slash}{}", &rest[end..])))
}

/// Whether the one `Host` header names the origin of an HTTPS tunnel.
fn names_host(headers: &HeaderMap, origin: &Origin) -> bool {
    let mut hosts = headers.get_all(HOST).iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return false;
    };
    host.to_str()
        .ok()
        .and_then(|host| authority(host, Some(443)))
        .is_some_and(|(host, port)| {
            port == origin.port && normalize_name(host).is_ok_and(|name| name == origin.name)
        })
}

/// The headers that are not about one connection or the message framing.
fn end_to_end(headers: &HeaderMap) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
    headers.iter().filter(|(name, _)| {
        !reserved_header(name.as_str()) && !connection_has(headers, name.as_str())
    })
}

/// The head that goes upstream, from checked parts only.
fn origin_request(
    method: &Method,
    target: &Target,
    headers: &[(&str, &str)],
    body: &[u8],
) -> String {
    let url = &target.url;
    let path = &url[Position::BeforePath..Position::AfterQuery];
    let host = &url[Position::BeforeHost..Position::AfterPort];
    let mut head = format!("{method} {path} HTTP/1.1\r\nhost: {host}\r\n");
    for (name, value) in headers {
        head.extend([name, ": ", value, "\r\n"]);
    }
    if !body.is_empty() || !matches!(*method, Method::GET | Method::HEAD) {
        let length = body.len().to_string();
        head.extend([CONTENT_LENGTH.as_str(), ": ", &length, "\r\n"]);
    }
    head.push_str("connection: close\r\n\r\n");
    head
}

/// The final response head. Interim ones are not passed on.
async fn read_response_head(
    upstream: &mut (impl AsyncBufRead + Unpin),
) -> io::Result<(StatusCode, HeaderMap)> {
    loop {
        let head = read_head(upstream).await?;
        let versions = [b"HTTP/1.1 ", b"HTTP/1.0 "];
        let line = head.first_line.as_slice();
        let status = versions
            .iter()
            .find_map(|version| line.strip_prefix(*version))
            .ok_or(ErrorKind::InvalidData)?;
        let code = status
            .get(..3)
            .filter(|_| matches!(status.get(3), None | Some(b' ')))
            .ok_or(ErrorKind::InvalidData)?;
        let code = StatusCode::from_bytes(code).map_err(io::Error::other)?;
        if code == StatusCode::SWITCHING_PROTOCOLS {
            return Err(ErrorKind::InvalidData.into());
        }
        if !code.is_informational() {
            return Ok((code, head.headers));
        }
    }
}

/// Pass one response on with framing of our own. Once its head is out, a
/// failure can only cut the connection, so the guest sees it as incomplete.
async fn respond(
    upstream: &mut (impl AsyncBufRead + Send + Unpin),
    guest: &mut (impl AsyncWrite + Send + Unpin),
    head_only: bool,
    close: bool,
) -> Result<Next, Failure> {
    let Ok(Ok((status, headers))) = timeout(UPSTREAM_DEADLINE, read_response_head(upstream)).await
    else {
        return Err(Failure::Unavailable);
    };
    let framed = Body::framed(&headers).map_err(|_| Failure::Unavailable)?;
    let empty = head_only || matches!(status, StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED);
    let mut head = format!(
        "HTTP/1.1 {} {}\r\n",
        status.as_str(),
        status.canonical_reason().unwrap_or_default()
    )
    .into_bytes();
    for (name, value) in end_to_end(&headers) {
        for part in [name.as_str().as_bytes(), b": ", value.as_bytes(), b"\r\n"] {
            head.extend_from_slice(part);
        }
    }
    let mut chunked = false;
    match framed {
        Some(Body::Length(length)) => {
            if !empty && length > MAX_RESPONSE as u64 {
                return Err(Failure::Unavailable);
            }
            if status != StatusCode::NO_CONTENT {
                head.extend(format!("{CONTENT_LENGTH}: {length}\r\n").into_bytes());
            }
        }
        _ if empty => {}
        _ => {
            chunked = true;
            head.extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
    }
    if close {
        head.extend(format!("{CONNECTION}: close\r\n").into_bytes());
    }
    head.extend_from_slice(b"\r\n");

    let mut body = framed.unwrap_or(Body::UntilClose);
    let deliver = async {
        guest.write_all(&head).await?;
        guest.flush().await?;
        if empty {
            return Ok(());
        }
        pass_body(&mut body, upstream, guest, chunked).await
    };
    match timeout(RESPONSE_DEADLINE, deliver).await {
        Ok(Ok(())) if close => Ok(Next::Close),
        Ok(Ok(())) => Ok(Next::Request),
        Ok(Err(error)) => Err(Failure::Lost(error)),
        Err(error) => Err(Failure::Lost(error.into())),
    }
}

async fn pass_body(
    body: &mut Body,
    upstream: &mut (impl AsyncBufRead + Unpin),
    guest: &mut (impl AsyncWrite + Unpin),
    chunked: bool,
) -> io::Result<()> {
    let mut total = 0;
    loop {
        let piece = body.next(upstream).await?;
        total += piece.len();
        if total > MAX_RESPONSE {
            return Err(ErrorKind::FileTooLarge.into());
        }
        if chunked {
            let size = format!("{:x}\r\n", piece.len());
            guest.write_all(size.as_bytes()).await?;
        }
        guest.write_all(&piece).await?;
        if chunked {
            guest.write_all(b"\r\n").await?;
        }
        guest.flush().await?;
        if piece.is_empty() {
            return Ok(());
        }
    }
}
