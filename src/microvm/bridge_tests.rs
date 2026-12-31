//! Docker contracts for guest programs behind the bridge: the pinned jcode
//! worker runs real `curl` in a container without a network, and this process
//! plays DNS and the origins. No real site is contacted.
//!
//! These results do not show that an AWS microVM has no direct route. Docker's
//! `--network none` removes the route here. AWS needs its own check.

use super::{
    BridgeArgs, COMMAND_FILE_REFUSED, GuestCommand, proxy, start_guest, take_guest_command,
};
use crate::microvm::proxy::{ByteStream, Connector, Resolver, TrustRoots, Upstream};
use clap::Parser as _;
use futures::future::BoxFuture;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;
use tokio_rustls::rustls::{ServerConfig, crypto};

const CHILD: &str = "microvm::bridge::tests::serve_with_synthetic_upstream";
const COMMAND_ENV: &str = "MICROVM_TEST_BRIDGE_COMMAND";
const LOG_ENV: &str = "MICROVM_TEST_UPSTREAM_LOG";
const WORKDIR: &str = "/workspace";
const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));
const PRIVATE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 254, 249, 11));
const BODY: &str = "synthetic-origin-body";
const LIMIT: Duration = Duration::from_secs(90);

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
}

// ---- The host side: the bridge with a synthetic network --------------------

#[derive(Clone)]
struct Log(PathBuf);

impl Log {
    fn write(&self, kind: &str, value: &str) {
        let mut file = ok(std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0));
        ok(writeln!(file, "{}", json!([kind, value])));
    }

    fn read(&self, kind: &str) -> Vec<String> {
        let text = std::fs::read_to_string(&self.0).unwrap_or_default();
        text.lines()
            .map(|line| ok(serde_json::from_str::<(String, String)>(line)))
            .filter(|(key, _)| key == kind)
            .map(|(_, value)| value)
            .collect()
    }
}

struct Net {
    log: Log,
    tls: TlsAcceptor,
    root: Vec<u8>,
}

impl Net {
    fn new(log: Log) -> Self {
        let mut params = ok(CertificateParams::new(Vec::new()));
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = ok(KeyPair::generate());
        let root = ok(params.self_signed(&key)).der().to_vec();
        let issuer = Issuer::new(params, key);
        let key = ok(KeyPair::generate());
        let leaf = ok(CertificateParams::new(["allowed.example".to_owned()]));
        let leaf = ok(leaf.signed_by(&key, &issuer));
        let provider = Arc::new(crypto::aws_lc_rs::default_provider());
        let config = ok(ok(
            ServerConfig::builder_with_provider(provider).with_safe_default_protocol_versions()
        )
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        ));
        Self {
            log,
            tls: TlsAcceptor::from(Arc::new(config)),
            root,
        }
    }
}

impl Resolver for Arc<Net> {
    /// Every name resolves, so a lookup of a refused name cannot go unnoticed.
    fn resolve(&self, name: &str) -> io::Result<Vec<IpAddr>> {
        self.log.write("lookup", name);
        Ok(vec![if name == "private.example" {
            PRIVATE
        } else {
            PUBLIC
        }])
    }
}

impl Connector for Arc<Net> {
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<Box<dyn ByteStream>>> {
        self.log.write("connect", &address.to_string());
        let net = self.clone();
        Box::pin(async move {
            let (near, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let mut stream = net.tls.accept(far).await?;
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await?);
                }
                let head = String::from_utf8_lossy(&head);
                net.log
                    .write("request", head.lines().next().unwrap_or_default());
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                    BODY.len()
                );
                stream.write_all(reply.as_bytes()).await?;
                stream.shutdown().await
            });
            Ok(Box::new(near) as Box<dyn ByteStream>)
        })
    }
}

impl TrustRoots for Arc<Net> {
    fn certificates(&self) -> io::Result<Vec<Vec<u8>>> {
        Ok(vec![self.root.clone()])
    }
}

