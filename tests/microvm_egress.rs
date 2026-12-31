//! Contract tests for the feature-gated production policy.
#![cfg(feature = "microvm-experimental")]

use cruise::microvm::egress::{
    AllowRule, Mode, Policy, Rejection, Request, TranslationSettings, UserSettings,
};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

const PUBLIC: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.unwrap_or_else(|error| panic!("unexpected error: {error:?}"))
}

fn err(result: Result<SocketAddr, Rejection>) -> Rejection {
    match result {
        Ok(socket) => panic!("expected rejection, got {socket}"),
        Err(error) => error,
    }
}

fn settings(mode: Option<Mode>, default_domains: bool, allow: &[(&str, bool)]) -> UserSettings {
    UserSettings {
        mode,
        default_domains,
        translation: TranslationSettings::NoNetworkSpecific,
        allow: allow
            .iter()
            .map(|&(hostname, write)| AllowRule {
                hostname: hostname.into(),
                write,
            })
            .collect(),
    }
}

fn policy(mode: Option<Mode>, defaults: bool, allow: &[(&str, bool)]) -> Policy {
    ok(Policy::from_user_settings(&settings(mode, defaults, allow)))
}

fn get(hostname: &str) -> Request<'_> {
    Request {
        scheme: "https",
        method: "GET",
        hostname,
        port: 443,
        path_and_query: "/",
        headers: &[],
        body: &[],
    }
}

fn decide(policy: &mut Policy, request: Request<'_>) -> Result<SocketAddr, Rejection> {
    policy.decide(request, &[], |_| vec![PUBLIC])
}

fn rejected(result: Result<SocketAddr, Rejection>, expected: &str, case: &str) -> Rejection {
    let error = err(result);
    assert_eq!(error.reason, expected, "{case}: {error:?}");
    error
}

fn no_dns(policy: &mut Policy, request: Request<'_>) -> Result<SocketAddr, Rejection> {
    policy.decide(request, &[], |name| {
        panic!("unexpected DNS lookup for {name:?}")
    })
}

/// The name itself can carry data, so a lookup is charged whatever it answers.
#[test]
fn a_refused_or_missing_answer_still_spends_the_budget() {
    // A little over half of the budget, so a second request cannot fit.
    let padding = "x".repeat(5_100_000);
    let headers = [("x-pad", padding.as_str())];
    let request = || Request {
        headers: &headers,
        ..get("pypi.org")
    };
    for (answers, reason) in [
        (Vec::new(), "not_allowed"),
        (vec![IpAddr::from([10, 0, 0, 1])], "private_address"),
    ] {
        let mut policy = policy(None, true, &[]);
        let first = policy.decide(request(), &[], |_| answers);
        rejected(first, reason, "first lookup");
        rejected(no_dns(&mut policy, request()), "request_budget", reason);
    }
}

/// The checksum database gets its own reason, so the user can be told why.
#[test]
fn go_checksum_database_routes_are_refused_by_name_under_the_default_rules() {
    for (host, path) in [
        ("proxy.golang.org", "/sumdb/sum.golang.org/supported"),
        ("proxy.golang.org", "/sumdb/sum.golang.org/latest"),
        ("proxy.golang.org", "/sumdb/sum.golang.org/tile/8/0/001"),
        (
            "proxy.golang.org",
            "/sumdb/sum.golang.org/lookup/github.com/org/mod@v1.2.3",
        ),
        ("sum.golang.org", "/latest"),
        ("sum.golang.org", "/tile/8/0/001"),
    ] {
        let request = Request {
            path_and_query: path,
            ..get(host)
        };
        let mut default = policy(None, true, &[]);
        rejected(no_dns(&mut default, request), "go_checksum_db", path);
    }
    let request = Request {
        path_and_query: "/latest",
        ..get("sum.golang.org")
    };
    let mut explicit = policy(None, true, &[("sum.golang.org", false)]);
    assert!(decide(&mut explicit, request).is_ok());
}

