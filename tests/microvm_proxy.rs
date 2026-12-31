//! Contract tests for the host relay behind the guest's HTTP proxy.
//!
//! Guests, DNS and origins are synthetic and stay in this process. The seams
//! are trait objects handed to `Relay::new`, so nothing here is reachable from
//! an environment variable or a setting.
#![cfg(all(unix, feature = "microvm-experimental"))]

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use cruise::microvm::egress::{AllowRule, Mode, Policy, TranslationSettings, UserSettings};
use cruise::microvm::proxy::{ByteStream, Connector, Relay, Resolver, TrustRoots, Upstream};
use futures::future::BoxFuture;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, crypto};
use tokio_rustls::{TlsAcceptor, TlsConnector, client::TlsStream};

const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
const PRIVATE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 254, 249, 11));
const LIMIT: Duration = Duration::from_secs(20);
/// Virtual time only. Any sensible deadline is far below it.
const HOUR: Duration = Duration::from_secs(3600);
const MIB: usize = 1024 * 1024;
const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
const SECRET: &str = "synthetic-secret";
const ORIGIN_NAMES: &[&str] = &[
    "allowed.example",
    "second.example",
    "upload.example",
    "xn--bcher-kva.example",
    "auth.docker.io",
    "registry-1.docker.io",
];

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
}

fn some<T>(value: Option<T>, what: &str) -> T {
    value.unwrap_or_else(|| panic!("missing {what}"))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- Synthetic certificate authority -------------------------------------

struct Authority {
    certificate: Vec<u8>,
    pem: String,
    issuer: Issuer<'static, KeyPair>,
}

impl Authority {
    fn new() -> Self {
        let mut params = ok(CertificateParams::new(Vec::new()));
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = ok(KeyPair::generate());
        let certificate = ok(params.self_signed(&key));
        Self {
            certificate: certificate.der().to_vec(),
            pem: certificate.pem(),
            issuer: Issuer::new(params, key),
        }
    }

    fn roots(&self) -> RootCertStore {
        let mut roots = RootCertStore::empty();
        ok(roots.add(CertificateDer::from(self.certificate.clone())));
        roots
    }

    /// An origin that would take HTTP/2 or a client certificate if offered one.
    fn origin(&self, names: &[&str]) -> TlsAcceptor {
        let names: Vec<String> = names.iter().map(|&name| name.to_owned()).collect();
        let key = ok(KeyPair::generate());
        let leaf = ok(ok(CertificateParams::new(names)).signed_by(&key, &self.issuer));
        let provider = Arc::new(crypto::aws_lc_rs::default_provider());
        let clients = ok(WebPkiClientVerifier::builder_with_provider(
            Arc::new(self.roots()),
            provider.clone(),
        )
        .allow_unauthenticated()
        .build());
        let mut config = ok(ok(
            ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions()
        )
        .with_client_cert_verifier(clients)
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        ));
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        TlsAcceptor::from(Arc::new(config))
    }
}

struct Roots(Vec<Vec<u8>>);

impl TrustRoots for Roots {
    fn certificates(&self) -> io::Result<Vec<Vec<u8>>> {
        Ok(self.0.clone())
    }
}

// ---- HTTP/1.1 messages as either peer observes them ----------------------

#[derive(Clone, Debug)]
struct Message {
    head: String,
    body: Vec<u8>,
    /// Whether the body ended the way its framing says.
    complete: bool,
}

impl Message {
    fn first_line(&self) -> &str {
        self.head.lines().next().unwrap_or_default()
    }

    fn status(&self) -> u16 {
        let status = self.first_line().split(' ').nth(1);
        ok(some(status, "status code").parse())
    }

    fn headers(&self, name: &str) -> Vec<&str> {
        self.head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .filter(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.trim())
            .collect()
    }
}

async fn read_line(stream: &mut (impl AsyncRead + Unpin)) -> Option<String> {
    let mut line = Vec::new();
    while !line.ends_with(b"\r\n") {
        line.push(stream.read_u8().await.ok()?);
    }
    line.truncate(line.len() - 2);
    Some(String::from_utf8_lossy(&line).into_owned())
}

async fn read_head(stream: &mut (impl AsyncRead + Unpin)) -> Option<Message> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    Some(Message {
        head: String::from_utf8_lossy(&head).into_owned(),
        body: Vec::new(),
        complete: true,
    })
}

/// Append up to `length` bytes and tell whether all of them arrived.
async fn read_exactly(
    stream: &mut (impl AsyncRead + Unpin),
    length: usize,
    body: &mut Vec<u8>,
) -> bool {
    let read = stream.take(length as u64).read_to_end(body).await;
    read.is_ok_and(|read| read == length)
}

async fn read_chunks(stream: &mut (impl AsyncRead + Unpin), body: &mut Vec<u8>) -> bool {
    loop {
        let Some(line) = read_line(stream).await else {
            return false;
        };
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = ok(usize::from_str_radix(size, 16));
        if !read_exactly(stream, size, body).await || read_line(stream).await.is_none() {
            return false;
        }
        if size == 0 {
            return true;
        }
    }
}

/// `None` when the peer closed before it finished a message head.
async fn read_message(stream: &mut (impl AsyncRead + Unpin), has_body: bool) -> Option<Message> {
    let mut message = read_head(stream).await?;
    if !has_body {
        return Some(message);
    }
    let length = message
        .headers("content-length")
        .first()
        .map(|length| ok(length.parse::<usize>()));
    let mut body = Vec::new();
    message.complete = if let Some(length) = length {
        read_exactly(stream, length, &mut body).await
    } else if !message.headers("transfer-encoding").is_empty() {
        read_chunks(stream, &mut body).await
    } else if message.head.starts_with("HTTP/") {
        stream.read_to_end(&mut body).await.is_ok()
    } else {
        true
    };
    message.body = body;
    Some(message)
}

// ---- Synthetic DNS and origins -------------------------------------------