/// The bridge reads its guest command from a file that only this user can read,
/// as the launcher must write it.
fn write_command_file(path: &Path, argv: &[String], env: &[(&str, &str)]) {
    use std::os::unix::fs::OpenOptionsExt as _;
    let env: BTreeMap<&str, &str> = env.iter().copied().collect();
    let command = json!({ "argv": argv, "env": env });
    let mut file = ok(std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path));
    ok(file.write_all(&ok(serde_json::to_vec(&command))));
}

#[derive(clap::Parser)]
struct Options {
    #[command(flatten)]
    bridge: BridgeArgs,
}

#[test]
#[ignore = "child of the Docker guest network fixture"]
fn serve_with_synthetic_upstream() {
    let command_file = std::env::var(COMMAND_ENV)
        .unwrap_or_else(|_| panic!("run through scripts/check_microvm_isolation.sh"));
    let log = Log(ok(std::env::var(LOG_ENV)).into());
    let options = [
        "bridge",
        "--workdir",
        WORKDIR,
        "--no-default-domains",
        "--no-network-specific-translation",
        "--allow",
        "allowed.example",
        "--allow",
        "private.example",
        "--command-file",
        command_file.as_str(),
    ];
    let arguments = options.map(str::to_owned);
    let options = ok(Options::try_parse_from(arguments));
    // No launch option can replace the network, so the subcommand cannot run here.
    let net = Arc::new(Net::new(log.clone()));
    let upstream = Upstream {
        resolver: Box::new(net.clone()),
        connector: Box::new(net.clone()),
        trust_roots: Box::new(net),
    };
    let record: proxy::Record = Box::new(move |rejection| {
        let name = rejection.hostname.unwrap_or_default();
        log.write("refusal", &format!("{} {name}", rejection.reason));
    });
    let runtime = ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build());
    let result = runtime.block_on(super::serve(options.bridge, upstream, record));
    // A read of the real stdin cannot be cancelled, so do not wait for it.
    runtime.shutdown_background();
    ok(result);
}

// ---- The jcode side: one container per test ---------------------------------

fn required(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!("BLOCKED: {name} is not set; run scripts/check_microvm_isolation.sh")
    })
}