#[test]
fn omitted_mode_uses_the_exact_read_only_default_catalog() {
    let mut policy = policy(None, true, &[]);
    for host in include!("fixtures/microvm_egress/default_hosts.rs") {
        let path = match host {
            "proxy.golang.org" => "/github.com/org/mod/@v/v1.2.3.info",
            "sum.golang.org" => "/lookup/github.com/org/mod@v1.2.3",
            _ => "/",
        };
        assert_eq!(
            ok(decide(
                &mut policy,
                Request {
                    path_and_query: path,
                    ..get(host)
                }
            )),
            SocketAddr::new(PUBLIC, 443),
            "{host}"
        );
        rejected(
            decide(
                &mut policy,
                Request {
                    method: "PUT",
                    path_and_query: path,
                    ..get(host)
                },
            ),
            "write_not_allowed",
            host,
        );
    }
    for host in [
        "api.github.com",
        "gist.github.com",
        "sub.registry.npmjs.org",
        "registry.npmjs.org.example",
        "outside.example",
    ] {
        rejected(no_dns(&mut policy, get(host)), "not_allowed", host);
    }
}

#[test]
fn limited_combines_defaults_and_user_rules_unless_defaults_are_disabled() {
    let allow = [("downloads.example", false)];
    let mut combined = policy(Some(Mode::Limited), true, &allow);
    for host in ["downloads.example", "github.com"] {
        assert!(decide(&mut combined, get(host)).is_ok(), "{host}");
    }

    let mut explicit_only = policy(Some(Mode::Limited), false, &allow);
    assert!(decide(&mut explicit_only, get("downloads.example")).is_ok());
    rejected(
        no_dns(&mut explicit_only, get("github.com")),
        "not_allowed",
        "disabled default",
    );
}

#[test]
fn none_stops_even_allowed_names_before_dns() {
    let mut policy = policy(Some(Mode::None), true, &[("downloads.example", true)]);
    for host in ["github.com", "downloads.example", "outside.example"] {
        rejected(no_dns(&mut policy, get(host)), "not_allowed", host);
    }
}

#[test]
fn running_policy_does_not_change_with_its_launch_settings() {
    let mut source = settings(Some(Mode::Limited), false, &[("startup.example", false)]);
    let mut running = ok(Policy::from_user_settings(&source));
    source.mode = Some(Mode::Full);
    source.default_domains = true;
    source.allow = settings(None, false, &[("after-start.example", true)]).allow;

    assert!(decide(&mut running, get("startup.example")).is_ok());
    for host in ["after-start.example", "github.com"] {
        rejected(no_dns(&mut running, get(host)), "not_allowed", host);
    }
    let mut restarted = ok(Policy::from_user_settings(&source));
    assert!(decide(&mut restarted, get("after-start.example")).is_ok());
}

#[test]
fn a_guest_host_header_cannot_authorize_an_unlisted_request_target() {
    let mut policy = policy(Some(Mode::Limited), true, &[]);
    let request = Request {
        headers: &[("host", "github.com")],
        ..get("outside.example")
    };
    assert!(no_dns(&mut policy, request).is_err());
}

#[test]
fn name_matching_and_resolution_use_canonical_dns_names() {
    let mut policy = policy(Some(Mode::Limited), true, &[("BÜCHER.Example.", false)]);
    for (name, canonical) in [
        ("GITHub.COM.", "github.com"),
        ("bücher.example", "xn--bcher-kva.example"),
        ("XN--BCHER-KVA.EXAMPLE.", "xn--bcher-kva.example"),
    ] {
        let mut looked_up = Vec::new();
        let target = policy.decide(get(name), &[], |host| {
            looked_up.push(host.to_owned());
            vec![PUBLIC]
        });
        assert_eq!(ok(target), SocketAddr::new(PUBLIC, 443), "{name}");
        assert_eq!(looked_up, [canonical], "{name}");
    }
}

#[test]
fn wildcard_requires_a_subdomain_of_the_named_suffix() {
    let mut policy = policy(
        Some(Mode::Limited),
        false,
        &[("*.Packages.Example.", false)],
    );
    assert!(decide(&mut policy, get("CDN.PACKAGES.EXAMPLE.")).is_ok());
    for host in [
        "packages.example",
        "notpackages.example",
        "cdn.packages.example.invalid",
    ] {
        rejected(no_dns(&mut policy, get(host)), "not_allowed", host);
    }
}

