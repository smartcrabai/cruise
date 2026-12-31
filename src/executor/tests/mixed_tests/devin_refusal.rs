//! Exercise the real executor with a scripted ACP peer on stdio. The CLI
//! entry-point case is in `tests/devin_acp_cli.rs`.
use super::*;
use crate::test_support::fake_acp::{self, LOG_ENV, SCENARIO_ENV};
use serde_json::Value;
use std::time::Instant;

const RATE_LIMIT: &str = "Reached free model rate limit";
const SHORT_RESET: &str = "Your limit will reset in 1 seconds.";

struct Fixture {
    root: tempfile::TempDir,
    repo: std::path::PathBuf,
    stub: std::path::PathBuf,
    primary: String,
    spare: String,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("limit-")
            .tempdir()
            .unwrap_or_else(|error| panic!("{error}"));
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::init_git_repo(&repo);
        let stub = fake_acp::write_devin_stub(
            root.path(),
            &std::env::current_exe().unwrap_or_else(|error| panic!("{error}")),
            "backend::devin::tests::fake_devin_agent",
        );
        let id = root
            .path()
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let primary = format!("{id}-primary");
        let spare = format!("{id}-spare");
        Self {
            root,
            repo,
            stub,
            primary,
            spare,
        }
    }

    fn log(&self) -> std::path::PathBuf {
        self.root.path().join("frames.jsonl")
    }

    fn env(&self, mut scenario: Value) -> HashMap<String, String> {
        if scenario.get("sessionModel").is_none() {
            scenario["sessionModel"] = json!(self.primary);
        }
        HashMap::from([
            (SCENARIO_ENV.into(), scenario.to_string()),
            (LOG_ENV.into(), self.log().to_string_lossy().into_owned()),
        ])
    }

    fn mixed(&self) -> ModelSpec {
        disabled_window_spec(json!([
            {"model": self.primary, "sdk": "devin"},
            {"model": self.spare, "command": ["/bin/sh", "-c", "printf x >> fallback-invoked; /bin/cat"]},
        ]))
    }

    fn scalar(&self) -> ModelSpec {
        disabled_window_spec(json!(self.primary))
    }

    fn request<'a>(
        &'a self,
        env: &'a HashMap<String, String>,
        model: &'a ModelSpec,
    ) -> PromptRun<'a> {
        let mut req = base_req(env);
        req.model = Some(model);
        req.working_dir = Some(&self.repo);
        req.max_retries = 1;
        req
    }

    fn prompt_count(&self) -> usize {
        fake_acp::frames(&self.log())
            .iter()
            .filter(|frame| frame["method"] == "session/prompt")
            .count()
    }

    async fn run<T>(&self, future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(
            Duration::from_secs(15),
            DEVIN_TEST_BINARY.scope(self.stub.clone(), future),
        )
        .await
        .unwrap_or_else(|_| panic!("Devin prompt exceeded the fixture deadline"))
    }
}

fn policy(opt_in: bool, max_delay_ms: u64) -> Arc<RetryPolicy> {
    Arc::new(RetryPolicy::new(crate::config::RetryConfig {
        devin_prompt_limit_resend: opt_in,
        max_delay_ms,
        ..Default::default()
    }))
}

async fn execute(
    fixture: &Fixture,
    req: PromptRun<'_>,
    policy: Option<Arc<RetryPolicy>>,
) -> Result<PromptOutcome> {
    fixture
        .run(retry::with_active_policy(policy, Executor::Devin.run(req)))
        .await
}

fn frames(scenario: &mut Value) -> &mut Vec<Value> {
    scenario["promptFrames"]
        .as_array_mut()
        .unwrap_or_else(|| panic!("scenario must contain prompt frames"))
}

fn update(payload: Value) -> Value {
    let mut frame =
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "sess-1"}});
    frame["params"]["update"] = payload;
    frame
}

fn stopped(scenario: &mut Value) -> &mut Value {
    frames(scenario)
        .iter_mut()
        .find(|frame| frame["method"] == "_cognition.ai/agent_stopped")
        .unwrap_or_else(|| panic!("scenario must contain agent_stopped"))
}

fn take_notices(items: &Recorder) -> Vec<String> {
    std::mem::take(
        &mut *items
            .lock()
            .unwrap_or_else(|e| panic!("recorder lock: {e}")),
    )
}