enum Origin {
    /// Answer every request with these bytes and keep the connection open.
    Reply(Vec<u8>),
    /// Send this head, then chunked data without an end in sight.
    Flood,
    /// Send this head, then one more byte every five seconds.
    Drip(&'static [u8]),
}

struct Net {
    /// Answers for successive lookups of a name. The last one repeats, and a
    /// name without any resolves to `PUBLIC`.
    answers: Mutex<HashMap<&'static str, VecDeque<Vec<IpAddr>>>>,
    origin: Origin,
    tls: TlsAcceptor,
    refuse_connections: bool,
    lookups: Mutex<Vec<String>>,
    connects: Mutex<Vec<SocketAddr>>,
    sni: Mutex<Vec<Option<String>>>,
    requests: Mutex<Vec<Message>>,
    flooded: Mutex<usize>,
}

/// More than any response limit that still fits one task's memory.
const FLOOD: usize = 128 * MIB;

impl Net {
    async fn answer(&self, mut stream: impl AsyncRead + AsyncWrite + Unpin) {
        while let Some(request) = read_message(&mut stream, true).await {
            let bodyless = request.head.starts_with("HEAD ");
            lock(&self.requests).push(request);
            let sent = match &self.origin {
                Origin::Reply(reply) => {
                    let end = reply.windows(4).position(|end| end == b"\r\n\r\n");
                    let end = end.filter(|_| bodyless).map_or(reply.len(), |end| end + 4);
                    stream.write_all(&reply[..end]).await
                }
                Origin::Flood => self.flood(&mut stream).await,
                Origin::Drip(head) => {
                    let mut sent = stream.write_all(head).await;
                    while sent.is_ok() {
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        sent = stream.write_all(b"x").await;
                    }
                    sent
                }
            };
            if sent.is_err() || stream.flush().await.is_err() {
                return;
            }
        }
    }

    async fn flood(&self, stream: &mut (impl AsyncWrite + Unpin)) -> io::Result<()> {
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await?;
        let mut chunk = b"10000\r\n".to_vec();
        chunk.resize(chunk.len() + 0x10000, b'x');
        chunk.extend(b"\r\n");
        while *lock(&self.flooded) < FLOOD {
            stream.write_all(&chunk).await?;
            *lock(&self.flooded) += 0x10000;
        }
        stream.write_all(b"0\r\n\r\n").await
    }
}

/// The relay's end of the synthetic network.
struct Wire(Arc<Net>);

impl Resolver for Wire {
    fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        lock(&self.0.lookups).push(name.to_owned());
        let mut answers = lock(&self.0.answers);
        Ok(match answers.get_mut(name) {
            Some(answers) if answers.len() > 1 => some(answers.pop_front(), "DNS answer"),
            Some(answers) => some(answers.front().cloned(), "DNS answer"),
            None => vec![PUBLIC],
        })
    }
}

impl Connector for Wire {
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn ByteStream>>> {
        lock(&self.0.connects).push(address);
        if self.0.refuse_connections {
            return Box::pin(async { Err(io::ErrorKind::ConnectionRefused.into()) });
        }
        let net = self.0.clone();
        Box::pin(async move {
            let (near, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                if address.port() != 443 {
                    net.answer(far).await;
                } else if let Ok(stream) = net.tls.accept(far).await {
                    let tls = stream.get_ref().1;
                    assert!(tls.peer_certificates().is_none(), "client certificate sent");
                    assert_ne!(tls.alpn_protocol(), Some(&b"h2"[..]), "HTTP/2 offered");
                    lock(&net.sni).push(tls.server_name().map(str::to_owned));
                    net.answer(stream).await;
                }
            });
            Ok(Box::new(near) as Box<dyn ByteStream>)
        })
    }
}

// ---- One task's relay with everything it can observe ---------------------

struct Setup {
    mode: Mode,
    allow: Vec<(&'static str, bool)>,
    answers: Vec<(&'static str, Vec<Vec<IpAddr>>)>,
    origin: Origin,
    origin_names: &'static [&'static str],
    trusted: bool,
    refuse_connections: bool,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            mode: Mode::Limited,
            allow: vec![
                ("allowed.example", false),
                ("second.example", false),
                ("bücher.example", false),
                ("upload.example", true),
            ],
            answers: Vec::new(),
            origin: Origin::Reply(OK.to_vec()),
            origin_names: ORIGIN_NAMES,
            trusted: true,
            refuse_connections: false,
        }
    }
}

type Records = Arc<Mutex<Vec<(String, Option<String>)>>>;

struct Task {
    relay: Arc<Relay>,
    net: Arc<Net>,
    records: Records,
}

impl Setup {
    fn start(self) -> Task {
        let policy = ok(Policy::from_user_settings(&UserSettings {
            mode: Some(self.mode),
            default_domains: true,
            allow: self
                .allow
                .into_iter()
                .map(|(hostname, write)| AllowRule {
                    hostname: hostname.into(),
                    write,
                })
                .collect(),
            translation: TranslationSettings::NoNetworkSpecific,
        }));
        let authority = Authority::new();
        let answers = self
            .answers
            .into_iter()
            .map(|(name, answers)| (name, answers.into()));
        let net = Arc::new(Net {
            answers: Mutex::new(answers.collect()),
            origin: self.origin,
            tls: authority.origin(self.origin_names),
            refuse_connections: self.refuse_connections,
            lookups: Mutex::default(),
            connects: Mutex::default(),
            sni: Mutex::default(),
            requests: Mutex::default(),
            flooded: Mutex::default(),
        });
        let trusted = if self.trusted {
            authority
        } else {
            Authority::new()
        };
        let records = Records::default();
        let sink = records.clone();
        let relay = ok(Relay::new(
            policy,
            Upstream {
                resolver: Box::new(Wire(net.clone())),
                connector: Box::new(Wire(net.clone())),
                trust_roots: Box::new(Roots(vec![trusted.certificate])),
            },
            Box::new(move |rejection| {
                lock(&sink).push((rejection.reason.to_owned(), rejection.hostname));
            }),
        ));
        Task {
            relay: Arc::new(relay),
            net,
            records,
        }
    }
}

/// Send `raw` and read one response. The write may be cut short: a relay that
/// has already refused a request need not read the rest of it.
async fn exchange(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    raw: &[u8],
) -> Option<Message> {
    let (mut input, mut output) = tokio::io::split(stream);
    let reply = read_message(&mut input, !raw.starts_with(b"HEAD "));
    let send = async {
        let _ = output.write_all(raw).await;
        let _ = output.flush().await;
        std::future::pending::<()>().await;
    };
    tokio::select! {
        reply = reply => reply,
        () = send => None,
    }
}

fn get(url: &str) -> Vec<u8> {
    let host = some(url.split('/').nth(2), "URL host");
    format!("GET {url} HTTP/1.1\r\nHost: {host}\r\n\r\n").into_bytes()
}

fn connect(authority: &str) -> String {
    format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n")
}

impl Task {
    fn dial(&self) -> (DuplexStream, JoinHandle<()>) {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let relay = self.relay.clone();
        let served = tokio::spawn(async move {
            // How a refused connection is reported here is not specified.
            let _ = relay.serve(Box::new(far)).await;
        });
        (near, served)
    }

    /// One proxy connection with `raw` on it, followed until the relay let go.
    async fn plain(&self, raw: impl AsRef<[u8]>) -> Option<Message> {
        let (mut stream, served) = self.dial();
        let reply = ok(timeout(LIMIT, exchange(&mut stream, raw.as_ref())).await);
        drop(stream);
        settle(served).await;
        reply
    }