#[test]
fn invalid_wildcard_rules_are_rejected_at_launch() {
    for pattern in ["*", "*.com", "packages.*.example", "pack*ages.example"] {
        let config = settings(Some(Mode::Limited), false, &[(pattern, false)]);
        assert!(
            Policy::from_user_settings(&config).is_err(),
            "accepted rule {pattern}"
        );
    }
}

#[test]
fn full_does_not_look_up_ip_literals_even_in_alternative_notation() {
    let mut policy = policy(Some(Mode::Full), true, &[]);
    for host in [
        "93.184.216.34",
        "1572395042",
        "0177.0.0.1",
        "0x7f000001",
        "127.1",
        "[2606:4700:4700::1111]",
        "2606:4700:4700::1111",
        "[::ffff:93.184.216.34]",
        "::ffff:93.184.216.34",
    ] {
        assert!(
            no_dns(&mut policy, get(host)).is_err(),
            "accepted literal {host}"
        );
    }
}

#[test]
fn full_allows_public_http_and_https_but_denies_other_ports() {
    let mut policy = policy(Some(Mode::Full), false, &[]);
    for (scheme, port) in [("http", 80), ("https", 443)] {
        let request = Request {
            scheme,
            port,
            ..get("outside.example")
        };
        assert_eq!(
            ok(decide(&mut policy, request)),
            SocketAddr::new(PUBLIC, port)
        );
    }
    for port in [0, 22, 8080, 8443, 65535] {
        let request = Request {
            port,
            ..get("outside.example")
        };
        rejected(no_dns(&mut policy, request), "port", &port.to_string());
    }
}

#[test]
fn one_private_or_reserved_answer_denies_the_entire_resolution() {
    let mut policy = policy(Some(Mode::Full), false, &[]);
    for bad in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.1",
        "192.168.0.1",
        "169.254.169.254",
        "168.63.129.16",
        "100.64.0.1",
        "224.0.0.1",
        "0.0.0.0",
        "192.0.2.1",
        "198.18.0.1",
        "240.0.0.1",
        "::",
        "::1",
        "fc00::1",
        "fd12:3456::1",
        "fe80::1",
        "ff02::1",
        "2001:db8::1",
        "::ffff:127.0.0.1",
        "64:ff9b::a00:1",
        "2002:0a00:0001::1",
    ] {
        let ip = ok(bad.parse());
        for answers in [vec![ip], vec![PUBLIC, ip], vec![ip, PUBLIC]] {
            let result = policy.decide(get("outside.example"), &[], |_| answers);
            rejected(result, "private_address", bad);
        }
    }
}

#[test]
fn network_specific_translation_validates_every_answer_and_matching_prefix() {
    let mut config = settings(Some(Mode::Full), false, &[]);
    config.translation = TranslationSettings::CompleteInventory(vec![
        "2606:4700:100::/96".into(),
        "2606:4700:200::/56".into(),
        "2606:4700:200::/96".into(),
    ]);
    let mut policy = ok(Policy::from_user_settings(&config));
    config.translation = TranslationSettings::NoNetworkSpecific;
    assert!(Policy::from_user_settings(&config).is_ok());
    let host_networks = [(ok("93.184.216.1".parse()), 24)];
    for address in ["2606:4700:100::8.8.4.4", "2606:4700:200:8:8:404::"] {
        let address = ok(address.parse());
        assert_eq!(
            ok(policy.decide(get("upstream.example"), &host_networks, |_| vec![address])),
            SocketAddr::new(address, 443)
        );
    }
    for address in [
        "2606:4700:100::10.1.2.3",      // /96 private
        "2606:4700:200:a:1:203::",      // /56 private
        "2606:4700:100::93.184.216.34", // /96 on a host subnet
        "2606:4700:200:5d:b8:d822::",   // /56 on a host subnet
        "2606:4700:200:8:108:404::",    // nonzero u octet
        "2606:4700:200:8:8:404::1",     // nonzero reserved suffix
        "2606:4700:200::8.8.4.4",       // public under /96, malformed under /56
    ] {
        let ip = ok(address.parse());
        let other = ok("2606:4700:4700::1111".parse());
        for answers in [vec![ip], vec![ip, other], vec![other, ip]] {
            rejected(
                policy.decide(get("upstream.example"), &host_networks, |_| answers),
                "private_address",
                address,
            );
        }
    }
}

