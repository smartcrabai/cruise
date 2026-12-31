use crate::microvm::proxy::{Relay, Upstream};
use std::io::{BufRead as _, Write as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("fixture failed: {error:?}"))
}

/// The host end of `scripts/check_microvm_docker_egress.sh`: the production
/// proxy with the host's real DNS and TCP. Each input line is a JSON string with
/// the bytes of one proxy connection, each output line one with the reply.
#[tokio::test]
#[ignore = "standalone Docker relay fixture"]
async fn docker_egress_driver() {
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
    let mut output = ok(OpenOptions::new().write(true).open(format!("/dev/fd/{fd}")));
    let relay = ok(Relay::new(
        ok(args.policy()),
        Upstream::system(),
        Box::new(|_| {}),
    ));
    for line in io::stdin().lock().lines() {
        let request: String = ok(serde_json::from_str(&ok(line)));
        let (mut guest, host) = tokio::io::duplex(64 * 1024);
        let exchange = async {
            ok(guest.write_all(request.as_bytes()).await);
            ok(guest.shutdown().await);
            let mut reply = Vec::new();
            ok(guest.read_to_end(&mut reply).await);
            reply
        };
        let (_, reply) = tokio::join!(relay.serve(Box::new(host)), exchange);
        let reply = ok(serde_json::to_string(&String::from_utf8_lossy(&reply)));
        ok(writeln!(output, "{reply}"));
    }
}