    /// TLS as a guest uses it, with only the relay's certificate trusted.
    fn guest_tls(&self) -> ClientConfig {
        let mut roots = RootCertStore::empty();
        for certificate in
            CertificateDer::pem_slice_iter(self.relay.ca_certificate_pem().as_bytes())
        {
            ok(roots.add(ok(certificate)));
        }
        let provider = Arc::new(crypto::aws_lc_rs::default_provider());
        let builder = ClientConfig::builder_with_provider(provider);
        ok(builder.with_safe_default_protocol_versions())
            .with_root_certificates(roots)
            .with_no_client_auth()
    }

    /// An open tunnel to `allowed.example` without any TLS in it yet.
    async fn open_tunnel(&self) -> (DuplexStream, JoinHandle<()>) {
        let (mut stream, served) = self.dial();
        let request = connect("allowed.example:443");
        ok(stream.write_all(request.as_bytes()).await);
        let reply = some(read_head(&mut stream).await, "CONNECT response");
        assert_eq!(reply.status(), 200);
        (stream, served)
    }

    /// The TLS stream inside a tunnel, or what the guest got instead.
    async fn tunnel(
        &self,
        stream: DuplexStream,
        connect: &str,
        sni: &str,
        alpn: &[&[u8]],
    ) -> Result<TlsStream<DuplexStream>, Option<Message>> {
        let mut stream = stream;
        ok(stream.write_all(connect.as_bytes()).await);
        let Some(mut reply) = read_head(&mut stream).await else {
            return Err(None);
        };
        if reply.status() != 200 {
            let length = reply
                .headers("content-length")
                .first()
                .map(|n| ok(n.parse()));
            read_exactly(&mut stream, length.unwrap_or(0), &mut reply.body).await;
            return Err(Some(reply));
        }
        let mut config = self.guest_tls();
        config.alpn_protocols = alpn.iter().map(|name| name.to_vec()).collect();
        TlsConnector::from(Arc::new(config))
            .connect(ok(ServerName::try_from(sni.to_owned())), stream)
            .await
            .map_err(|_| None)
    }

    /// `raw` inside a tunnel. A refusal can answer `CONNECT` or the request.
    async fn tunnelled(&self, connect: &str, sni: &str, raw: impl AsRef<[u8]>) -> Option<Message> {
        let (stream, served) = self.dial();
        let reply = ok(timeout(LIMIT, async {
            match self.tunnel(stream, connect, sni, &[]).await {
                Ok(mut stream) => exchange(&mut stream, raw.as_ref()).await,
                Err(refusal) => refusal,
            }
        })
        .await);
        settle(served).await;
        reply
    }

    fn requests(&self) -> Vec<Message> {
        lock(&self.net.requests).clone()
    }

    fn lookups(&self) -> Vec<String> {
        lock(&self.net.lookups).clone()
    }

    fn connects(&self) -> Vec<SocketAddr> {
        lock(&self.net.connects).clone()
    }

    fn records(&self) -> Vec<(String, Option<String>)> {
        lock(&self.records).clone()
    }

    fn assert_nothing_forwarded(&self, case: &str) {
        let requests = self.requests();
        assert!(requests.is_empty(), "{case}: forwarded {requests:?}");
    }

    fn assert_unconnected(&self) {
        let connects = self.connects();
        assert!(connects.is_empty(), "connected to {connects:?}");
    }

    fn assert_unresolved(&self) {
        let lookups = self.lookups();
        assert!(lookups.is_empty(), "looked up {lookups:?}");
        self.assert_unconnected();
    }

    /// Refused by the policy: a 403 with its reason, and the same on record.
    fn assert_denied(&self, reply: Option<Message>, reason: &str, host: Option<&str>, case: &str) {
        self.assert_refused(reply, case);
        assert_eq!(
            self.records(),
            [(reason.to_owned(), host.map(str::to_owned))],
            "{case}"
        );
    }

    /// Refused in HTTP: a 403 whose reason the caller also gets.
    fn assert_refused(&self, reply: Option<Message>, case: &str) {
        self.assert_nothing_forwarded(case);
        let reply = some(reply, &format!("response to {case}"));
        assert_eq!(reply.status(), 403, "{case}: {reply:?}");
        let recorded: Vec<_> = self
            .records()
            .into_iter()
            .map(|(reason, _)| reason)
            .collect();
        assert_eq!(reply.headers("x-deny-reason"), recorded, "{case}");
        assert_eq!(recorded.len(), 1, "{case}: {recorded:?}");
        assert!(!recorded[0].is_empty(), "{case}");
    }
}

/// Wait for the relay to finish a connection the guest has closed, then let the
/// in-process origins take what was already on its way to them.
async fn settle(served: JoinHandle<()>) {
    ok(ok(timeout(LIMIT, served).await));
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}

// ---- Forwarding ----------------------------------------------------------

#[tokio::test]
async fn reads_reach_the_checked_socket_as_rebuilt_origin_requests() {
    let task = Setup::default().start();
    let plain = some(
        task.plain(get("http://allowed.example/read?x=1")).await,
        "plain response",
    );
    let tunnelled = task
        .tunnelled(
            &connect("allowed.example:443"),
            "allowed.example",
            "GET /read?x=1 HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
        )
        .await;
    for reply in [plain, some(tunnelled, "tunnelled response")] {
        assert_eq!(reply.status(), 200, "{reply:?}");
        assert_eq!(reply.body, b"ok");
        assert!(reply.complete);
    }
    let requests = task.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    for request in requests {
        assert_eq!(request.first_line(), "GET /read?x=1 HTTP/1.1");
        assert_eq!(request.headers("host"), ["allowed.example"]);
    }
    assert_eq!(
        task.connects(),
        [80, 443].map(|port| SocketAddr::new(PUBLIC, port))
    );
    assert_eq!(*lock(&task.net.sni), [Some("allowed.example".to_owned())]);
    assert_eq!(task.records().len(), 0, "{:?}", task.records());
}

#[tokio::test]
async fn a_head_response_ends_without_the_body_it_describes() {
    let task = Setup::default().start();
    let reply = task
        .plain("HEAD http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n\r\n")
        .await;
    assert_eq!(some(reply, "response").status(), 200);
    assert_eq!(task.requests()[0].first_line(), "HEAD / HTTP/1.1");
}