async fn assert_barrier(fixture: &Fixture, req: PromptRun<'_>, opt_in: bool, reason: &str) {
    let notices = recorder();
    let on_notice = |message: &str| record(&notices, message);
    let req = PromptRun {
        on_notice: Some(&on_notice),
        ..req
    };
    let Err(error) = execute(fixture, req, Some(policy(opt_in, 1000))).await else {
        panic!("{reason}: unsafe refusal was replayed");
    };
    assert!(error.prompt_replay_blocked(), "{reason}: {error}");
    assert!(!crate::auto_requeue::is_eligible_error(&error));
    assert!(error.to_string().contains(RATE_LIMIT), "{reason}: {error}");
    assert!(
        RetryPolicy::backend_cooldown_remaining(&Sdk::Devin.into(), &fixture.primary).is_some(),
        "{reason}: missing shared cooldown"
    );
    assert_eq!(fixture.prompt_count(), 1, "{reason}: {error}");
    assert!(
        !fixture.repo.join("fallback-invoked").exists(),
        "{reason}: command invoked"
    );
    let notices = take_notices(&notices);
    assert!(
        notices.iter().any(|notice| {
            [
                fixture.primary.as_str(),
                "not switching",
                reason,
                "30 min",
                RATE_LIMIT,
            ]
            .iter()
            .all(|fragment| notice.contains(fragment))
        }),
        "{reason}: missing stop and cooldown notice: {notices:?}"
    );
}

async fn assert_mixed_barrier(fixture: &Fixture, scenario: Value, opt_in: bool, reason: &str) {
    let env = fixture.env(scenario);
    let model = fixture.mixed();
    assert_barrier(fixture, fixture.request(&env, &model), opt_in, reason).await;
}

// A valid zero-effect report is present except where a case specifically
// changes it. Enabling the legacy opt-in must not bypass concrete activity.
macro_rules! barrier_case {
    ($name:ident, $opt_in:literal, $reason:literal, |$scenario:ident| $change:block) => {
        #[tokio::test]
        async fn $name() {
            let fixture = Fixture::new();
            let mut $scenario = fake_acp::observed_usage_limit(SHORT_RESET);
            $change
            assert_mixed_barrier(&fixture, $scenario, $opt_in, $reason).await;
        }
    };
}

barrier_case!(
    message_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        scenario["chunks"] = json!(["part of the answer"]);
    }
);
barrier_case!(
    thought_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        frames(&mut scenario).push(update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}})));
    }
);
barrier_case!(
    tool_call_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        frames(&mut scenario).push(update(json!({"sessionUpdate": "tool_call", "toolCallId": "tool-1", "title": "Run a command", "kind": "execute", "status": "pending"})));
    }
);
barrier_case!(
    permission_request_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        scenario["permissions"] =
            json!([{"toolCallId": "tool-1", "kind": "execute", "rawInput": {"command": "pwd"}}]);
    }
);
barrier_case!(
    unknown_notification_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        frames(&mut scenario).push(json!({"jsonrpc": "2.0", "method": "_cognition.ai/future_method", "params": {"sessionId": "sess-1"}}));
    }
);
barrier_case!(
    unknown_update_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        frames(&mut scenario).push(update(json!({"sessionUpdate": "future_update"})));
    }
);
barrier_case!(
    nonzero_tool_calls_block_replay,
    true,
    "output/tool activity",
    |scenario| {
        stopped(&mut scenario)["params"]["stats"]["toolCalls"] = json!(1);
    }
);
barrier_case!(
    nonzero_files_changed_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        stopped(&mut scenario)["params"]["stats"]["filesChanged"] = json!(1);
    }
);
barrier_case!(
    nonzero_commands_run_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        stopped(&mut scenario)["params"]["stats"]["commandsRun"] = json!(1);
    }
);
barrier_case!(
    malformed_second_report_blocks_replay,
    false,
    "no zero-effect report",
    |scenario| {
        let mut second = stopped(&mut scenario).clone();
        second["params"]["stats"]["filesChanged"] = json!("0");
        frames(&mut scenario).push(second);
    }
);
barrier_case!(
    missing_counter_blocks_replay,
    false,
    "no zero-effect report",
    |scenario| {
        stopped(&mut scenario)["params"]["stats"] = json!({"toolCalls": 0, "filesChanged": 0});
    }
);
barrier_case!(
    no_report_blocks_replay_without_opt_in,
    false,
    "no zero-effect report",
    |scenario| {
        frames(&mut scenario).retain(|frame| frame["method"] != "_cognition.ai/agent_stopped");
    }
);
barrier_case!(
    cost_increase_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        scenario["costBeforeError"] = json!(0.25);
    }
);
barrier_case!(
    refused_close_blocks_replay,
    true,
    "session cleanup failed",
    |scenario| {
        scenario["closeError"] = json!({"code": -32000, "message": "session failed to close"});
    }
);

