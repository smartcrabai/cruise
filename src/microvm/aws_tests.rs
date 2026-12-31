//! The AWS controller against a local HTTP server that plays the Lambda
//! `MicroVMs` endpoint. Credentials are fixed fake values, and no AWS service is
//! contacted. Each test scripts the replies, then checks the outcome and how
//! many requests the controller sent.

use super::{AwsController, AwsSettings, IdentityProbe};
use crate::microvm::controller::{
    Controller, GetOutcome, LaunchOutcome, LaunchRequest, ProbeOutcome, TerminateOutcome,
    Unavailable,
};
use aws_sdk_lambdamicrovms::{
    Client, Config,
    config::{BehaviorVersion, Credentials, Region},
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

const EGRESS: &str = "arn:aws:lambda:us-east-1:000000000000:network-connector:test-egress";
const INGRESS: &str =
    "arn:aws:lambda:us-east-1:aws:network-connector:aws-network-connector:HTTP_INGRESS";
const IMAGE: &str = "arn:aws:lambda:us-east-1:000000000000:microvm-image:test-image";
const VM_ID: &str = "vm-test-1";

/// A service message that echoes an account ID. It must never reach an outcome.
const DENIAL_BODY: &str = r#"{"message":"denied for principal 000000000000"}"#;
const RUN_OK: &str = r#"{"microvmId":"vm-test-1","state":"PENDING","endpoint":"vm.example.invalid","imageArn":"arn:aws:lambda:us-east-1:000000000000:microvm-image:test-image","imageVersion":"1","maximumDurationInSeconds":3600,"startedAt":1767225600}"#;

/// What the controller sends when the script runs out. A 5xx keeps tests honest:
/// an extra request surfaces in the request count, not as a silent success.
fn unscripted() -> Reply {
    Reply::Respond {
        status: 500,
        error: Some("InternalServerException"),
        body: r#"{"message":"unscripted"}"#.into(),
    }
}

enum Reply {
    Respond {
        status: u16,
        error: Option<&'static str>,
        body: String,
    },
    /// Read the request, then close the socket without a response.
    Drop,
    /// Read the request, then never answer.
    Hang,
}

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    /// Path and query, as sent.
    path: String,
    body: String,
}

fn respond(status: u16, error: &'static str, body: impl Into<String>) -> Reply {
    Reply::Respond {
        status,
        error: Some(error),
        body: body.into(),
    }
}