#[tokio::test]
async fn upstream_identity_is_the_normalized_connect_name() {
    for (authority, sni, host, canonical) in [
        (
            "ALLOWED.Example.:443",
            "allowed.example",
            "Allowed.EXAMPLE",
            "allowed.example",
        ),
        (
            "allowed.example:443",
            "allowed.example",
            "allowed.example:443",
            "allowed.example",
        ),
        (
            "XN--BCHER-KVA.example:443",
            "xn--bcher-kva.example",
            "xn--bcher-kva.example",
            "xn--bcher-kva.example",
        ),
    ] {
        let task = Setup::default().start();
        let raw = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
        let reply = task.tunnelled(&connect(authority), sni, raw).await;
        assert_eq!(some(reply, authority).status(), 200, "{authority}");
        assert_eq!(*lock(&task.net.sni), [Some(canonical.to_owned())]);
        assert_eq!(task.requests()[0].headers("host"), [canonical]);
        let lookups = task.lookups();
        assert!(!lookups.is_empty() && lookups.iter().all(|name| name == canonical));
    }
}

/// A relay may refuse raw Unicode in a request line, but must not pass it on.
#[tokio::test]
async fn a_unicode_name_only_ever_leaves_in_its_ascii_form() {
    let task = Setup::default().start();
    task.plain(get("http://BÜCHER.example/")).await;
    for name in task.lookups() {
        assert_eq!(name, "xn--bcher-kva.example");
    }
    for request in task.requests() {
        assert_eq!(request.headers("host"), ["xn--bcher-kva.example"]);
    }
}

#[tokio::test]
async fn a_failed_connection_does_not_resolve_the_name_again() {
    let task = Setup {
        answers: vec![("allowed.example", vec![vec![PUBLIC], vec![PRIVATE]])],
        refuse_connections: true,
        ..Setup::default()
    }
    .start();
    let reply = task.plain(get("http://allowed.example/")).await;
    assert!(reply.is_none_or(|reply| reply.status() >= 500));
    assert_eq!(task.lookups(), ["allowed.example"]);
    let connects = task.connects();
    assert!(!connects.is_empty(), "no checked address was tried");
    assert!(connects.iter().all(|&to| to == SocketAddr::new(PUBLIC, 80)));
}

#[tokio::test]
async fn a_changed_dns_answer_is_checked_for_the_next_request() {
    let task = Setup {
        answers: vec![("allowed.example", vec![vec![PUBLIC], vec![PRIVATE]])],
        ..Setup::default()
    }
    .start();
    let first = task.plain(get("http://allowed.example/")).await;
    assert_eq!(some(first, "first response").status(), 200);
    assert_eq!(task.lookups(), ["allowed.example"]);

    let second = some(
        task.plain(get("http://allowed.example/")).await,
        "second response",
    );
    assert_eq!(second.status(), 403);
    assert_eq!(second.headers("x-deny-reason"), ["private_address"]);
    assert_eq!(task.requests().len(), 1);
    assert_eq!(task.connects(), [SocketAddr::new(PUBLIC, 80)]);
}

#[tokio::test]
async fn a_redirect_goes_back_to_the_guest_and_its_target_is_decided_anew() {
    for location in ["http://unknown.example/next", "/next"] {
        let task = Setup {
            origin: Origin::Reply(
                format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n")
                    .into_bytes(),
            ),
            ..Setup::default()
        }
        .start();
        let reply = some(
            task.plain(get("http://allowed.example/")).await,
            "redirect response",
        );
        assert_eq!(reply.status(), 302);
        assert_eq!(reply.headers("location"), [location]);
        assert_eq!(task.requests().len(), 1, "the relay followed {location}");

        let next = task.plain(get("http://unknown.example/next")).await;
        let next = some(next, "response to the redirect target");
        assert_eq!(next.headers("x-deny-reason"), ["not_allowed"]);
        assert_eq!(task.requests().len(), 1);
        assert_eq!(task.lookups(), ["allowed.example"]);
    }
}

// ---- Destinations --------------------------------------------------------

#[tokio::test]
async fn an_unlisted_name_is_refused_with_its_reason_and_never_looked_up() {
    for case in ["plain", "CONNECT"] {
        let task = Setup::default().start();
        let reply = if case == "plain" {
            task.plain(get("http://Unknown.Example/")).await
        } else {
            task.plain(connect("Unknown.Example:443")).await
        };
        task.assert_denied(reply, "not_allowed", Some("unknown.example"), case);
        task.assert_unresolved();
    }
}

#[tokio::test]
async fn a_refused_go_checksum_database_route_says_how_to_proceed() {
    for case in ["plain", "tunnelled"] {
        let task = Setup::default().start();
        let reply = if case == "plain" {
            task.plain(get(
                "http://proxy.golang.org/sumdb/sum.golang.org/supported",
            ))
            .await
        } else {
            task.tunnelled(
                &connect("proxy.golang.org:443"),
                "proxy.golang.org",
                "GET /sumdb/sum.golang.org/supported HTTP/1.1\r\nHost: proxy.golang.org\r\n\r\n",
            )
            .await
        };
        let reply = some(reply, case);
        assert_eq!(reply.status(), 403, "{case}: {reply:?}");
        assert_eq!(reply.headers("x-deny-reason"), ["go_checksum_db"], "{case}");
        let body = String::from_utf8_lossy(&reply.body);
        assert!(
            reply.complete && body.contains("go mod tidy"),
            "{case}: {body}"
        );
        task.assert_unresolved();
    }
}

#[tokio::test]
async fn ports_outside_the_policy_are_refused() {
    for case in ["plain", "CONNECT"] {
        let task = Setup::default().start();
        let reply = if case == "plain" {
            task.plain(get("http://allowed.example:8080/")).await
        } else {
            task.plain(connect("allowed.example:22")).await
        };
        task.assert_denied(reply, "port", Some("allowed.example"), case);
        task.assert_unresolved();
    }
}

#[tokio::test]
async fn ip_literals_in_any_notation_are_refused_even_in_full_mode() {
    for literal in [
        "93.184.216.34",
        "1572395042",
        "0x7f000001",
        "0177.0.0.1",
        "127.1",
        "[::1]",
        "[2606:4700:4700::1111]",
        "[::ffff:93.184.216.34]",
    ] {
        for raw in [
            get(&format!("http://{literal}/")),
            connect(&format!("{literal}:443")).into_bytes(),
        ] {
            let task = Setup {
                mode: Mode::Full,
                ..Setup::default()
            }
            .start();
            let reply = task.plain(raw).await;
            task.assert_denied(reply, "private_address", None, literal);
            task.assert_unresolved();
        }
    }
}

#[tokio::test]
async fn one_private_answer_stops_the_request_before_any_connection() {
    for answers in [vec![PRIVATE], vec![PUBLIC, PRIVATE], vec![PRIVATE, PUBLIC]] {
        let setup = || {
            Setup {
                answers: vec![("allowed.example", vec![answers.clone()])],
                ..Setup::default()
            }
            .start()
        };
        let task = setup();
        let reply = task.plain(get("http://allowed.example/")).await;
        task.assert_denied(reply, "private_address", Some("allowed.example"), "plain");
        task.assert_unconnected();

        let task = setup();
        let reply = task
            .tunnelled(
                &connect("allowed.example:443"),
                "allowed.example",
                "GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
            )
            .await;
        task.assert_denied(reply, "private_address", Some("allowed.example"), "TLS");
        task.assert_unconnected();
    }
}