#[test]
fn unknown_translation_denies_ipv6_but_not_plain_public_ipv4() {
    let mut config = settings(Some(Mode::Full), false, &[]);
    config.translation = TranslationSettings::Unknown;
    let mut policy = ok(Policy::from_user_settings(&config));
    for address in ["2606:4700:4700::1111", "64:ff9b::8.8.4.4", "::ffff:8.8.4.4"] {
        rejected(
            policy.decide(get("upstream.example"), &[], |_| {
                vec![PUBLIC, ok(address.parse())]
            }),
            "private_address",
            address,
        );
    }
    assert_eq!(
        ok(decide(&mut policy, get("upstream.example"))),
        SocketAddr::new(PUBLIC, 443)
    );
}

#[test]
fn invalid_translation_inventories_fail_at_startup() {
    let mut config = settings(Some(Mode::Full), false, &[]);
    for prefixes in [
        vec![],
        vec!["2001:4860::/65"],
        vec!["2001:4860::1/64"],
        vec!["2001:4860::100:0:0:0/96"],
        vec!["192.0.2.0/32"],
        vec!["bad-prefix"],
    ] {
        config.translation = TranslationSettings::CompleteInventory(
            prefixes.into_iter().map(str::to_owned).collect(),
        );
        assert!(
            matches!(Policy::from_user_settings(&config), Err(error) if error.reason == "invalid_translation_policy")
        );
    }
}

#[test]
fn reserved_and_unallocated_ipv6_deny_the_whole_resolution() {
    let mut policy = policy(Some(Mode::Full), false, &[]);
    let public = ok("2606:4700:4700::1111".parse());
    for address in ["2d00::1", "3000::1", "2001:1000::1", "2612::1"] {
        let ip = ok(address.parse());
        for answers in [vec![ip], vec![public, ip], vec![ip, public]] {
            rejected(
                policy.decide(get("upstream.example"), &[], |_| answers),
                "private_address",
                address,
            );
        }
    }
    assert_eq!(
        ok(policy.decide(get("upstream.example"), &[], |_| vec![public, PUBLIC])),
        SocketAddr::new(public, 443)
    );
}

#[test]
fn public_addresses_on_a_host_interface_subnet_are_denied() {
    let mut policy = policy(Some(Mode::Full), false, &[]);
    for (interface, bits, same_subnet, different_subnet) in [
        ("93.184.215.137", 25, "93.184.215.240", "93.184.215.126"),
        (
            "2606:4700:4700:1::1234",
            64,
            "2606:4700:4700:1::ffff",
            "2606:4700:4700:2::1",
        ),
    ] {
        let networks = [(ok(interface.parse()), bits)];
        let result = policy.decide(get("outside.example"), &networks, |_| {
            vec![ok(same_subnet.parse())]
        });
        rejected(result, "private_address", same_subnet);
        let result = policy.decide(get("outside.example"), &networks, |_| {
            vec![ok(different_subnet.parse())]
        });
        assert_eq!(
            ok(result),
            SocketAddr::new(ok(different_subnet.parse()), 443)
        );
    }
}

#[test]
fn decision_returns_a_checked_socket_address_without_resolving_twice() {
    let mut policy = policy(Some(Mode::Limited), true, &[]);
    for public in [PUBLIC, ok("2606:4700:4700::1111".parse())] {
        let mut resolved = false;
        let result = policy.decide(get("github.com"), &[], |name| {
            assert_eq!(name, "github.com");
            assert!(!resolved, "destination was re-resolved after validation");
            resolved = true;
            vec![public]
        });
        assert_eq!(ok(result), SocketAddr::new(public, 443));
    }
}

#[test]
fn empty_dns_answer_cannot_produce_a_connection_target() {
    let mut policy = policy(Some(Mode::Limited), true, &[]);
    assert!(policy.decide(get("github.com"), &[], |_| vec![]).is_err());
}

#[test]
fn read_only_rules_allow_get_and_head_but_not_general_writes() {
    let mut policy = policy(Some(Mode::Limited), false, &[("downloads.example", false)]);
    for method in ["GET", "HEAD"] {
        assert!(
            decide(
                &mut policy,
                Request {
                    method,
                    ..get("downloads.example")
                }
            )
            .is_ok()
        );
    }
    for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
        rejected(
            decide(
                &mut policy,
                Request {
                    method,
                    ..get("downloads.example")
                },
            ),
            "write_not_allowed",
            method,
        );
    }
}