fn ok(body: impl Into<String>) -> Reply {
    Reply::Respond {
        status: 200,
        error: None,
        body: body.into(),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_request(socket: &mut TcpStream) -> Seen {
    let mut buf = Vec::new();
    let head_end = loop {
        if let Some(pos) = find(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
        let mut chunk = [0_u8; 4096];
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break buf.len(),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_owned();
    let path = request_line.next().unwrap_or_default().to_owned();
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < head_end + length {
        let mut chunk = [0_u8; 4096];
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = String::from_utf8_lossy(&buf[head_end..]).into_owned();
    Seen { method, path, body }
}

async fn write_reply(socket: &mut TcpStream, status: u16, error: Option<&str>, body: &str) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        429 => "Too Many Requests",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        body.len()
    );
    if let Some(code) = error {
        let _ = write!(head, "x-amzn-errortype: {code}\r\n");
    }
    head.push_str("\r\n");
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body.as_bytes()).await;
    let _ = socket.shutdown().await;
}

struct Mock {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Mock {
    async fn start(script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap_or_else(|err| panic!("bind test listener: {err}"));
        let addr = listener
            .local_addr()
            .unwrap_or_else(|err| panic!("test listener address: {err}"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut replies = VecDeque::from(script);
        let served = Arc::clone(&seen);
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let reply = replies.pop_front().unwrap_or_else(unscripted);
                let served = Arc::clone(&served);
                tokio::spawn(async move {
                    let request = read_request(&mut socket).await;
                    served
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push(request);
                    match reply {
                        Reply::Respond {
                            status,
                            error,
                            body,
                        } => write_reply(&mut socket, status, error, &body).await,
                        Reply::Drop => {}
                        Reply::Hang => std::future::pending::<()>().await,
                    }
                });
            }
        });
        Self { addr, seen }
    }

    fn requests(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct NoProbe;

impl IdentityProbe for NoProbe {
    fn probe<'a>(&'a self, _vm_id: &'a str, _nonce: &'a str) -> BoxFuture<'a, ProbeOutcome> {
        Box::pin(async { ProbeOutcome::Unreachable })
    }
}

fn settings() -> AwsSettings {
    AwsSettings {
        // A short bound, so the hang case runs quickly.
        launch_timeout: Duration::from_millis(300),
        ..AwsSettings::new(EGRESS, vec![INGRESS.to_owned()])
    }
}

async fn controller_for(script: Vec<Reply>) -> (AwsController, Mock) {
    let mock = Mock::start(script).await;
    let config = Config::builder()
        .behavior_version(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::new(
            "AKIDTESTONLY",
            "test-secret-not-real",
            None,
            None,
            "static-test",
        ))
        .endpoint_url(format!("http://{}", mock.addr))
        .build();
    let controller = AwsController::new(Client::from_conf(config), settings(), Arc::new(NoProbe));
    (controller, mock)
}

fn launch_request(token: &str) -> LaunchRequest {
    LaunchRequest {
        client_token: token.into(),
        image: IMAGE.into(),
        max_lifetime_secs: 3_600,
        nonce: "nonce-1".into(),
    }
}

#[tokio::test]
async fn accepted_launch_sends_one_request_with_the_design_fields() {
    let (controller, mock) = controller_for(vec![ok(RUN_OK)]).await;

    let outcome = controller.launch(launch_request("launch-1")).await;

    assert_eq!(
        outcome,
        LaunchOutcome::Accepted {
            vm_id: VM_ID.into()
        }
    );
    let requests = mock.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/2025-09-09/microvms");
    let body: Value = serde_json::from_str(&requests[0].body).unwrap_or_else(|err| {
        panic!("launch body is not JSON: {err}");
    });
    assert_eq!(body["clientToken"], "launch-1");
    assert_eq!(body["imageIdentifier"], IMAGE);
    assert_eq!(body["egressNetworkConnectors"], json!([EGRESS]));
    assert_eq!(body["ingressNetworkConnectors"], json!([INGRESS]));
    assert_eq!(body["maximumDurationInSeconds"], 3_600);
    assert_eq!(
        body["idlePolicy"],
        json!({
            "maxIdleDurationSeconds": 900,
            "suspendedDurationSeconds": 1800,
            "autoResumeEnabled": false,
        })
    );
    assert_eq!(body["runHookPayload"], "nonce-1");
    assert!(body.get("executionRoleArn").is_none());
}

#[tokio::test]
async fn modeled_refusals_are_rejected_and_never_retried() {
    let refusals = [
        (403, "AccessDeniedException"),
        (400, "ValidationException"),
        (404, "ResourceNotFoundException"),
        (402, "ServiceQuotaExceededException"),
    ];
    for (status, code) in refusals {
        let (controller, mock) = controller_for(vec![respond(status, code, DENIAL_BODY)]).await;

        let outcome = controller.launch(launch_request("launch-2")).await;

        // The reason is the error name alone, without the service message.
        assert_eq!(
            outcome,
            LaunchOutcome::Rejected {
                reason: code.into()
            },
            "{code}"
        );
        assert_eq!(mock.requests().len(), 1, "{code} was retried");
    }
}

#[tokio::test]
async fn ambiguous_launch_failures_are_unknown_and_never_retried() {
    let cases: Vec<(&str, Reply)> = vec![
        ("5xx", respond(500, "InternalServerException", DENIAL_BODY)),
        (
            "insufficient capacity",
            respond(500, "InsufficientCapacityException", DENIAL_BODY),
        ),
        (
            "throttling",
            respond(429, "ThrottlingException", DENIAL_BODY),
        ),
        ("conflict", respond(409, "ConflictException", DENIAL_BODY)),
        (
            "unmodeled 4xx",
            respond(400, "SomeUnmodeledException", DENIAL_BODY),
        ),
        (
            "503 without a body",
            Reply::Respond {
                status: 503,
                error: None,
                body: String::new(),
            },
        ),
        ("unreadable 200", ok("not json")),
        ("200 without a VM id", ok("{}")),
        ("disconnect", Reply::Drop),
        ("timeout", Reply::Hang),
    ];
    for (name, reply) in cases {
        let (controller, mock) = controller_for(vec![reply]).await;

        let outcome = controller.launch(launch_request("launch-3")).await;

        assert_eq!(outcome, LaunchOutcome::Unknown, "{name}");
        assert_eq!(mock.requests().len(), 1, "{name} was retried");
    }
}

#[tokio::test]
async fn lifetime_outside_the_service_range_is_rejected_without_a_request() {
    for secs in [0_u64, 28_801] {
        let (controller, mock) = controller_for(vec![]).await;
        let request = LaunchRequest {
            max_lifetime_secs: secs,
            ..launch_request("launch-4")
        };

        let outcome = controller.launch(request).await;

        assert_eq!(
            outcome,
            LaunchOutcome::Rejected {
                reason: "max lifetime outside 1..=28800 seconds".into()
            }
        );
        assert!(mock.requests().is_empty(), "{secs} reached the service");
    }
}

fn get_ok(state: &str) -> String {
    format!(
        r#"{{"microvmId":"{VM_ID}","state":"{state}","endpoint":"vm.example.invalid","imageArn":"{IMAGE}","imageVersion":"1","maximumDurationInSeconds":3600,"startedAt":1767225600}}"#
    )
}

#[tokio::test]
async fn get_reports_only_a_terminated_state_as_terminated() {
    let (controller, mock) = controller_for(vec![
        ok(get_ok("RUNNING")),
        ok(get_ok("TERMINATED")),
        respond(404, "ResourceNotFoundException", DENIAL_BODY),
        respond(500, "InternalServerException", DENIAL_BODY),
        ok(get_ok("SOMETHING_NEW")),
    ])
    .await;

    assert_eq!(controller.get(VM_ID).await, GetOutcome::Running);
    assert_eq!(controller.get(VM_ID).await, GetOutcome::Terminated);
    // A missing record is not evidence of termination.
    assert_eq!(controller.get(VM_ID).await, GetOutcome::NotFound);
    assert_eq!(controller.get(VM_ID).await, GetOutcome::Unknown);
    assert_eq!(controller.get(VM_ID).await, GetOutcome::Unknown);
    let paths: Vec<String> = mock.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths[0], format!("/2025-09-09/microvms/{VM_ID}"));
}

#[tokio::test]
async fn terminate_success_is_accepted_and_failure_is_unknown() {
    let (controller, mock) = controller_for(vec![
        ok(""),
        respond(500, "InternalServerException", DENIAL_BODY),
    ])
    .await;

    assert_eq!(
        controller.terminate(VM_ID).await,
        TerminateOutcome::Accepted
    );
    assert_eq!(controller.terminate(VM_ID).await, TerminateOutcome::Unknown);
    assert_eq!(mock.requests()[0].method, "DELETE");
}

#[tokio::test]
async fn list_follows_pages_and_skips_terminated_vms() {
    let page_one = format!(
        r#"{{"items":[{{"microvmId":"vm-a","state":"RUNNING","imageArn":"{IMAGE}","imageVersion":"1","startedAt":1767225600}},{{"microvmId":"vm-b","state":"TERMINATED","imageArn":"{IMAGE}","imageVersion":"1","startedAt":1767225600}}],"nextToken":"page-2"}}"#
    );
    let page_two = format!(
        r#"{{"items":[{{"microvmId":"vm-c","state":"PENDING","imageArn":"{IMAGE}","imageVersion":"1","startedAt":1767225600}}]}}"#
    );
    let (controller, mock) = controller_for(vec![ok(page_one), ok(page_two)]).await;

    let ids = controller.list(IMAGE).await;

    assert_eq!(ids, Ok(vec!["vm-a".to_owned(), "vm-c".to_owned()]));
    let requests = mock.requests();
    assert!(requests[0].path.contains("imageIdentifier="));
    assert!(requests[1].path.contains("nextToken=page-2"));
}

#[tokio::test]
async fn list_failure_is_unavailable() {
    let (controller, _mock) =
        controller_for(vec![respond(500, "InternalServerException", DENIAL_BODY)]).await;

    assert_eq!(controller.list(IMAGE).await, Err(Unavailable));
}

#[test]
fn the_token_is_found_under_the_documented_key_in_any_case() {
    // The SDK documents the key as `X-aws-proxy-auth`.
    let documented: std::collections::HashMap<String, String> =
        [("X-aws-proxy-auth".to_owned(), "token".to_owned())].into();
    assert_eq!(super::auth_token_value(&documented), Some("token"));
    let lowered: std::collections::HashMap<String, String> =
        [("x-aws-proxy-auth".to_owned(), "token".to_owned())].into();
    assert_eq!(super::auth_token_value(&lowered), Some("token"));
    assert_eq!(
        super::auth_token_value(&std::collections::HashMap::new()),
        None
    );
}