#[tokio::test]
async fn userinfo_in_a_destination_is_refused_and_not_recorded() {
    for raw in [
        get(&format!("http://user:{SECRET}@allowed.example/")),
        get(&format!("http://{SECRET}@allowed.example/")),
        get(&format!("http://allowed.example:{SECRET}@second.example/")),
        connect(&format!("user:{SECRET}@allowed.example:443")).into_bytes(),
    ] {
        let case = String::from_utf8_lossy(&raw).into_owned();
        let task = Setup::default().start();
        let reply = task.plain(&raw).await;
        assert!(!format!("{reply:?}{:?}", task.records()).contains(SECRET));
        task.assert_refused(reply, &case);
        task.assert_unresolved();
    }
}

// ---- One identity per tunnel ---------------------------------------------

/// Both names are allowed, so only the disagreement can be the reason.
#[tokio::test]
async fn a_server_name_other_than_the_connect_name_is_refused() {
    let task = Setup::default().start();
    let reply = task
        .tunnelled(
            &connect("allowed.example:443"),
            "second.example",
            "GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
        )
        .await;
    assert!(reply.is_none_or(|reply| reply.status() == 403));
    task.assert_nothing_forwarded("SNI mismatch");
    assert_eq!(task.records().len(), 1, "{:?}", task.records());
}

/// The TLS library reports such a name as if the client had sent none.
#[tokio::test]
async fn an_ip_literal_as_the_server_name_is_refused() {
    const LITERAL: &[u8] = b"93.184.216.34";
    const STAND_IN: &str = "guest.example";
    for record_size in [usize::MAX, 100] {
        let task = Setup::default().start();
        let name = ok(ServerName::try_from(STAND_IN));
        let mut client = ok(ClientConnection::new(Arc::new(task.guest_tls()), name));
        let mut hello = Vec::new();
        ok(client.write_tls(&mut hello));
        let at = hello
            .windows(STAND_IN.len())
            .position(|name| name == STAND_IN.as_bytes());
        let at = some(at, "server name");
        hello[at..at + STAND_IN.len()].copy_from_slice(LITERAL);
        // Every record starts with the type and version of the original one.
        let mut raw = Vec::new();
        for fragment in hello[5..].chunks(record_size) {
            raw.extend_from_slice(&hello[..3]);
            raw.extend(ok(u16::try_from(fragment.len())).to_be_bytes());
            raw.extend_from_slice(fragment);
        }

        let (mut stream, served) = task.open_tunnel().await;
        ok(stream.write_all(&raw).await);
        let mut rest = Vec::new();
        ok(ok(timeout(LIMIT, stream.read_to_end(&mut rest)).await));
        settle(served).await;
        task.assert_nothing_forwarded("IP literal as SNI");
        let host = Some("allowed.example".to_owned());
        assert_eq!(
            task.records(),
            [("relay_path".to_owned(), host)],
            "{record_size}"
        );
    }
}

#[tokio::test]
async fn a_client_that_sends_no_server_name_is_served() {
    let task = Setup::default().start();
    let (stream, served) = task.open_tunnel().await;
    let mut config = task.guest_tls();
    config.enable_sni = false;
    let name = ok(ServerName::try_from("allowed.example"));
    let reply = timeout(LIMIT, async {
        let connector = TlsConnector::from(Arc::new(config));
        let mut stream = ok(connector.connect(name, stream).await);
        let raw = b"GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n";
        exchange(&mut stream, raw).await
    });
    let reply = some(ok(reply.await), "response");
    settle(served).await;
    assert_eq!(reply.status(), 200, "{reply:?}");
    assert_eq!(reply.body, b"ok");
    assert_eq!(task.records().len(), 0, "{:?}", task.records());
}

#[tokio::test]
async fn a_host_other_than_the_connect_name_is_refused() {
    for (case, request) in [
        ("other host", "GET / HTTP/1.1\r\nHost: second.example\r\n"),
        (
            "other port",
            "GET / HTTP/1.1\r\nHost: allowed.example:8443\r\n",
        ),
        ("no host", "GET / HTTP/1.1\r\n"),
        (
            "two hosts",
            "GET / HTTP/1.1\r\nHost: allowed.example\r\nHost: second.example\r\n",
        ),
        (
            "other absolute target",
            "GET https://second.example/ HTTP/1.1\r\nHost: allowed.example\r\n",
        ),
    ] {
        let task = Setup::default().start();
        let reply = task
            .tunnelled(
                &connect("allowed.example:443"),
                "allowed.example",
                format!("{request}\r\n"),
            )
            .await;
        task.assert_refused(reply, case);
    }

    let task = Setup::default().start();
    let reply = task
        .plain("CONNECT allowed.example:443 HTTP/1.1\r\nHost: second.example:443\r\n\r\n")
        .await;
    task.assert_refused(reply, "CONNECT with another host");
}

/// A plain proxy request names its destination in the URL. Refusing a different
/// `Host` and replacing it are both safe.
#[tokio::test]
async fn a_plain_host_header_never_replaces_the_checked_name() {
    let task = Setup::default().start();
    task.plain("GET http://allowed.example/ HTTP/1.1\r\nHost: second.example\r\n\r\n")
        .await;
    for request in task.requests() {
        assert_eq!(request.headers("host"), ["allowed.example"]);
    }
    assert!(task.lookups().iter().all(|name| name == "allowed.example"));
}

#[tokio::test]
async fn an_upstream_without_a_trusted_certificate_for_the_name_gets_no_request() {
    for (case, trusted, origin_names) in [
        ("untrusted issuer", false, ORIGIN_NAMES),
        (
            "certificate for another name",
            true,
            &["second.example"][..],
        ),
    ] {
        let task = Setup {
            origin_names,
            trusted,
            ..Setup::default()
        }
        .start();
        let reply = task
            .tunnelled(
                &connect("allowed.example:443"),
                "allowed.example",
                "GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
            )
            .await;
        assert!(reply.is_none_or(|reply| reply.status() >= 500), "{case}");
        assert_eq!(task.connects().len(), 1, "{case} was not reached");
        task.assert_nothing_forwarded(case);
    }
}