fn output(command: &mut Command) -> String {
    let result = ok(command.output());
    assert!(
        result.status.success(),
        "BLOCKED: {command:?}: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8_lossy(&result.stdout).trim().to_owned()
}

/// The invoking user's daemon, but not their Docker settings: those can put
/// proxy variables into every container.
fn docker_command(home: &Path) -> Vec<String> {
    let docker = output(Command::new("/bin/sh").args(["-c", "command -v docker"]));
    let host = match (
        std::env::var("DOCKER_CONTEXT"),
        std::env::var("DOCKER_HOST"),
    ) {
        (Err(_), Ok(host)) => host,
        _ => output(Command::new(&docker).args([
            "context",
            "inspect",
            "--format",
            "{{(index .Endpoints \"docker\").Host}}",
        ])),
    };
    // `env` takes its options before the variables.
    let mut command = ["/usr/bin/env", "-u", "DOCKER_CONTEXT"]
        .map(str::to_owned)
        .to_vec();
    command.extend([
        format!("HOME={}", home.display()),
        format!("DOCKER_HOST={host}"),
    ]);
    for name in ["DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH"] {
        if let Ok(value) = std::env::var(name) {
            command.push(format!("{name}={value}"));
        }
    }
    command.push(docker);
    command
}

/// This test's own container, removed even if it never started.
struct Container {
    docker: Vec<String>,
    name: String,
}

impl Drop for Container {
    fn drop(&mut self) {
        // `--rm` has usually removed a container that started.
        let _ = Command::new(&self.docker[0])
            .args(&self.docker[1..])
            .args(["rm", "-f", &self.name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct Guest {
    /// Dropped before `root`, which is the HOME of its Docker commands.
    container: Container,
    root: tempfile::TempDir,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    calls: u64,
}

impl Guest {
    fn start() -> Self {
        let jcode = PathBuf::from(required("MICROVM_JCODE_GUEST"));
        let runtime = required("CRUISE_MICROVM_GUEST_RUNTIME");
        let image = required("MICROVM_CURL_IMAGE");
        let root = ok(tempfile::tempdir());
        let docker = docker_command(root.path());
        let jcode_name = ok(jcode
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or("name"));
        let guest_jcode = format!("/opt/{jcode_name}");
        let container = Container {
            docker,
            name: format!("cruise-guest-net-{}", uuid::Uuid::new_v4().simple()),
        };
        let (docker, name) = (&container.docker, container.name.as_str());
        let run = |arguments: &[&str]| {
            output(Command::new(&docker[0]).args(&docker[1..]).args(arguments))
        };
        run(&[
            "create",
            "--rm",
            "-i",
            "--name",
            name,
            "--pull",
            "never",
            "--network",
            "none",
            // Docker otherwise copies the host's resolver, which the guest agent
            // refuses. A loopback resolver with no listener is the same as none.
            "--dns",
            "127.0.0.1",
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--workdir",
            WORKDIR,
            "--env",
            "JCODE_NO_TELEMETRY=1",
            &image,
            "/opt/cruise-runtime",
            "internal",
            "microvm-guest",
            "--jcode",
            &guest_jcode,
            "--workdir",
            WORKDIR,
        ]);
        let mut files = vec![
            (runtime, "/opt/cruise-runtime".to_owned()),
            (jcode.display().to_string(), guest_jcode.clone()),
        ];
        if jcode_name == "jcode-linux-x86_64" {
            files.push((
                format!("{}.bin", jcode.display()),
                format!("{guest_jcode}.bin"),
            ));
        }
        for (source, destination) in &files {
            // `docker cp` keeps the owner and the mode, and root in this container
            // cannot override them. The caller's umask must not matter.
            let staged = root.path().join("staged");
            ok(std::fs::copy(source, &staged));
            ok(std::fs::set_permissions(
                &staged,
                std::fs::Permissions::from_mode(0o755),
            ));
            let staged = staged.to_string_lossy();
            run(&["cp", &staged, &format!("{name}:{destination}")]);
        }

        let mut command = docker.clone();
        command.extend(["start", "-ai", name].map(str::to_owned));
        let command_file = root.path().join("guest-command.json");
        write_command_file(&command_file, &command, &[]);
        let mut child = ok(Command::new(ok(std::env::current_exe()))
            .args(["--ignored", "--exact", CHILD, "--nocapture"])
            .env(COMMAND_ENV, &command_file)
            .env(LOG_ENV, root.path().join("upstream.log"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn());
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap_or_else(|| panic!("no stdout"));
        let (sender, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                // The test runner of the child also prints to this stream.
                if let Some(start) = line.find("{\"") {
                    let _ = sender.send(line[start..].to_owned());
                }
            }
        });
        Self {
            container,
            root,
            child,
            stdin,
            lines,
            calls: 0,
        }
    }

    fn log(&self, kind: &str) -> Vec<String> {
        Log(self.root.path().join("upstream.log")).read(kind)
    }

    /// The output of one Bash call by the guest's jcode worker. The script must
    /// end with status 0 and report failures of its own commands as text.
    fn bash(&mut self, script: &str) -> String {
        self.calls += 1;
        let call = json!({
            "type": "call", "id": self.calls, "name": "bash",
            "input": {"command": script, "run_in_background": false},
            "session_id": "session", "message_id": "message",
            "tool_call_id": format!("tool-call-{}", self.calls), "working_dir": WORKDIR,
        });
        let stdin = self.stdin.as_mut().unwrap_or_else(|| panic!("closed"));
        ok(writeln!(stdin, "{call}").and_then(|()| stdin.flush()));
        loop {
            let line = ok(self.lines.recv_timeout(LIMIT));
            let frame: Value = ok(serde_json::from_str(&line));
            if frame["type"] == "result" {
                assert!(frame["error"].is_null(), "{frame}");
                return frame["output"].as_str().unwrap_or_default().to_owned();
            }
        }
    }

    /// Fetch from the allowed origin after removing `unset` from the environment.
    fn fetch(&mut self, unset: &[&str]) -> String {
        let removed = unset.iter().flat_map(|name| ["-u", *name]);
        let env: Vec<&str> = std::iter::once("env").chain(removed).collect();
        let env = env.join(" ");
        self.bash(&format!(
            "{env} curl -q -sS --max-time 30 https://allowed.example/read 2>&1; echo \" status=$?\""
        ))
    }

    fn assert_fetches(&mut self, unset: &[&str]) {
        let output = self.fetch(unset);
        assert!(
            output.contains(&format!("{BODY} status=0")),
            "curl without {unset:?} did not get the origin's reply: {output}"
        );
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // Closing stdin lets the bridge and the guest agent stop on their own.
        self.stdin.take();
        for _ in 0..150 {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
#[ignore = "requires Docker and pinned jcode; run scripts/check_microvm_isolation.sh"]
fn docker_guest_curl_verifies_the_relay_through_its_environment() {
    let mut guest = Guest::start();
    // The guest agent adds the relay's CA to the system's trust store before it
    // answers a call. jcode refuses to delete that store, so Docker does it.
    guest.bash("true");
    let container = &guest.container;
    output(
        Command::new(&container.docker[0])
            .args(&container.docker[1..])
            .args(["exec", &container.name, "rm", "-rf", "/etc/ssl/certs"]),
    );
    guest.assert_fetches(&[]);
    // Programs that use OpenSSL's defaults know only this variable.
    guest.assert_fetches(&["CURL_CA_BUNDLE"]);
    assert_eq!(guest.log("request"), ["GET /read HTTP/1.1"; 2]);
    assert_eq!(guest.log("lookup"), ["allowed.example"; 2]);
    // The relay connects to the address it checked, and to nothing else.
    let address = format!("{PUBLIC}:443");
    assert_eq!(guest.log("connect"), [address.as_str(); 2]);
    // Without the variables nothing is trusted, so the fetches above needed them.
    let output = guest.fetch(&["CURL_CA_BUNDLE", "SSL_CERT_FILE", "SSL_CERT_DIR"]);
    assert!(
        !output.contains("status=0") && !output.contains(BODY),
        "curl trusted the relay without a certificate: {output}"
    );
}

#[test]
#[ignore = "requires Docker and pinned jcode; run scripts/check_microvm_isolation.sh"]
fn docker_guest_curl_verifies_the_relay_through_the_system_trust_store() {
    let mut guest = Guest::start();
    guest.assert_fetches(&["CURL_CA_BUNDLE", "SSL_CERT_FILE", "SSL_CERT_DIR"]);
}

#[test]
#[ignore = "requires Docker and pinned jcode; run scripts/check_microvm_isolation.sh"]
fn docker_guest_is_refused_other_names_and_private_addresses_with_a_reason() {
    let mut guest = Guest::start();
    guest.assert_fetches(&[]);
    for (name, reason) in [
        ("unknown.example", "not_allowed"),
        ("private.example", "private_address"),
    ] {
        let output = guest.bash(&format!(
            "curl -q -sS --max-time 30 -D - https://{name}/read 2>&1; echo"
        ));
        let expected = format!("x-deny-reason: {reason}");
        assert!(
            output.to_ascii_lowercase().contains(&expected),
            "{name}: {output}"
        );
        assert!(!output.contains(BODY), "{name}: {output}");
        let refusal = format!("{reason} {name}");
        assert!(guest.log("refusal").contains(&refusal), "{refusal}");
    }
    let lookups = guest.log("lookup");
    assert!(
        !lookups.contains(&"unknown.example".into()),
        "a refused name reached DNS: {lookups:?}"
    );
    // Only the first, allowed fetch opened a connection.
    assert_eq!(guest.log("connect"), [format!("{PUBLIC}:443")]);
}

/// The relay works in the same guest, so the failures below are not those of a
/// guest that cannot run anything. The addresses are reserved for documentation
/// or link-local, so no real site is contacted if a route does exist.
#[test]
#[ignore = "requires Docker and pinned jcode; run scripts/check_microvm_isolation.sh"]
fn docker_guest_has_no_direct_tcp_udp_dns_or_metadata_route() {
    let mut guest = Guest::start();
    guest.assert_fetches(&[]);
    for target in [
        "tcp/192.0.2.1/443",
        "tcp/2001:db8::1/443",
        "udp/192.0.2.1/9",
        "udp/192.0.2.53/53",
        "tcp/192.0.2.53/53",
        "tcp/169.254.169.254/80",
    ] {
        let output = guest.bash(&format!(
            "LC_ALL=C timeout 5 bash -c 'echo probe > /dev/{target}' 2>&1; echo \"status=$?\""
        ));
        // A timeout would also be a failure, but it would not show a missing route.
        let unreachable = ["Network is unreachable", "No route to host"]
            .iter()
            .any(|reason| output.contains(reason))
            || (target.contains("::") && output.contains("Cannot assign requested address"));
        assert!(
            unreachable && !output.contains("status=0"),
            "{target}: {output}"
        );
    }
    let output = guest.bash("timeout 20 getent ahosts allowed.example; echo \"status=$?\"");
    assert!(!output.contains("status=0"), "direct DNS: {output}");
    assert_eq!(guest.log("lookup"), ["allowed.example"]);
}

#[test]
fn the_guest_command_file_must_be_private_and_survives_every_launch() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("command.json");
    let argv = ["/bin/true", "--flag"].map(str::to_owned);
    write_command_file(&path, &argv, &[("TRANSPORT_TOKEN", "secret-command-1")]);
    ok(std::fs::set_permissions(
        &path,
        std::fs::Permissions::from_mode(0o644),
    ));
    let error = match take_guest_command(&path) {
        Ok(_) => panic!("a file other users can read was accepted"),
        Err(error) => error.to_string(),
    };
    assert_eq!(error, COMMAND_FILE_REFUSED);
    assert!(path.exists(), "a refused file is left for its owner");

    ok(std::fs::set_permissions(
        &path,
        std::fs::Permissions::from_mode(0o600),
    ));
    let expected = GuestCommand {
        argv: argv.to_vec(),
        env: BTreeMap::from([("TRANSPORT_TOKEN".to_owned(), "secret-command-1".to_owned())]),
    };
    // A retry or resume launches the same worker command again.
    assert_eq!(ok(take_guest_command(&path)), expected);
    assert_eq!(ok(take_guest_command(&path)), expected);
    assert!(path.exists(), "the bridge deleted the launcher's file");
}

#[test]
fn the_transport_child_gets_its_secret_from_the_environment_not_argv() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("command.json");
    let argv = ["/bin/sh", "-c", "printf '%s' \"$TRANSPORT_TOKEN\""].map(str::to_owned);
    write_command_file(&path, &argv, &[("TRANSPORT_TOKEN", "secret-env-2")]);
    ok(std::fs::set_permissions(
        &path,
        std::fs::Permissions::from_mode(0o600),
    ));
    let command = ok(take_guest_command(&path));
    assert!(
        command.argv.iter().all(|arg| !arg.contains("secret-env-2")),
        "the secret reached argv"
    );
    let runtime = ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build());
    let output: io::Result<std::process::Output> = runtime.block_on(async {
        let child = start_guest(&command)?;
        child.wait_with_output().await
    });
    let output = ok(output);
    assert_eq!(output.stdout, b"secret-env-2");
}

#[test]
fn the_guest_command_file_is_never_followed_through_a_link() {
    let dir = ok(tempfile::tempdir());
    let target = dir.path().join("command.json");
    write_command_file(&target, &["/bin/true".to_owned()], &[]);
    let link = dir.path().join("link.json");
    ok(std::os::unix::fs::symlink(&target, &link));
    let error = match take_guest_command(&link) {
        Ok(_) => panic!("a link was followed"),
        Err(error) => error.to_string(),
    };
    assert_eq!(error, COMMAND_FILE_REFUSED);
    assert!(target.exists());
}

#[test]
fn an_invalid_guest_command_file_is_not_quoted_in_its_error() {
    let dir = ok(tempfile::tempdir());
    let path = dir.path().join("command.json");
    ok(std::fs::write(&path, "not json secret-command-2"));
    ok(std::fs::set_permissions(
        &path,
        std::fs::Permissions::from_mode(0o600),
    ));
    let error = match take_guest_command(&path) {
        Ok(_) => panic!("invalid JSON was accepted"),
        Err(error) => error.to_string(),
    };
    assert!(!error.contains("secret-command-2"), "{error}");
}