#[tokio::test]
async fn acknowledged_close_without_confirmed_reaping_blocks_replay() {
    use crate::backend::devin::FAIL_DEVIN_REAP;
    use std::sync::atomic::{AtomicBool, Ordering};

    let fixture = Fixture::new();
    let env = fixture.env(fake_acp::observed_usage_limit(SHORT_RESET));
    let model = fixture.mixed();
    let reached_wait = Arc::new(AtomicBool::new(false));
    FAIL_DEVIN_REAP
        .scope(
            Arc::clone(&reached_wait),
            assert_barrier(
                &fixture,
                fixture.request(&env, &model),
                true,
                "session cleanup failed",
            ),
        )
        .await;
    assert!(
        reached_wait.load(Ordering::Relaxed),
        "post-kill wait not reached"
    );
}

barrier_case!(
    batch_with_output_blocks_replay_despite_a_zero_report,
    true,
    "output/tool activity",
    |scenario| {
        frames(&mut scenario).push(json!([update(json!({
            "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "partial"},
        }))]));
    }
);
barrier_case!(
    underflowing_nonzero_stop_counter_blocks_replay,
    true,
    "output/tool activity",
    |scenario| {
        *stopped(&mut scenario) = json!(
            r#"{"jsonrpc":"2.0","method":"_cognition.ai/agent_stopped","params":{"sessionId":"sess-1","stats":{"toolCalls":1e-9999999999,"filesChanged":0,"commandsRun":0}}}"#
        );
    }
);

fn take_stop_report(scenario: &mut Value) -> Value {
    let report = std::mem::take(stopped(scenario));
    frames(scenario).retain(|frame| !frame.is_null());
    report
}

#[tokio::test]
async fn a_foreign_or_unscoped_report_cannot_attest_before_or_during_close() {
    for key in ["promptFrames", "afterCloseFrames"] {
        for session in [Some("another-session"), None] {
            let fixture = Fixture::new();
            let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
            let mut stop = take_stop_report(&mut scenario);
            if let Some(session) = session {
                stop["params"]["sessionId"] = json!(session);
            } else if let Some(params) = stop["params"].as_object_mut() {
                params.remove("sessionId");
            }
            if key == "promptFrames" {
                frames(&mut scenario).push(stop);
            } else {
                scenario[key] = json!([stop]);
            }
            assert_mixed_barrier(&fixture, scenario, false, "no zero-effect report").await;
        }
    }
}

#[tokio::test]
async fn a_valid_report_during_close_permits_replay_only_after_reaping() {
    let fixture = Fixture::new();
    let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
    let mut stop = take_stop_report(&mut scenario);
    stop["params"]["stats"]["toolCalls"] = json!(0.0);
    scenario["beforeCloseFrames"] = json!([stop]);
    let env = fixture.env(scenario);
    let model = fixture.mixed();
    let notices = recorder();
    let on_notice = |message: &str| {
        if message.contains("Fallback:") {
            let pid =
                fake_acp::agent_pid(&fixture.log()).unwrap_or_else(|| panic!("missing agent pid"));
            assert!(
                !fake_acp::process_alive(pid),
                "fallback before Devin was reaped"
            );
        }
        record(&notices, message);
    };
    let mut req = fixture.request(&env, &model);
    req.on_notice = Some(&on_notice);
    assert!(
        execute(&fixture, req, Some(policy(false, 1000)))
            .await
            .is_ok()
    );
    assert_eq!(fixture.prompt_count(), 1);
    assert_eq!(
        std::fs::read(fixture.repo.join("fallback-invoked")).unwrap_or_default(),
        b"x"
    );
    assert_eq!(
        recorded(&notices)
            .iter()
            .filter(|notice| notice.contains("Fallback:"))
            .count(),
        1
    );
}

barrier_case!(
    malformed_late_report_invalidates_earlier_proof,
    false,
    "no zero-effect report",
    |scenario| {
        let mut stop = stopped(&mut scenario).clone();
        stop["params"]["stats"]["toolCalls"] = json!("0");
        scenario["afterCloseFrames"] = json!([stop]);
    }
);