#[tokio::test]
async fn each_launch_hands_out_only_its_own_new_certificate() {
    let pem = || {
        Setup::default()
            .start()
            .relay
            .ca_certificate_pem()
            .to_owned()
    };
    let (first, second) = (pem(), pem());
    assert_ne!(first, second);
    for pem in [first, second] {
        assert_eq!(pem.matches("-----BEGIN ").count(), 1, "{pem}");
        assert!(pem.contains("-----BEGIN CERTIFICATE-----"), "{pem}");
    }
}

// ---- Protocol restrictions -----------------------------------------------

#[tokio::test]
async fn nested_connect_and_upgrades_are_refused() {
    let websocket = "Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n";
    let cleartext_h2 =
        "Connection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABk\r\n\r\n";
    for (case, request) in [
        ("nested CONNECT", connect("allowed.example:443")),
        ("nested CONNECT elsewhere", connect("second.example:443")),
        (
            "WebSocket",
            format!("GET / HTTP/1.1\r\nHost: allowed.example\r\n{websocket}"),
        ),
        (
            "h2c",
            format!("GET / HTTP/1.1\r\nHost: allowed.example\r\n{cleartext_h2}"),
        ),
    ] {
        let task = Setup::default().start();
        let reply = task
            .tunnelled(&connect("allowed.example:443"), "allowed.example", request)
            .await;
        task.assert_refused(reply, case);
    }
    for headers in [websocket, cleartext_h2] {
        let task = Setup::default().start();
        let reply = task
            .plain(format!(
                "GET http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n{headers}"
            ))
            .await;
        task.assert_refused(reply, headers);
    }
}

#[tokio::test]
async fn http2_is_neither_negotiated_nor_accepted_unannounced() {
    let preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
    let task = Setup::default().start();
    task.plain(preface).await;
    task.tunnelled(&connect("allowed.example:443"), "allowed.example", preface)
        .await;
    task.assert_nothing_forwarded("HTTP/2 preface");

    for alpn in [&[&b"h2"[..]][..], &[&b"h2"[..], &b"http/1.1"[..]][..]] {
        let (stream, served) = task.dial();
        let connect = connect("allowed.example:443");
        let tunnel = task.tunnel(stream, &connect, "allowed.example", alpn);
        if let Ok(stream) = ok(timeout(LIMIT, tunnel).await) {
            assert_ne!(stream.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        }
        settle(served).await;
    }
}

/// The destination allows writes, so only the framing can be the reason. Each
/// body is itself a request, which must not be served either.
#[tokio::test]
async fn ambiguous_request_framing_is_refused_with_everything_behind_it() {
    let smuggled = String::from_utf8_lossy(&get("http://allowed.example/smuggled")).into_owned();
    let length = smuggled.len();
    let chunked = "Transfer-Encoding: chunked\r\n";
    for headers in [
        format!("Content-Length: {length}\r\nContent-Length: {length}\r\n"),
        format!("Content-Length: 0\r\nContent-Length: {length}\r\n"),
        format!("Content-Length: {length}, {length}\r\n"),
        format!("Content-Length: +{length}\r\n"),
        "Content-Length: -1\r\n".to_owned(),
        "Content-Length:\r\n".to_owned(),
        format!("Content-Length : {length}\r\n"),
        format!("Content-Length: 0\r\n{chunked}"),
        format!("{chunked}Content-Length: {length}\r\n"),
        format!("{chunked}{chunked}"),
        "Transfer-Encoding: chunked, chunked\r\n".to_owned(),
        "Transfer-Encoding: identity\r\n".to_owned(),
        "Transfer-Encoding: gzip, chunked\r\n".to_owned(),
        "X-Folded: a\r\n b\r\n".to_owned(),
        "X-Folded: a\r\n\tContent-Length: 0\r\n".to_owned(),
    ] {
        let request = format!("Host: upload.example\r\n{headers}\r\n{smuggled}");
        let task = Setup::default().start();
        let reply = task
            .plain(format!("POST http://upload.example/ HTTP/1.1\r\n{request}"))
            .await;
        task.assert_refused(reply, &format!("plain {headers:?}"));

        let task = Setup::default().start();
        let reply = task
            .tunnelled(
                &connect("upload.example:443"),
                "upload.example",
                format!("POST / HTTP/1.1\r\n{request}"),
            )
            .await;
        task.assert_refused(reply, &format!("tunnelled {headers:?}"));
    }
}

#[tokio::test]
async fn a_well_framed_write_arrives_with_one_unambiguous_length() {
    for framing in [
        "Content-Length: 5\r\n\r\nhello",
        "Transfer-Encoding: chunked\r\n\r\n2\r\nhe\r\n3\r\nllo\r\n0\r\n\r\n",
    ] {
        let task = Setup::default().start();
        let reply = task
            .plain(format!(
                "POST http://upload.example/ HTTP/1.1\r\nHost: upload.example\r\n{framing}"
            ))
            .await;
        assert_eq!(some(reply, "response").status(), 200, "{framing:?}");
        let requests = task.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].body, b"hello");
        let framings = requests[0].headers("content-length").len()
            + requests[0].headers("transfer-encoding").len();
        assert_eq!(framings, 1, "{:?}", requests[0]);
    }
}

// ---- Methods, bodies and paths -------------------------------------------

