//! One host-side relay per task. The guest gets only the request/response stream.

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

use super::egress::{
    AllowRule, Mode, Policy, REQUEST_BUDGET, Rejection, Request, Target, TranslationSettings,
    UserSettings, lock,
};
use super::proxy::{System, TrustRoots};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::{
    Method,
    dns::{Name, Resolve, Resolving},
    header::{ACCEPT, CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, BufRead, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    sync::Mutex,
    time::Duration,
};

// JSON can use six input bytes for one decoded byte, even in header values.
pub(super) const MAX_FRAME: usize = 6 * REQUEST_BUDGET + 4096;
pub(super) const MAX_RESPONSE: usize = 64 * 1024 * 1024;

#[derive(clap::Parser, Debug)]
pub struct Args {
    #[arg(long, value_enum)]
    mode: Option<Mode>,
    #[arg(long)]
    no_default_domains: bool,
    #[arg(long)]
    allow: Vec<String>,
    #[arg(long)]
    allow_write: Vec<String>,
    /// Supply every network-specific RFC 6052 prefix in use on the relay host.
    #[arg(long, conflicts_with = "no_network_specific_translation")]
    nat64_prefix: Vec<String>,
    /// Attest that no network-specific IPv6-to-IPv4 translation is in use for the relay host's traffic.
    #[arg(long)]
    no_network_specific_translation: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    scheme: String,
    method: String,
    hostname: String,
    port: u16,
    path_and_query: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default)]
    body_base64: String,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Reply {
    Rejected(Rejection),
    Response {
        status: u16,
        headers: Vec<(String, String)>,
        body_base64: String,
    },
    UpstreamUnavailable,
}

impl Reply {
    fn malformed() -> Self {
        Self::Rejected(Rejection {
            reason: "relay_path",
            hostname: None,
        })
    }
}

impl Args {
    /// Freeze the launch options as this task's policy.
    pub(super) fn policy(self) -> io::Result<Policy> {
        let allow = self
            .allow
            .into_iter()
            .map(|hostname| (hostname, false))
            .chain(
                self.allow_write
                    .into_iter()
                    .map(|hostname| (hostname, true)),
            )
            .map(|(hostname, write)| AllowRule { hostname, write })
            .collect();
        Policy::from_user_settings(&UserSettings {
            mode: self.mode,
            default_domains: !self.no_default_domains,
            allow,
            translation: if self.no_network_specific_translation {
                TranslationSettings::NoNetworkSpecific
            } else if self.nat64_prefix.is_empty() {
                TranslationSettings::Unknown
            } else {
                TranslationSettings::CompleteInventory(self.nat64_prefix)
            },
        })
        .map_err(|error| io::Error::other(format!("invalid user egress settings: {error:?}")))
    }
}

pub(super) fn run(
    policy: &Mutex<Policy>,
    mut input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut line = Vec::new();
    loop {
        line.clear();
        if (&mut input)
            .take((MAX_FRAME + 1) as u64)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        let overlong = line.len() > MAX_FRAME;
        let reply = if overlong {
            Reply::Rejected(Rejection {
                reason: "request_budget",
                hostname: None,
            })
        } else if line.last() != Some(&b'\n') {
            Reply::malformed()
        } else {
            match serde_json::from_slice::<Frame>(&line) {
                Ok(frame) => runtime.block_on(forward(policy, frame)),
                Err(_) => Reply::malformed(),
            }
        };
        serde_json::to_writer(&mut output, &reply)?;
        output.write_all(b"\n")?;
        output.flush()?;
        if overlong {
            return Err(io::Error::other("oversized guest relay frame"));
        }
    }
}

fn origin_headers(headers: Vec<(String, String)>, body_length: usize) -> Option<HeaderMap> {
    let mut result = HeaderMap::new();
    for (name, value) in headers {
        let name = HeaderName::try_from(name).ok()?;
        // Only the relay can set the authority and message framing. It does
        // not support proxy authentication, connection upgrades or trailers.
        if reserved_header(name.as_str()) {
            return None;
        }
        result
            .try_append(name, HeaderValue::try_from(value).ok()?)
            .ok()?;
    }
    result
        .entry(ACCEPT)
        .or_insert(HeaderValue::from_static("*/*"));
    result.insert(CONTENT_LENGTH, HeaderValue::from(body_length));
    Some(result)
}

pub(super) fn reserved_header(name: &str) -> bool {
    name.starts_with("proxy-")
        || matches!(
            name,
            "host"
                | "connection"
                | "keep-alive"
                | "transfer-encoding"
                | "content-length"
                | "trailer"
                | "te"
                | "upgrade"
        )
}

async fn forward(policy: &Mutex<Policy>, mut frame: Frame) -> Reply {
    let Ok(method) = Method::from_bytes(frame.method.as_bytes()) else {
        return Reply::malformed();
    };
    if method == Method::CONNECT {
        return Reply::malformed();
    }
    let Ok(body) = STANDARD.decode(frame.body_base64) else {
        return Reply::malformed();
    };
    frame
        .headers
        .retain(|(name, value)| !lock(policy).removes_header(name, value));
    let Some(headers) = origin_headers(frame.headers, body.len()) else {
        return Reply::malformed();
    };
    let Ok(fields) = headers
        .iter()
        .map(|(name, value)| value.to_str().map(|value| (name.as_str(), value)))
        .collect::<Result<Vec<_>, _>>()
    else {
        return Reply::malformed();
    };
    let request = Request {
        scheme: &frame.scheme,
        method: method.as_str(),
        hostname: &frame.hostname,
        port: frame.port,
        path_and_query: &frame.path_and_query,
        headers: &fields,
        body: &body,
    };
    let Ok(networks) = host_networks() else {
        return Reply::UpstreamUnavailable;
    };
    let checked = lock(policy).check(request);
    let target = checked.and_then(|checked| {
        let answers = lookup(&checked.name).unwrap_or_default();
        lock(policy).admit(checked, &networks, &answers)
    });
    let target = match target {
        Ok(target) => target,
        Err(rejection) => return Reply::Rejected(rejection),
    };
    send_checked(target, method, headers, body, &System).await
}

