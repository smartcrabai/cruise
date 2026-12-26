use super::{
    Method, Policy, Reply, Request, System, Target, TranslationSettings, TrustRoots, UserSettings,
    origin_headers, send_checked,
};
use std::{
    net::{IpAddr, SocketAddr},
    process::Command,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpListener,
    time::timeout,
};

#[test]
#[ignore = "standalone Docker relay fixture"]
fn docker_egress_driver() {
    use clap::Parser as _;
    use std::{env, fs::OpenOptions, io};

    let options = env::var("CRUISE_MICROVM_DOCKER_RELAY_ARGS")
        .unwrap_or_else(|_| panic!("run through scripts/check_microvm_docker_egress.sh"));
    let args: Vec<String> = ok(serde_json::from_str(&options));
    let args = ok(super::Args::try_parse_from(
        std::iter::once("docker_egress_driver".to_owned()).chain(args),
    ));
    let fd: u32 = ok(ok(env::var("CRUISE_MICROVM_DOCKER_RELAY_FD")).parse());
    assert!(fd > 2, "framed output must use a separate file descriptor");
    let output = ok(OpenOptions::new().write(true).open(format!("/dev/fd/{fd}")));
    let policy = std::sync::Mutex::new(ok(args.policy()));
    ok(super::run(&policy, io::stdin().lock(), output));
}

const ORIGIN: &str = "checked-origin.invalid";
const IO_LIMIT: Duration = Duration::from_secs(5);
const PROXY_CHILD: &str = "CRUISE_RELAY_PROXY_TEST_CHILD";

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
}

/// The fixture's root, or `None` when the roots cannot be loaded.
struct Roots(Option<Vec<u8>>);

impl TrustRoots for Roots {
    fn certificates(&self) -> std::io::Result<Vec<Vec<u8>>> {
        let root = self.0.clone().ok_or(std::io::ErrorKind::NotFound)?;
        Ok(vec![root])
    }
}

async fn get(
    trust_roots: &dyn TrustRoots,
    scheme: &str,
    host: &str,
    socket: SocketAddr,
    path: &str,
) -> Reply {
    // Fixtures start downstream of admission. No launch flag can use a local target.
    let target = Target {
        url: ok(url::Url::parse(&format!("{scheme}://{host}{path}"))),
        socket,
    };
    let headers = origin_headers(Vec::new(), 0).unwrap_or_else(|| panic!("empty headers"));
    ok(timeout(
        IO_LIMIT,
        send_checked(target, Method::GET, headers, Vec::new(), trust_roots),
    )
    .await)
}

async fn respond(origin: &TcpListener, response: &[u8]) -> String {
    let (mut stream, _) = ok(origin.accept().await);
    let mut request = String::new();
    let mut reader = BufReader::new(&mut stream);
    loop {
        let start = request.len();
        assert_ne!(ok(reader.read_line(&mut request).await), 0);
        if &request[start..] == "\r\n" {
            break;
        }
    }
    ok(stream.write_all(response).await);
    request
}