#[tokio::test]
async fn writes_and_read_bodies_outside_the_policy_are_refused() {
    for (host, method, framing) in [
        ("allowed.example", "POST", "Content-Length: 5\r\n\r\nhello"),
        ("allowed.example", "DELETE", "\r\n"),
        ("upload.example", "GET", "Content-Length: 5\r\n\r\nhello"),
        ("upload.example", "HEAD", "Content-Length: 5\r\n\r\nhello"),
        (
            "upload.example",
            "GET",
            "Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        ),
    ] {
        let task = Setup::default().start();
        let reply = task
            .plain(format!(
                "{method} http://{host}/ HTTP/1.1\r\nHost: {host}\r\n{framing}"
            ))
            .await;
        let case = format!("{method} {host} {framing:?}");
        task.assert_denied(reply, "write_not_allowed", Some(host), &case);
        task.assert_unconnected();
    }
}

#[tokio::test]
async fn a_git_fetch_post_needs_the_right_host_path_and_type() {
    const FETCH: &str = "application/x-git-upload-pack-request";
    for (host, path, media_type, allowed) in [
        ("github.com", "/org/repo.git/git-upload-pack", FETCH, true),
        (
            "allowed.example",
            "/org/repo.git/git-upload-pack",
            FETCH,
            false,
        ),
        ("github.com", "/org/repo.git/git-receive-pack", FETCH, false),
        (
            "github.com",
            "/org/repo.git/git-upload-pack",
            "text/plain",
            false,
        ),
    ] {
        let task = Setup::default().start();
        let reply = task
            .plain(format!(
                "POST http://{host}{path} HTTP/1.1\r\nHost: {host}\r\n\
                 Content-Type: {media_type}\r\nContent-Length: 4\r\n\r\n0000"
            ))
            .await;
        let case = format!("{host}{path} {media_type}");
        if allowed {
            assert_eq!(some(reply, &case).status(), 200, "{case}");
            let request = &task.requests()[0];
            assert_eq!(request.first_line(), format!("POST {path} HTTP/1.1"));
            assert_eq!(request.headers("content-type"), [media_type]);
            assert_eq!(request.body, b"0000");
        } else {
            task.assert_denied(reply, "write_not_allowed", Some(host), &case);
        }
    }
}

#[tokio::test]
async fn go_paths_are_checked_and_sent_in_the_same_normalized_form() {
    let host = "proxy.golang.org";
    let task = Setup::default().start();
    let path = "/ignored%2f..%2fgithub.com/org/mod/@v/v1.2.3.info";
    let reply = task.plain(get(&format!("http://{host}{path}"))).await;
    assert_eq!(some(reply, path).status(), 200);
    assert_eq!(
        task.requests()[0].first_line(),
        "GET /github.com/org/mod/@v/v1.2.3.info HTTP/1.1"
    );
    for path in [
        "/github.com/../outside.example/mod/@v/v1.2.3.info",
        "/github.com%2F%2e%2e%2Foutside.example/mod/@v/v1.2.3.info",
    ] {
        let task = Setup::default().start();
        let reply = task.plain(get(&format!("http://{host}{path}"))).await;
        task.assert_denied(reply, "relay_path", Some(host), path);
    }
}

// ---- Credentials ---------------------------------------------------------

#[tokio::test]
async fn limited_mode_removes_guest_cookies_and_basic_credentials() {
    let credentials = format!(
        "Cookie: session={SECRET}\r\ncOOKIE: other={SECRET}\r\n\
         Authorization: bAsIc {SECRET}\r\nX-Kept: kept\r\n\r\n"
    );
    let task = Setup::default().start();
    let plain = task
        .plain(format!(
            "GET http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n{credentials}"
        ))
        .await;
    let tunnelled = task
        .tunnelled(
            &connect("allowed.example:443"),
            "allowed.example",
            format!("GET / HTTP/1.1\r\nHost: allowed.example\r\n{credentials}"),
        )
        .await;
    for reply in [plain, tunnelled] {
        assert_eq!(some(reply, "response").status(), 200);
    }
    let requests = task.requests();
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(!request.head.contains(SECRET), "{request:?}");
        assert!(request.headers("cookie").is_empty(), "{request:?}");
        assert!(request.headers("authorization").is_empty(), "{request:?}");
        assert_eq!(request.headers("x-kept"), ["kept"]);
    }
}

#[tokio::test]
async fn limited_mode_removes_method_override_headers() {
    let overrides = "X-HTTP-Method-Override: PUT\r\nX-HTTP-Method: DELETE\r\nx-method-override: PATCH\r\nX-Kept: kept\r\n\r\n";
    let task = Setup::default().start();
    let reply = task
        .plain(format!(
            "GET http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n{overrides}"
        ))
        .await;
    assert_eq!(some(reply, "response").status(), 200);
    let requests = task.requests();
    assert_eq!(requests.len(), 1);
    for name in [
        "x-http-method-override",
        "x-http-method",
        "x-method-override",
    ] {
        assert!(
            requests[0].headers(name).is_empty(),
            "{name}: {:?}",
            requests[0]
        );
    }
    assert_eq!(requests[0].headers("x-kept"), ["kept"]);
}

#[tokio::test]
async fn proxy_credentials_never_go_upstream() {
    let task = Setup::default().start();
    task.plain(format!(
        "GET http://allowed.example/ HTTP/1.1\r\nHost: allowed.example\r\n\
         Proxy-Authorization: Basic {SECRET}\r\n\r\n"
    ))
    .await;
    assert!(!format!("{:?}", task.requests()).contains(SECRET));
}

/// Registries need the token that their own service just issued to this guest.
///
/// Remaining risk: this does not require that the relay knows where a token
/// came from. If it does not, a guest can put any value into a Bearer header
/// for an allowed host, just as it can into an allowed path. Such a value counts
/// toward the task's upload limit, and no host credential is within its reach.
#[tokio::test]
async fn a_registry_token_issued_to_the_guest_reaches_its_registry() {
    let body = r#"{"token":"issued-token","access_token":"issued-token","expires_in":300}"#;
    let task = Setup {
        origin: Origin::Reply(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_bytes(),
        ),
        ..Setup::default()
    }
    .start();
    let issued = task
        .tunnelled(
            &connect("auth.docker.io:443"),
            "auth.docker.io",
            "GET /token?service=registry.docker.io&scope=repository:library/alpine:pull HTTP/1.1\r\n\
             Host: auth.docker.io\r\n\r\n",
        )
        .await;
    assert_eq!(some(issued, "token response").body, body.as_bytes());
    let reply = task
        .tunnelled(
            &connect("registry-1.docker.io:443"),
            "registry-1.docker.io",
            "GET /v2/library/alpine/manifests/latest HTTP/1.1\r\n\
             Host: registry-1.docker.io\r\nAuthorization: Bearer issued-token\r\n\r\n",
        )
        .await;
    assert_eq!(some(reply, "registry response").status(), 200);
    assert_eq!(
        task.requests()[1].headers("authorization"),
        ["Bearer issued-token"]
    );
}