#[test]
fn git_read_post_exception_requires_all_three_conditions() {
    let mut policy = policy(Some(Mode::Limited), true, &[("mirror.example", false)]);
    for (host, path, mime, allowed) in [
        (
            "GITHUB.COM.",
            "/org/repo.git/git-upload-pack",
            "application/x-git-upload-pack-request",
            true,
        ),
        (
            "mirror.example",
            "/org/repo.git/git-upload-pack",
            "application/x-git-upload-pack-request",
            false,
        ),
        (
            "github.com",
            "/org/repo.git/git-receive-pack",
            "application/x-git-upload-pack-request",
            false,
        ),
        (
            "github.com",
            "/org/repo.git/git-upload-pack/extra",
            "application/x-git-upload-pack-request",
            false,
        ),
        (
            "github.com",
            "/other?target=/git-upload-pack",
            "application/x-git-upload-pack-request",
            false,
        ),
        (
            "github.com",
            "/org/repo.git/git-upload-pack",
            "application/octet-stream",
            false,
        ),
    ] {
        let headers = [("content-type", mime)];
        let request = Request {
            method: "POST",
            path_and_query: path,
            headers: &headers,
            body: b"pack",
            ..get(host)
        };
        let result = decide(&mut policy, request);
        if allowed {
            assert_eq!(ok(result), SocketAddr::new(PUBLIC, 443));
        } else {
            rejected(result, "write_not_allowed", &format!("{host}{path} {mime}"));
        }
    }
}

#[test]
fn writable_and_full_rules_can_forward_writes() {
    for (mut policy, host) in [
        (
            policy(Some(Mode::Limited), false, &[("upload.example", true)]),
            "upload.example",
        ),
        (policy(Some(Mode::Full), false, &[]), "outside.example"),
    ] {
        for method in ["POST", "PUT", "PATCH", "DELETE"] {
            let request = Request {
                method,
                body: b"payload",
                ..get(host)
            };
            assert_eq!(
                ok(decide(&mut policy, request)),
                SocketAddr::new(PUBLIC, 443),
                "{host} {method}"
            );
        }
    }
}

#[test]
fn get_and_head_bodies_are_denied_even_with_write_permission() {
    for (mode, write) in [
        (Mode::None, true),
        (Mode::Limited, false),
        (Mode::Limited, true),
        (Mode::Full, true),
    ] {
        let mut policy = policy(Some(mode), false, &[("upload.example", write)]);
        for method in ["GET", "HEAD"] {
            let request = Request {
                method,
                body: b"payload",
                ..get("upload.example")
            };
            assert!(
                decide(&mut policy, request).is_err(),
                "forwarded {method} with a body"
            );
        }
    }
}

fn go_request(host: &str, module: &str) -> String {
    match host {
        "proxy.golang.org" => format!("/{module}/@v/v1.2.3.info"),
        "sum.golang.org" => format!("/lookup/{module}@v1.2.3"),
        _ => unreachable!(),
    }
}

#[test]
fn go_defaults_check_the_decoded_normalized_module_prefix() {
    let mut policy = policy(Some(Mode::Limited), true, &[]);
    for host in ["proxy.golang.org", "sum.golang.org"] {
        for module in [
            "github.com/org/mod",
            "golang.org/x/mod",
            "google.golang.org/grpc",
            "gopkg.in/yaml.v3",
            "go.uber.org/zap",
            "k8s.io/api",
            "sigs.k8s.io/yaml",
            "discard/../%67ithub.com/org/mod",
        ] {
            let path = go_request(host, module);
            let request = Request {
                path_and_query: &path,
                ..get(host)
            };
            assert!(decide(&mut policy, request).is_ok(), "{host}{path}");
        }
        for module in [
            "outside.example/mod",
            "github.com.outside.example/mod",
            "outside.example/github.com/mod",
            "github.com/../outside.example/mod",
            "github.com/%2e%2e/outside.example/mod",
            "github.com%2F%2e%2e%2Foutside.example/mod",
        ] {
            let path = go_request(host, module);
            let request = Request {
                path_and_query: &path,
                ..get(host)
            };
            rejected(
                decide(&mut policy, request),
                "relay_path",
                &format!("{host}{path}"),
            );
        }
    }
}