#[tokio::test]
async fn transport_sends_the_checked_default_go_path() {
    let mut policy = ok(Policy::from_user_settings(&UserSettings {
        mode: None,
        default_domains: true,
        allow: Vec::new(),
        translation: TranslationSettings::Unknown,
    }));
    let checked = ok(policy.check(Request {
        scheme: "http",
        method: "GET",
        hostname: "proxy.golang.org",
        port: 80,
        path_and_query: "/ignored%2f..%2fgithub.com/org/mod/@v/v1.2.3.info",
        headers: &[],
        body: &[],
    }));
    assert_eq!(checked.name, "proxy.golang.org");
    let answers = [IpAddr::from([8, 8, 8, 8])];
    let mut target = ok(policy.admit(checked, &[], &answers));
    let origin = ok(TcpListener::bind(("127.0.0.1", 0)).await);
    target.socket = ok(origin.local_addr());
    let headers = origin_headers(Vec::new(), 0).unwrap_or_else(|| panic!("empty headers"));
    let (reply, request) = ok(timeout(IO_LIMIT, async {
        tokio::join!(
            send_checked(target, Method::GET, headers, Vec::new(), &System),
            respond(&origin, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
        )
    })
    .await);
    assert!(matches!(reply, Reply::Response { status: 200, .. }));
    assert_eq!(
        request.split_once("\r\n").map(|(line, _)| line),
        Some("GET /github.com/org/mod/@v/v1.2.3.info HTTP/1.1")
    );
}

#[test]
fn transport_ignores_proxy_credentials_and_sends_a_clean_read() {
    if std::env::var_os(PROXY_CHILD).is_none() {
        let proxy = ok(std::net::TcpListener::bind(("127.0.0.1", 0)));
        ok(proxy.set_nonblocking(true));
        let address = format!(
            "http://fixture-user:synthetic-secret@{}",
            ok(proxy.local_addr())
        );
        // Isolate proxy environment changes from the rest of the Rust tests.
        let output = ok(Command::new(ok(std::env::current_exe()))
            .args([
                "--exact",
                "microvm::relay::tests::transport_ignores_proxy_credentials_and_sends_a_clean_read",
                "--nocapture",
            ])
            .env(PROXY_CHILD, "1")
            .env_remove("REQUEST_METHOD")
            .env("HTTP_PROXY", &address)
            .env("http_proxy", &address)
            .env("ALL_PROXY", &address)
            .env("all_proxy", &address)
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .output());
        assert!(
            matches!(proxy.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "host proxy received a connection"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    ok(tokio::runtime::Builder::new_current_thread().enable_all().build()).block_on(async {
        let origin = ok(TcpListener::bind(("127.0.0.1", 0)).await);
        let (reply, request) = ok(timeout(IO_LIMIT, async {
            tokio::join!(
                get(&System, "http", ORIGIN, ok(origin.local_addr()), "/read"),
                respond(&origin, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
            )
        }).await);
        assert!(matches!(reply, Reply::Response { status: 200, body_base64, .. } if body_base64 == "b2s="));
        let request = request.to_ascii_lowercase();
        assert!(request.starts_with("get /read http/1.1\r\n"), "{request:?}");
        assert!(request.contains("\r\nhost: checked-origin.invalid\r\n"), "{request:?}");
        for header in ["authorization", "proxy-authorization", "cookie"] {
            assert!(!request.contains(&format!("\r\n{header}:")), "{request:?}");
        }
    });
}

#[tokio::test]
async fn transport_returns_same_origin_redirect_without_a_second_request() {
    let origin = ok(TcpListener::bind(("127.0.0.1", 0)).await);
    let socket = ok(origin.local_addr());
    let (reply, (first, second)) = ok(timeout(IO_LIMIT, async {
        tokio::join!(get(&System, "http", ORIGIN, socket, "/redirect"), async {
            let first = respond(&origin, b"HTTP/1.1 302 Found\r\nLocation: /second\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
            let second = timeout(Duration::from_millis(500), respond(&origin, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")).await;
            (first, second)
        })
    }).await);
    assert!(
        first
            .to_ascii_lowercase()
            .starts_with("get /redirect http/1.1\r\n"),
        "{first:?}"
    );
    assert!(
        second.is_err(),
        "same-origin redirect reached the server: {second:?}"
    );
    assert!(matches!(reply, Reply::Response { status: 302, headers, .. }
        if headers.iter().any(|(name, value)| name == "location" && value == "/second")));
}

#[test]
fn transport_requires_a_complete_local_chain_and_the_original_hostname() {
    use std::{io::BufRead as _, path::PathBuf, process::Stdio};

    const CHILD: &str = "CRUISE_RELAY_TLS_TEST_SOCKETS";
    if let Ok(sockets) = std::env::var(CHILD) {
        let sockets: Vec<SocketAddr> = sockets.split_whitespace().map(|s| ok(s.parse())).collect();
        let [complete, incomplete, wrong_name, missing, environment] = sockets.as_slice() else {
            panic!("expected five fixture sockets: {sockets:?}");
        };
        let pem = PathBuf::from(ok(std::env::var("SSL_CERT_FILE")));
        let roots = Roots(Some(ok(std::fs::read(pem.with_extension("der")))));
        ok(tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build())
        .block_on(async {
            assert!(matches!(get(&roots, "https", ORIGIN, *complete, "/").await,
                Reply::Response { status: 200, body_base64, .. } if body_base64 == "b2s="));
            assert!(matches!(
                get(&roots, "https", ORIGIN, *incomplete, "/").await,
                Reply::UpstreamUnavailable
            ));
            assert!(matches!(
                get(&roots, "https", "wrong-origin.invalid", *wrong_name, "/").await,
                Reply::UpstreamUnavailable
            ));
            assert!(matches!(
                get(&Roots(None), "https", ORIGIN, *missing, "/").await,
                Reply::UpstreamUnavailable
            ));
            // The environment names the root that signed this origin.
            assert!(matches!(
                get(&System, "https", ORIGIN, *environment, "/").await,
                Reply::UpstreamUnavailable
            ));
        });
        return;
    }

    let directory = ok(tempfile::tempdir());
    let mut server = ok(Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/microvm_egress/tls.py"
        ))
        .arg(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn());
    let mut sockets = String::new();
    let stdout = server
        .stdout
        .take()
        .unwrap_or_else(|| panic!("fixture stdout missing"));
    ok(std::io::BufReader::new(stdout).read_line(&mut sockets));
    let output = Command::new(ok(std::env::current_exe()))
        .args([
            "--exact",
            "microvm::relay::tests::transport_requires_a_complete_local_chain_and_the_original_hostname",
            "--nocapture",
        ])
        .env(CHILD, sockets)
        .env("SSL_CERT_DIR", "")
        .env("SSL_CERT_FILE", directory.path().join("root.pem"))
        .output();
    drop(server.stdin.take());
    let observed = ok(server.wait());
    let output = ok(output);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(observed.success(), "unexpected TLS fixture connections");
}