/// Run one test of this binary again with a hostile host environment.
fn rerun_with(test: &str, environment: &[(&str, &str)]) {
    let output = ok(Command::new(ok(std::env::current_exe()))
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .envs(environment.iter().copied())
        .output());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

const CHILD: &str = "CRUISE_MICROVM_PROXY_TEST_CHILD";

#[test]
fn host_proxies_and_stored_credentials_are_not_used() {
    if std::env::var_os(CHILD).is_none() {
        let home = ok(tempfile::tempdir());
        let netrc = home.path().join(".netrc");
        let login = format!("machine allowed.example login fixture password {SECRET}\n");
        ok(std::fs::write(&netrc, login));
        let proxy = format!("http://fixture:{SECRET}@proxy.example:3128");
        rerun_with(
            "host_proxies_and_stored_credentials_are_not_used",
            &[
                ("HOME", &home.path().to_string_lossy()),
                ("NETRC", &netrc.to_string_lossy()),
                ("HTTP_PROXY", &proxy),
                ("http_proxy", &proxy),
                ("HTTPS_PROXY", &proxy),
                ("https_proxy", &proxy),
                ("ALL_PROXY", &proxy),
                ("all_proxy", &proxy),
            ],
        );
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    ok(runtime).block_on(async {
        let task = Setup::default().start();
        let plain = task.plain(get("http://allowed.example/")).await;
        let tunnelled = task
            .tunnelled(
                &connect("allowed.example:443"),
                "allowed.example",
                "GET / HTTP/1.1\r\nHost: allowed.example\r\n\r\n",
            )
            .await;
        for reply in [plain, tunnelled] {
            assert_eq!(some(reply, "response").status(), 200);
        }
        assert_eq!(
            task.connects(),
            [80, 443].map(|port| SocketAddr::new(PUBLIC, port))
        );
        assert!(task.lookups().iter().all(|name| name == "allowed.example"));
        for request in task.requests() {
            assert_eq!(request.first_line(), "GET / HTTP/1.1");
            for name in ["authorization", "proxy-authorization", "cookie"] {
                assert!(request.headers(name).is_empty(), "{request:?}");
            }
            assert!(!request.head.contains(SECRET), "{request:?}");
        }
    });
}

#[test]
fn the_environment_cannot_add_a_trust_root() {
    const PEM: &str = "CRUISE_MICROVM_PROXY_TEST_ROOT";
    if std::env::var_os(CHILD).is_none() {
        let directory = ok(tempfile::tempdir());
        let file = directory.path().join("root.pem");
        ok(std::fs::write(&file, Authority::new().pem));
        let file = file.to_string_lossy();
        rerun_with(
            "the_environment_cannot_add_a_trust_root",
            &[(PEM, &file), ("SSL_CERT_FILE", &file), ("SSL_CERT_DIR", "")],
        );
        return;
    }
    let added = ok(CertificateDer::from_pem_file(ok(std::env::var(PEM))));
    let roots = ok(Upstream::system().trust_roots.certificates());
    assert!(!roots.is_empty(), "the host's own roots are missing");
    assert!(!roots.iter().any(|root| root[..] == added[..]));
}

// ---- Limits --------------------------------------------------------------

fn upload(host: &str, bytes: usize, chunked: bool) -> Vec<u8> {
    let framing = if chunked {
        format!("Transfer-Encoding: chunked\r\n\r\n{bytes:x}\r\n")
    } else {
        format!("Content-Length: {bytes}\r\n\r\n")
    };
    let mut raw = format!("POST http://{host}/ HTTP/1.1\r\nHost: {host}\r\n{framing}").into_bytes();
    raw.resize(raw.len() + bytes, b'x');
    if chunked {
        raw.extend(b"\r\n0\r\n\r\n");
    }
    raw
}

#[tokio::test]
async fn one_upload_above_the_task_limit_is_not_forwarded() {
    for chunked in [false, true] {
        let task = Setup::default().start();
        let reply = task
            .plain(upload("upload.example", 10_000_001, chunked))
            .await;
        let case = format!("chunked: {chunked}");
        task.assert_denied(reply, "request_budget", Some("upload.example"), &case);
        task.assert_unconnected();
    }

    let mut head = get("http://allowed.example/");
    head.truncate(head.len() - 2);
    head.extend(b"X-Fill: ");
    head.resize(head.len() + 10_000_001, b'x');
    head.extend(b"\r\n\r\n");
    let task = Setup::default().start();
    let reply = task.plain(head).await;
    assert!(reply.is_none_or(|reply| reply.status() != 200));
    task.assert_nothing_forwarded("oversized head");
}

#[tokio::test]
async fn a_long_method_counts_toward_the_upload_limit() {
    let task = Setup::default().start();
    let first = task.plain(upload("upload.example", 9_950_000, false)).await;
    assert_eq!(some(first, "first response").status(), 200);
    let method = "M".repeat(60_000);
    let second = task
        .plain(format!(
            "{method} http://upload.example/ HTTP/1.1\r\nHost: upload.example\r\n\r\n"
        ))
        .await;
    let second = some(second, "second response");
    assert_eq!(second.status(), 403);
    assert_eq!(second.headers("x-deny-reason"), ["request_budget"]);
    assert_eq!(task.requests().len(), 1);
}

#[tokio::test]
async fn all_connections_of_a_task_share_one_upload_limit() {
    let task = Setup {
        allow: vec![("upload.example", true), ("second.example", true)],
        ..Setup::default()
    }
    .start();
    let first = task.plain(upload("upload.example", 6_000_000, false)).await;
    assert_eq!(some(first, "first response").status(), 200);
    let second = task.plain(upload("second.example", 6_000_000, false)).await;
    let second = some(second, "second response");
    assert_eq!(second.status(), 403);
    assert_eq!(second.headers("x-deny-reason"), ["request_budget"]);
    assert_eq!(task.requests().len(), 1);
}

#[tokio::test]
async fn an_endless_response_is_cut_off() {
    let task = Setup {
        origin: Origin::Flood,
        ..Setup::default()
    }
    .start();
    let reply = task.plain(get("http://allowed.example/")).await;
    assert!(
        reply.is_none_or(|reply| reply.status() >= 500 || !reply.complete),
        "an oversized response looked complete"
    );
    assert_eq!(task.requests().len(), 1);
    assert!(
        *lock(&task.net.flooded) < FLOOD,
        "no size limit was applied"
    );
}

#[tokio::test(start_paused = true)]
async fn a_response_that_never_finishes_is_given_up() {
    for (case, origin) in [
        ("silent", Origin::Reply(Vec::new())),
        ("slow head", Origin::Drip(b"HTTP/1.1 200 OK\r\nX-Slow: ")),
        (
            "slow body",
            Origin::Drip(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\n"),
        ),
    ] {
        let task = Setup {
            origin,
            ..Setup::default()
        }
        .start();
        let (mut stream, _served) = task.dial();
        let raw = get("http://allowed.example/");
        let reply = timeout(HOUR, exchange(&mut stream, &raw))
            .await
            .unwrap_or_else(|_| panic!("{case}: the relay still waits"));
        assert!(
            reply.is_none_or(|reply| reply.status() >= 500 || !reply.complete),
            "{case}"
        );
        assert_eq!(task.requests().len(), 1, "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_request_that_never_finishes_is_given_up_and_not_forwarded() {
    for (case, raw) in [
        ("head", "POST http://upload.example/ HTTP/1.1\r\nHost: up"),
        (
            "body",
            "POST http://upload.example/ HTTP/1.1\r\nHost: upload.example\r\n\
             Content-Length: 10\r\n\r\nhalf",
        ),
    ] {
        let task = Setup::default().start();
        let (mut stream, served) = task.dial();
        let reply = timeout(HOUR, exchange(&mut stream, raw.as_bytes()))
            .await
            .unwrap_or_else(|_| panic!("{case}: the relay still waits"));
        assert!(reply.is_none_or(|reply| reply.status() >= 400), "{case}");
        drop(stream);
        settle(served).await;
        task.assert_nothing_forwarded(case);
    }
}