#[tokio::test]
async fn changed_worktree_blocks_replay() {
    let fixture = Fixture::new();
    let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
    scenario["promptFile"] = json!("README.md");
    assert_mixed_barrier(&fixture, scenario, true, "working tree changed").await;
    assert_eq!(
        std::fs::read(fixture.repo.join("README.md")).unwrap_or_default(),
        b"changed by ACP peer"
    );
}

#[tokio::test]
async fn tracked_executable_bit_change_blocks_replay() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Fixture::new();
    let file = fixture.repo.join("README.md");
    let original = std::fs::read(&file).unwrap_or_else(|error| panic!("{error}"));
    let before = std::fs::metadata(&file).unwrap_or_else(|error| panic!("{error}"));
    let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
    scenario["promptChmod"] = json!("README.md");
    assert_mixed_barrier(&fixture, scenario, true, "working tree changed").await;
    let after = std::fs::metadata(&file).unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        before.permissions().mode() ^ after.permissions().mode(),
        0o100
    );
    assert_eq!(std::fs::read(&file).unwrap_or_default(), original);
}

#[tokio::test]
async fn tracked_symlink_retarget_to_identical_contents_blocks_replay() {
    let fixture = Fixture::new();
    let link = fixture.repo.join("link");
    std::fs::write(fixture.repo.join("first"), "identical")
        .unwrap_or_else(|error| panic!("{error}"));
    std::fs::write(fixture.repo.join("second"), "identical")
        .unwrap_or_else(|error| panic!("{error}"));
    std::os::unix::fs::symlink("first", &link).unwrap_or_else(|error| panic!("{error}"));
    crate::test_support::run_git_ok(&fixture.repo, &["add", "--", "link", "first", "second"]);
    let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
    scenario["promptSymlink"] = json!(["link", "second"]);
    assert_mixed_barrier(&fixture, scenario, true, "working tree changed").await;
    assert_eq!(
        std::fs::read_link(&link).unwrap_or_default(),
        Path::new("second")
    );
    assert_eq!(std::fs::read(&link).unwrap_or_default(), b"identical");
}

#[tokio::test]
async fn git_enumeration_failure_prevents_replay_at_capture_and_comparison() {
    for fail_capture in [true, false] {
        let fixture = Fixture::new();
        let generated = fixture.repo.join("target");
        std::fs::create_dir(&generated).unwrap_or_else(|error| panic!("{error}"));
        let file = generated.join("fixture.txt");
        std::fs::write(&file, "original").unwrap_or_else(|error| panic!("{error}"));
        crate::test_support::run_git_ok(&fixture.repo, &["add", "-f", "target/fixture.txt"]);
        let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
        scenario["promptFile"] = json!("target/fixture.txt");
        if fail_capture {
            std::fs::write(
                fixture.repo.join(".git/index"),
                "invalid index from fixture",
            )
            .unwrap_or_else(|error| panic!("{error}"));
        } else {
            scenario["promptCorruptIndex"] = json!(true);
        }
        assert_mixed_barrier(
            &fixture,
            scenario,
            true,
            "working tree comparison unavailable",
        )
        .await;
        assert_eq!(
            std::fs::read(&file).unwrap_or_default(),
            b"changed by ACP peer"
        );
    }
}

