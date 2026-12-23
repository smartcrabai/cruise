use super::*;

const LONG_RESET: &str = "Your limit will reset in 2 hours.";

fn assert_process_liveness(pid: u64, alive: bool, context: &str) {
    assert_eq!(
        fake_acp::process_alive(pid),
        alive,
        "agent {pid}: {context}"
    );
}

fn devin_cooldown(model: &str) -> Duration {
    RetryPolicy::backend_cooldown_remaining(&Sdk::Devin.into(), model)
        .unwrap_or_else(|| panic!("expected an active Devin cooldown for {model}"))
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "two interleaved runs need paired fixture names in one timeline"
)]
async fn cooldown_is_shared_before_close_and_is_not_refreshed_at_switch() {
    let a = Fixture::new();
    let b = Fixture::new();
    let model = a.mixed();
    let gate = a.root.path().join("release-close");
    let mut refusal = fake_acp::observed_usage_limit(LONG_RESET);
    refusal["closeGate"] = json!(gate);
    let a_env = a.env(refusal);

    let a_log = a.log();
    let a_notices = recorder();
    let on_a_notice = |notice: &str| {
        if notice.contains("Fallback:") && notice.contains(&a.spare) {
            let pid = fake_acp::agent_pid(&a_log).unwrap_or_else(|| panic!("missing agent PID"));
            assert_process_liveness(pid, false, "alive at switch");
        }
        record(&a_notices, notice);
    };
    let mut a_req = a.request(&a_env, &model);
    a_req.on_notice = Some(&on_a_notice);

    let b_env = b.env(json!({"chunks": ["answer from Devin"], "sessionModel": a.primary}));
    let b_notices = recorder();
    let on_b_notice = |notice: &str| record(&b_notices, notice);
    let mut b_req = b.request(&b_env, &model);
    b_req.prompt = "independent prompt";
    b_req.on_notice = Some(&on_b_notice);

    let (a_result, (earliest_deadline, latest_deadline)) =
        tokio::join!(execute(&a, a_req, Some(policy(false, 1000))), async {
            tokio::time::timeout(Duration::from_secs(5), async {
                while !fake_acp::frames(&a_log)
                    .iter()
                    .any(|frame| frame["method"].as_str() == Some("session/close"))
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("agent did not receive session/close"));
            let pid = fake_acp::agent_pid(&a_log).unwrap_or_else(|| panic!("missing agent PID"));
            assert_process_liveness(pid, true, "died before gate release");
            assert!(
                recorded(&a_notices)
                    .iter()
                    .all(|notice| !notice.contains("Fallback:"))
            );
            assert!(!a.repo.join("fallback-invoked").exists());

            // The cooldown must already be installed at receipt. Bound its
            // absolute deadline without depending on fixture execution speed.
            let before = Instant::now();
            let remaining = devin_cooldown(&a.primary);
            let after = Instant::now();
            let b_output = execute(&b, b_req, Some(policy(false, 1000)))
                .await
                .unwrap_or_else(|error| panic!("independent run failed: {error}"));
            assert_eq!(b_output.result.output, "independent prompt");
            assert!(!b.log().exists(), "independent run launched Devin");
            assert_eq!(
                std::fs::read(b.repo.join("fallback-invoked")).unwrap_or_default(),
                b"x"
            );
            assert!(recorded(&b_notices).iter().any(|notice| {
                [a.primary.as_str(), a.spare.as_str(), "cooling down"]
                    .iter()
                    .all(|fragment| notice.contains(fragment))
            }));

            tokio::time::sleep(Duration::from_millis(250)).await;
            assert_process_liveness(pid, true, "not held through the second run");
            assert!(!a.repo.join("fallback-invoked").exists());
            std::fs::write(&gate, []).unwrap_or_else(|error| panic!("release close: {error}"));
            (before + remaining, after + remaining)
        });

    a_result.unwrap_or_else(|error| panic!("original run failed: {error}"));
    assert_eq!(a.prompt_count(), 1);
    assert_eq!(
        std::fs::read(a.repo.join("fallback-invoked")).unwrap_or_default(),
        b"x"
    );
    assert!(recorded(&a_notices).iter().any(|notice| {
        [
            "Fallback:",
            a.primary.as_str(),
            a.spare.as_str(),
            RATE_LIMIT,
        ]
        .iter()
        .all(|fragment| notice.contains(fragment))
    }));
    let before = Instant::now();
    let remaining = devin_cooldown(&a.primary);
    let after = Instant::now();
    assert!(
        before + remaining <= latest_deadline && earliest_deadline <= after + remaining,
        "fallback changed the receipt-time cooldown deadline"
    );

    let answer = execute(&b, b.request(&b_env, &model), Some(policy(false, 1000)))
        .await
        .unwrap_or_else(|error| panic!("policy re-entry failed: {error}"));
    assert_ne!(answer.result.output, "");
    assert!(!b.log().exists(), "policy re-entry launched Devin");
    assert_eq!(
        std::fs::read(b.repo.join("fallback-invoked")).unwrap_or_default(),
        b"xx"
    );

    // Without a policy, a scalar request does not gate on shared cooldown.
    let scalar = a.scalar();
    let answer = execute(&b, b.request(&b_env, &scalar), None)
        .await
        .unwrap_or_else(|error| panic!("scalar re-entry failed: {error}"));
    assert_eq!(answer.result.output, "answer from Devin");
    assert_eq!(b.prompt_count(), 1);
}

#[tokio::test]
async fn exhaustion_preserves_edit_preflight_rejection_and_over_cap_refusal() {
    let fixture = Fixture::new();
    let env = fixture.env(fake_acp::observed_usage_limit(LONG_RESET));
    let model = fixture.mixed();
    let notices = recorder();
    let on_notice = |notice: &str| record(&notices, notice);
    let mut req = fixture.request(&env, &model);
    req.permission = crate::config::PermissionMode::Edit;
    req.on_notice = Some(&on_notice);

    let Err(error) = execute(&fixture, req, Some(policy(false, 1000))).await else {
        panic!("the only permitted candidate gave an over-cap reset");
    };
    assert_eq!(fixture.prompt_count(), 1);
    assert!(!fixture.repo.join("fallback-invoked").exists());
    assert!(!error.prompt_replay_blocked(), "{error}");
    assert!(error.to_string().contains(RATE_LIMIT), "{error}");
    assert!(error.to_string().contains(LONG_RESET), "{error}");

    let notices = take_notices(&notices);
    assert!(
        notices.iter().any(|notice| {
            notice.contains("reset exceeds maximum delay") && notice.contains(RATE_LIMIT)
        }),
        "{notices:?}"
    );
    assert!(
        !notices.iter().any(|notice| notice.contains("Retrying in")),
        "{notices:?}"
    );
    let primary = format!("'{}' (cooling down", fixture.primary);
    let spare = format!("'{}' (command cannot honor edit permission)", fixture.spare);
    assert_exhaustion_notice(
        &notices,
        &[&primary, &spare, "Last error:", RATE_LIMIT, LONG_RESET],
    );
}

fn assert_exhaustion_notice(notices: &[String], fragments: &[&str]) {
    assert!(
        notices.iter().any(|notice| {
            notice.contains("all configured models are unavailable")
                && fragments.iter().all(|fragment| notice.contains(fragment))
        }),
        "missing exhaustion details {fragments:?}: {notices:?}"
    );
}