/// Ask the host's DNS for an absolute name. Local search suffixes are not user
/// grants.
pub(super) fn lookup(name: &str) -> io::Result<Vec<IpAddr>> {
    let answers = (format!("{name}."), 0).to_socket_addrs()?;
    Ok(answers.map(|answer| answer.ip()).collect())
}

async fn send_checked(
    target: Target,
    method: Method,
    headers: HeaderMap,
    body: Vec<u8>,
    trust_roots: &dyn TrustRoots,
) -> Reply {
    let Some(origin) = target.url.host_str() else {
        return Reply::malformed();
    };
    let builder = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .http1_only()
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .timeout(Duration::from_secs(30))
        .dns_resolver(std::sync::Arc::new(PinnedOrigin(
            origin.to_owned(),
            target.socket,
        )));
    let builder = if target.url.scheme() == "https" {
        let Some(builder) = trust_only(builder, trust_roots) else {
            return Reply::UpstreamUnavailable;
        };
        builder
    } else {
        builder
    };
    let Ok(client) = builder.build() else {
        return Reply::UpstreamUnavailable;
    };
    let Ok(mut response) = client
        .request(method, target.url)
        .headers(headers)
        .body(body)
        .send()
        .await
    else {
        return Reply::UpstreamUnavailable;
    };
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter(|(name, _)| !reserved_header(name.as_str()))
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_owned())))
        .collect();
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if body.len() + chunk.len() <= MAX_RESPONSE => {
                body.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            _ => return Reply::UpstreamUnavailable,
        }
    }
    Reply::Response {
        status,
        headers,
        body_base64: STANDARD.encode(body),
    }
}

/// The default verifier would take roots from the environment or a keychain.
/// With only these roots, rustls checks the supplied chain and the URL's
/// original hostname in-process, without fetching missing certificates.
fn trust_only(
    builder: reqwest::ClientBuilder,
    trust_roots: &dyn TrustRoots,
) -> Option<reqwest::ClientBuilder> {
    let roots = trust_roots.certificates().ok()?;
    let roots = roots
        .iter()
        .map(|der| reqwest::Certificate::from_der(der))
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some(builder.tls_backend_rustls().tls_certs_only(roots))
}

struct PinnedOrigin(String, SocketAddr);

impl Resolve for PinnedOrigin {
    fn resolve(&self, name: Name) -> Resolving {
        let result = if name.as_str() == self.0 {
            Ok(Box::new(std::iter::once(self.1)) as reqwest::dns::Addrs)
        } else {
            Err(io::Error::other("upstream name does not match checked origin").into())
        };
        Box::pin(std::future::ready(result))
    }
}

struct Interfaces(*mut libc::ifaddrs);

impl Drop for Interfaces {
    fn drop(&mut self) {
        // SAFETY: this guard exclusively owns the list from getifaddrs.
        unsafe { libc::freeifaddrs(self.0) };
    }
}

pub(super) fn host_networks() -> io::Result<Vec<(IpAddr, u8)>> {
    let mut head = std::ptr::null_mut();
    // SAFETY: getifaddrs initializes the list head on success.
    if unsafe { libc::getifaddrs(&raw mut head) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let interfaces = Interfaces(head);
    let mut networks = Vec::new();
    let mut current = interfaces.0;
    // SAFETY: nodes and their addresses are borrowed from the live list.
    while let Some(entry) = unsafe { current.as_ref() } {
        current = entry.ifa_next;
        let Some(ip) = address(entry.ifa_addr) else {
            continue;
        };
        let mask = match (ip, address(entry.ifa_netmask)) {
            (IpAddr::V4(_), Some(IpAddr::V4(mask))) => u128::from(u32::from(mask)) << 96,
            (IpAddr::V6(_), Some(IpAddr::V6(mask))) => u128::from(mask),
            _ => return Err(io::Error::other("invalid host interface netmask")),
        };
        let prefix = mask.leading_ones();
        if prefix + mask.trailing_zeros() != u128::BITS {
            return Err(io::Error::other("invalid host interface netmask"));
        }
        let prefix = u8::try_from(prefix).map_err(io::Error::other)?;
        networks.push((ip, prefix));
    }
    Ok(networks)
}

// Only called for sockaddr pointers in the currently live getifaddrs list.
fn address(raw: *const libc::sockaddr) -> Option<IpAddr> {
    // SAFETY: getifaddrs uses the concrete sockaddr layout for each family.
    unsafe {
        match i32::from(raw.as_ref()?.sa_family) {
            libc::AF_INET => Some(
                Ipv4Addr::from(u32::from_be(
                    (*raw.cast::<libc::sockaddr_in>()).sin_addr.s_addr,
                ))
                .into(),
            ),
            libc::AF_INET6 => {
                Some(Ipv6Addr::from((*raw.cast::<libc::sockaddr_in6>()).sin6_addr.s6_addr).into())
            }
            _ => None,
        }
    }
}