#[tokio::test]
async fn a_confirmed_non_repository_can_prove_an_unchanged_tree() {
    let fixture = Fixture::new();
    let plain = fixture.root.path().join("plain");
    std::fs::create_dir(&plain).unwrap_or_else(|error| panic!("{error}"));
    let env = fixture.env(fake_acp::observed_usage_limit(SHORT_RESET));
    let model = fixture.mixed();
    let mut req = fixture.request(&env, &model);
    req.working_dir = Some(&plain);
    let answer = execute(&fixture, req, Some(policy(false, 1000)))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_ne!(answer.result.output, "");
    assert_eq!(fixture.prompt_count(), 1);
    assert_eq!(
        std::fs::read(plain.join("fallback-invoked")).unwrap_or_default(),
        b"x"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_during_fallback_capture_prevents_dispatch() {
    assert_cancellation_during_devin_scan(3, false).await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_during_refusal_comparison_preserves_the_barrier() {
    assert_cancellation_during_devin_scan(2, true).await;
}

async fn assert_cancellation_during_devin_scan(gate_at: usize, preserve_refusal: bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let fixture = Fixture::new();
    let env = fixture.env(fake_acp::observed_usage_limit(SHORT_RESET));
    let model = disabled_window_spec(json!([
        {"model": fixture.primary, "sdk": "devin"},
        {"model": fixture.spare, "sdk": "devin"},
    ]));
    let cancel = CancellationToken::new();
    let notices = recorder();
    let on_notice = |message: &str| record(&notices, message);
    let mut req = fixture.request(&env, &model);
    req.on_notice = Some(&on_notice);
    req.cancel_token = Some(&cancel);

    let (entered, wait_for_scan) = tokio::sync::oneshot::channel();
    let entered = std::sync::Mutex::new(Some(entered));
    let (release, wait_for_release) = std::sync::mpsc::channel();
    let wait_for_release = std::sync::Mutex::new(wait_for_release);
    let scans = AtomicUsize::new(0);
    let hook = Arc::new(move || {
        if scans.fetch_add(1, Ordering::Relaxed) + 1 == gate_at {
            if let Some(entered) = entered
                .lock()
                .unwrap_or_else(|error| panic!("{error}"))
                .take()
            {
                let _ = entered.send(());
            }
            wait_for_release
                .lock()
                .unwrap_or_else(|error| panic!("{error}"))
                .recv_timeout(Duration::from_secs(10))
                .unwrap_or_else(|error| panic!("{error}"));
        }
    });
    let (finished, completion) = tokio::sync::oneshot::channel();
    let (result, responsive) = tokio::join!(
        async {
            let result = DEVIN_SCAN_HOOK
                .scope(hook, execute(&fixture, req, Some(policy(false, 1000))))
                .await;
            let _ = finished.send(());
            result
        },
        async {
            tokio::time::timeout(Duration::from_secs(5), wait_for_scan)
                .await
                .unwrap_or_else(|error| panic!("scan gate: {error}"))
                .unwrap_or_else(|error| panic!("scan signal: {error}"));
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
            let responsive = matches!(
                tokio::time::timeout(Duration::from_secs(2), completion).await,
                Ok(Ok(()))
            );
            let _ = release.send(());
            responsive
        },
    );
    assert!(
        responsive,
        "cancellation did not settle while the scan was blocked"
    );
    let Err(error) = result else {
        panic!("cancelled scan dispatched a prompt")
    };
    if preserve_refusal {
        assert!(
            error.prompt_replay_blocked() && error.to_string().contains(RATE_LIMIT),
            "{error}"
        );
        assert!(
            recorded(&notices)
                .iter()
                .any(|notice| notice.contains("cancelled") && notice.contains("30 min"))
        );
    } else {
        assert!(matches!(error, CruiseError::Interrupted), "{error}");
    }
    assert_eq!(fixture.prompt_count(), 1);
    assert_eq!(
        fake_acp::frames(&fixture.log())
            .iter()
            .filter(|frame| frame.get("pid").is_some())
            .count(),
        1
    );
}

#[tokio::test]
async fn resumed_refusal_blocks_replay_despite_zero_effect_report() {
    let fixture = Fixture::new();
    let mut scenario = fake_acp::observed_usage_limit(SHORT_RESET);
    scenario["resume"] = json!(true);
    let env = fixture.env(scenario);
    let model = disabled_window_spec(json!([
        {"model": fixture.primary, "sdk": "devin"},
        {"model": fixture.spare, "sdk": "devin"},
    ]));
    let mut req = fixture.request(&env, &model);
    req.resume = Some(SdkSessionId {
        sdk: Sdk::Devin,
        id: "sess-1".into(),
    });
    assert_barrier(&fixture, req, true, "resumed session").await;
    assert!(
        fake_acp::frames(&fixture.log())
            .iter()
            .any(|frame| frame["method"].as_str() == Some("session/resume"))
    );
}

#[tokio::test]
async fn single_candidate_waits_at_the_delay_boundary_then_succeeds() {
    assert_one_second_wait(SHORT_RESET, Some(policy(false, 1000))).await;
}

#[tokio::test]
async fn retry_after_seconds_at_the_cap_waits_and_resends_once() {
    assert_one_second_wait("Retry-After: 1", Some(policy(false, 1000))).await;
}

#[tokio::test]
async fn retry_after_milliseconds_at_the_cap_waits_and_resends_once() {
    assert_one_second_wait("Retry-After-Ms: 1000", Some(policy(false, 1000))).await;
}

#[tokio::test]
async fn scalar_without_policy_reports_the_error_and_not_a_cooldown() {
    assert_one_second_wait(SHORT_RESET, None).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn retry_dispatch_waits_for_prose_reset() {
    assert_retry_dispatch_deadline(SHORT_RESET).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn retry_dispatch_waits_for_retry_after_seconds() {
    assert_retry_dispatch_deadline("Retry-After: 1").await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn retry_dispatch_waits_for_retry_after_milliseconds() {
    assert_retry_dispatch_deadline("Retry-After-Ms: 1000").await;
}

async fn assert_retry_dispatch_deadline(hint: &str) {
    use tokio::time::Instant as VirtualInstant;

    let fixture = Fixture::new();
    let env = HashMap::new();
    let model = fixture.scalar();
    let announced_at = std::sync::Mutex::new(None);
    let on_notice = |message: &str| {
        if message.contains("Retrying in 1s after provider reset") {
            *announced_at
                .lock()
                .unwrap_or_else(|error| panic!("{error}")) = Some(VirtualInstant::now());
        }
    };
    let mut req = fixture.request(&env, &model);
    req.on_notice = Some(&on_notice);
    let mut dispatches = Vec::new();
    // Avoid Fixture::run's timeout and return in-memory streams, so only
    // the executor's retry sleep can advance the paused clock before dispatch.
    let (answer, _) = run_with_candidates(
        &req,
        Sdk::Devin.into(),
        Some(policy(false, 1000)),
        None,
        None,
        |sdk, model| {
            dispatches.push((sdk, model.map(str::to_owned), VirtualInstant::now()));
            Ok(canned(vec![if dispatches.len() == 1 {
                StreamChunk::DevinLimit(
                    LimitError {
                        provider: "Devin".into(),
                        detail: format!("{RATE_LIMIT}\n{hint}"),
                    },
                    DevinRefusal::ZeroEffectReport,
                )
            } else {
                StreamChunk::Done("answer after reset".into())
            }]))
        },
    )
    .await
    .unwrap_or_else(|error| panic!("{hint}: {error}"));
    assert_eq!(answer.result.output, "answer after reset");
    assert_eq!(dispatches.len(), 2, "{hint}: expected exactly one retry");
    for (sdk, model, _) in &dispatches {
        assert_eq!(*sdk, Sdk::Devin, "{hint}");
        assert_eq!(model.as_deref(), Some(fixture.primary.as_str()), "{hint}");
    }
    let announced_at = announced_at
        .into_inner()
        .unwrap_or_else(|error| panic!("{error}"))
        .unwrap_or_else(|| panic!("{hint}: missing one-second backoff notice"));
    let elapsed = dispatches[1].2.duration_since(announced_at);
    assert!(
        elapsed >= Duration::from_secs(1),
        "{hint}: retry dispatched after {elapsed:?}, before the advertised one-second reset"
    );
}

async fn assert_one_second_wait(hint: &str, retry_policy: Option<Arc<RetryPolicy>>) {
    let fixture = Fixture::new();
    let mut scenario = fake_acp::observed_usage_limit(hint);
    scenario["refuseOnce"] = json!(true);
    scenario["chunksAfterRefusal"] = json!(["answer after reset"]);
    let env = fixture.env(scenario);
    let model = fixture.scalar();
    let notices = std::sync::Mutex::new(Vec::new());
    let on_notice = |message: &str| {
        notices
            .lock()
            .unwrap_or_else(|error| panic!("{error}"))
            .push(message.to_owned());
    };
    let mut req = fixture.request(&env, &model);
    req.on_notice = Some(&on_notice);
    let policy_enabled = retry_policy.is_some();
    let answer = execute(&fixture, req, retry_policy)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(fixture.prompt_count(), 2);
    assert_eq!(answer.result.output, "answer after reset");
    let notices = notices
        .into_inner()
        .unwrap_or_else(|error| panic!("{error}"));
    let backoff = notices
        .iter()
        .find(|notice| {
            let notice = notice.to_ascii_lowercase();
            notice.contains(&fixture.primary.to_ascii_lowercase())
                && notice.contains("limit")
                && ["1.0s", "1s", "1 second"]
                    .iter()
                    .any(|duration| notice.contains(duration))
                && (notice.contains("retrying")
                    || notice.contains("waiting")
                    || notice.contains("backoff"))
        })
        .unwrap_or_else(|| {
            panic!("missing model, delay and reason in backoff notice: {notices:?}")
        });
    assert!(
        backoff.contains("Error:") && backoff.contains(RATE_LIMIT),
        "{backoff}"
    );
    assert!(backoff.contains(hint), "{backoff}");
    assert_eq!(
        backoff.contains("cooling down for 30 minutes"),
        policy_enabled,
        "{backoff}"
    );
}

#[tokio::test]
async fn single_candidate_consumes_only_the_configured_retry_budget() {
    let fixture = Fixture::new();
    let env = fixture.env(fake_acp::observed_usage_limit(SHORT_RESET));
    let model = fixture.scalar();
    let Err(error) = execute(
        &fixture,
        fixture.request(&env, &model),
        Some(policy(false, 1000)),
    )
    .await
    else {
        panic!("every prompt in the fixture is limited");
    };
    assert_eq!(
        fixture.prompt_count(),
        2,
        "one initial prompt and one retry: {error}"
    );
    assert!(
        !error.prompt_replay_blocked(),
        "both attempts were proven effect-free: {error}"
    );
    assert!(error.to_string().contains(RATE_LIMIT), "{error}");
}

async fn assert_no_wait(reset_hint: &str, max_delay_ms: u64, usable_hint: bool) {
    let fixture = Fixture::new();
    let notices = recorder();
    let on_notice = |message: &str| record(&notices, message);
    let env = fixture.env(fake_acp::observed_usage_limit(reset_hint));
    let model = fixture.scalar();
    let mut req = fixture.request(&env, &model);
    req.on_notice = Some(&on_notice);
    let Err(error) = execute(&fixture, req, Some(policy(false, max_delay_ms))).await else {
        panic!("unexpected success for reset hint {reset_hint:?}");
    };
    assert_eq!(fixture.prompt_count(), 1, "{error}");
    assert!(
        !error.prompt_replay_blocked(),
        "the refusal was effect-free: {error}"
    );
    assert!(error.to_string().contains(RATE_LIMIT), "{error}");
    let notices = take_notices(&notices);
    assert!(
        !notices.iter().any(|notice| notice.contains("Retrying in")),
        "{notices:?}"
    );
    if !usable_hint {
        assert!(
            notices.iter().any(|notice| {
                notice.contains("no usable provider reset delay is available")
                    && notice.contains(RATE_LIMIT)
                    && notice.contains(reset_hint)
            }),
            "{notices:?}"
        );
    }
}

#[tokio::test]
async fn long_devin_reset_is_not_clamped_into_the_retry_budget() {
    // Sixty seconds would be within this budget, but the real reset is not.
    assert_no_wait("Your limit will reset in 2 hours.", 90_000, true).await;
}

#[tokio::test]
async fn long_retry_after_header_is_not_clamped_into_the_retry_budget() {
    assert_no_wait("Retry-After: 7200", 90_000, true).await;
}

#[tokio::test]
async fn minute_reset_announces_the_full_wait_and_cancellation_prevents_resend() {
    let fixture = Fixture::new();
    let reset_hint = "Your limit will reset in 2 minutes.";
    let env = fixture.env(fake_acp::observed_usage_limit(reset_hint));
    let model = fixture.scalar();
    let cancel = CancellationToken::new();
    let notices = recorder();
    let on_notice = |message: &str| {
        record(&notices, message);
        let text = message.to_ascii_lowercase();
        if text.contains("retrying") || text.contains("waiting") || text.contains("backoff") {
            cancel.cancel();
        }
    };
    let mut req = fixture.request(&env, &model);
    req.cancel_token = Some(&cancel);
    req.on_notice = Some(&on_notice);
    let result = execute(&fixture, req, Some(policy(false, 120_000))).await;
    let notices = take_notices(&notices);
    assert!(
        matches!(result, Err(CruiseError::Interrupted)),
        "{result:?}, {notices:?}"
    );
    assert_eq!(fixture.prompt_count(), 1);
    let notice = notices
        .iter()
        .find(|notice| {
            notice.lines().next().is_some_and(|line| {
                line.contains(&fixture.primary)
                    && line.contains("Retrying in 120s after provider reset")
            })
        })
        .unwrap_or_else(|| panic!("missing full reset delay: {notices:?}"));
    assert!(
        notice.lines().skip(1).any(|line| {
            line.contains("Error:") && line.contains(RATE_LIMIT) && line.contains(reset_hint)
        }),
        "missing provider error: {notice}"
    );
}

#[tokio::test]
async fn effect_free_refusal_without_a_hint_does_not_use_exponential_backoff() {
    assert_no_wait("", 90_000, false).await;
    assert_no_wait("Retry-After: 0", 90_000, false).await;
    assert_no_wait("Retry-After: 0.5", 90_000, false).await;
}

#[tokio::test]
async fn devin_barrier_cooldown_is_shared_with_later_runs_but_does_not_gate_a_scalar() {
    let fixture = Fixture::new();
    let mut refusal = fake_acp::observed_usage_limit(SHORT_RESET);
    frames(&mut refusal).clear();
    let env = fixture.env(refusal);
    let mixed = fixture.mixed();
    let Err(error) = execute(
        &fixture,
        fixture.request(&env, &mixed),
        Some(policy(false, 1000)),
    )
    .await
    else {
        panic!("unproven refusal must stop");
    };
    assert!(error.prompt_replay_blocked(), "{error}");
    assert_eq!(fixture.prompt_count(), 1);
    let marker = fixture.repo.join("fallback-invoked");
    assert!(!marker.exists());

    let env = fixture.env(json!({"chunks": ["new Devin answer"]}));
    let notices = recorder();
    let on_notice = |message: &str| record(&notices, message);
    let mut later = fixture.request(&env, &mixed);
    later.prompt = "independent prompt";
    later.on_notice = Some(&on_notice);
    let answer = execute(&fixture, later, Some(policy(false, 1000)))
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        fixture.prompt_count(),
        1,
        "a new request dispatched the cooling model"
    );
    assert_eq!(answer.result.output, "independent prompt");
    assert_eq!(std::fs::read(marker).unwrap_or_default(), b"x");
    let notices = take_notices(&notices);
    assert!(
        notices.iter().any(|notice| {
            notice.contains(&fixture.primary)
                && notice.contains(&fixture.spare)
                && notice.contains("cooling down")
        }),
        "missing startup cooldown notice: {notices:?}"
    );

    let scalar = fixture.scalar();
    let answer = execute(&fixture, fixture.request(&env, &scalar), None)
        .await
        .unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(fixture.prompt_count(), 2);
    assert_eq!(answer.result.output, "new Devin answer");
}

#[tokio::test]
async fn proven_refusal_does_not_block_replay_of_a_later_unstarted_sdk() {
    let fixture = Fixture::new();
    let mut scenario = fake_acp::observed_usage_limit("Your limit will reset in 2 hours.");
    let mut extra_report = stopped(&mut scenario).clone();
    extra_report["params"]["stats"]["toolCalls"] = json!(0.0);
    frames(&mut scenario).extend([
        update(json!({"sessionUpdate": "usage_update", "size": 1000, "used": 0})),
        update(json!({"sessionUpdate": "config_option_update", "configOptions": []})),
        update(json!({"sessionUpdate": "available_commands_update", "availableCommands": []})),
        json!({"jsonrpc": "2.0", "method": "_cognition.ai/output", "params": {"sessionId": "sess-1", "output": "status"}}),
        json!({"jsonrpc": "2.0", "method": "_cognition.ai/mcp/serversChanged", "params": {"sessionId": "sess-1"}}),
        extra_report,
    ]);
    let env = fixture.env(scenario);
    let model = disabled_window_spec(json!([
        {"model": fixture.primary, "sdk": "devin"},
        {"model": format!("fixture/{}", fixture.spare), "sdk": "jcode"},
    ]));
    let req = fixture.request(&env, &model);
    let startup_error = "spare SDK failed before sending the prompt";
    let result = fixture
        .run(run_with_candidates_inner(
            &req,
            Sdk::Devin.into(),
            Some(policy(false, 1000)),
            Some(PreparedCandidates {
                runnable: resolve_candidates(Some(&model), Sdk::Devin),
                permission_rejected: Vec::new(),
            }),
            None,
            (false, true),
            |sdk, selected_model, cooldown_model| match sdk {
                Sdk::Devin => stream_devin_agent(
                    build_devin_config(&req, selected_model)?,
                    req.prompt.into(),
                    cooldown_model,
                ),
                Sdk::Jcode => Err(PromptAttemptError::Safe(CruiseError::ProcessSpawnError(
                    startup_error.into(),
                ))),
            },
        ))
        .await;
    let Err(error) = result else {
        panic!("the spare SDK cannot start");
    };
    assert_eq!(fixture.prompt_count(), 1);
    assert!(error.to_string().contains(startup_error), "{error}");
    assert!(
        !error.prompt_replay_blocked(),
        "neither attempt could have acted: {error}"
    );
}

#[path = "devin_refusal/diagnostics.rs"]
mod diagnostics;