#[test]
fn explicitly_allowed_go_hosts_lose_only_the_module_restriction() {
    for host in ["proxy.golang.org", "sum.golang.org"] {
        let mut policy = policy(Some(Mode::Limited), true, &[(host, false)]);
        let path = go_request(host, "outside.example/mod");
        assert!(
            decide(
                &mut policy,
                Request {
                    path_and_query: &path,
                    ..get(host)
                }
            )
            .is_ok()
        );
        rejected(
            decide(
                &mut policy,
                Request {
                    method: "POST",
                    path_and_query: &path,
                    ..get(host)
                },
            ),
            "write_not_allowed",
            host,
        );
        rejected(
            no_dns(
                &mut policy,
                Request {
                    port: 8443,
                    ..get(host)
                },
            ),
            "port",
            host,
        );
        let result = policy.decide(
            Request {
                path_and_query: &path,
                ..get(host)
            },
            &[],
            |_| vec![ok("169.254.169.254".parse())],
        );
        rejected(result, "private_address", host);
    }
}

#[test]
fn budget_sums_url_headers_and_body_across_requests_and_hosts() {
    let path = format!("/{}", "p".repeat(20_000));
    let header = "h".repeat(20_000);
    let headers = [("x-fixture", header.as_str())];
    let body = vec![b'b'; 20_000];
    let mut task = policy(Some(Mode::Full), false, &[]);
    let send = |policy: &mut Policy, hostname| {
        let request = Request {
            method: "POST",
            path_and_query: &path,
            headers: &headers,
            body: &body,
            ..get(hostname)
        };
        decide(policy, request)
    };
    // 160 requests total ~9.6 MB, and 176 total ~10.56 MB. If any one
    // component is unmetered, the latter still totals only ~7.04 MB.
    let mut denied = false;
    for i in 0..176 {
        let host = if i % 2 == 0 {
            "first.example"
        } else {
            "other.example"
        };
        let result = send(&mut task, host);
        if i < 160 {
            assert!(result.is_ok(), "budget exhausted early at request {i}");
        } else if let Err(error) = result {
            assert_eq!(error.reason, "request_budget");
            denied = true;
            break;
        }
    }
    assert!(denied, "forwarded over the default task budget");
    let mut other_task = policy(Some(Mode::Full), false, &[]);
    assert!(
        send(&mut other_task, "first.example").is_ok(),
        "new task inherited the exhausted budget"
    );
}

#[test]
fn budget_counts_long_extension_methods() {
    let method = "M".repeat(60_000);
    for (mut policy, host) in [
        (
            policy(Some(Mode::Limited), false, &[("upload.example", true)]),
            "upload.example",
        ),
        (policy(Some(Mode::Full), false, &[]), "outside.example"),
    ] {
        let request = Request {
            method: &method,
            ..get(host)
        };
        // The methods of 166 requests are 9.96 MB, and one more is over 10 MB.
        for i in 0..166 {
            assert!(decide(&mut policy, request).is_ok(), "{host} {i}");
        }
        rejected(decide(&mut policy, request), "request_budget", host);
    }
}

#[test]
fn rejection_does_not_report_invalid_or_overlong_raw_hostnames() {
    let mut policy = policy(Some(Mode::Full), false, &[]);
    let long_label = format!("{}.example", "a".repeat(64));
    let label = "a".repeat(63);
    let long_name = [label.as_str(); 4].join(".") + ".example";
    for raw in [
        "bad\nFORGED.example",
        "name.example:443",
        "bad/host",
        &long_label,
        &long_name,
    ] {
        let error = err(no_dns(&mut policy, get(raw)));
        if let Some(name) = &error.hostname {
            assert_ne!(name, raw);
            assert!(name.len() <= 253, "overlong diagnostic hostname: {name:?}");
            assert!(
                name.split('.')
                    .all(|label| !label.is_empty() && label.len() <= 63)
            );
            assert!(
                name.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
            );
        }
    }
}
