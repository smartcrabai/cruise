//! Admission policy for one experimental guest. This module performs no I/O.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
#[cfg(unix)]
use std::sync::{Mutex, MutexGuard, PoisonError};
use url::{Host, Position, Url};

pub(super) const REQUEST_BUDGET: usize = 10_000_000;
/// The refusal of a Go checksum database route under the default rules.
pub(super) const GO_CHECKSUM_DB: &str = "go_checksum_db";
/// The built-in read-only destinations (DESIGN §3.4), shown by `cruise microvm network`.
pub const DEFAULT_HOSTS: &[&str] = &[
    "github.com",
    "codeload.github.com",
    "raw.githubusercontent.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "registry.npmjs.org",
    "registry.yarnpkg.com",
    "repo.yarnpkg.com",
    "jsr.io",
    "npm.jsr.io",
    "nodejs.org",
    "pypi.org",
    "files.pythonhosted.org",
    "index.crates.io",
    "static.crates.io",
    "crates.io",
    "static.rust-lang.org",
    "proxy.golang.org",
    "sum.golang.org",
    "repo.maven.apache.org",
    "repo1.maven.org",
    "plugins.gradle.org",
    "plugins-artifacts.gradle.org",
    "services.gradle.org",
    "rubygems.org",
    "index.rubygems.org",
    "api.nuget.org",
    "repo.packagist.org",
    "cdn.amazonlinux.com",
    "deb.debian.org",
    "security.debian.org",
    "archive.ubuntu.com",
    "security.ubuntu.com",
    "ports.ubuntu.com",
    "dl-cdn.alpinelinux.org",
    "registry-1.docker.io",
    "auth.docker.io",
    "production.cloudflare.docker.com",
    "ghcr.io",
    "pkg-containers.githubusercontent.com",
    "public.ecr.aws",
];

#[cfg(test)]
#[test]
fn default_hosts_match_the_required_catalog() {
    let mut required = include!("../../tests/fixtures/microvm_egress/default_hosts.rs");
    let mut actual = DEFAULT_HOSTS.to_vec();
    actual.sort_unstable();
    required.sort_unstable();
    assert_eq!(actual.as_slice(), required.as_slice());
}

// ALLOCATED rows of the IANA IPv6 Global Unicast Address Space registry,
// last updated 2025-10-10: https://www.iana.org/assignments/ipv6-unicast-address-assignments
// All listed prefixes fit in the first 32 bits. Special-purpose rules still apply.
const ALLOCATED_V6: &[(u32, u8)] = &[
    (0x2001_0000, 23),
    (0x2001_0200, 23),
    (0x2001_0400, 23),
    (0x2001_0600, 23),
    (0x2001_0800, 22),
    (0x2001_0c00, 23),
    (0x2001_0e00, 23),
    (0x2001_1200, 23),
    (0x2001_1400, 22),
    (0x2001_1800, 23),
    (0x2001_1a00, 23),
    (0x2001_1c00, 22),
    (0x2001_2000, 19),
    (0x2001_4000, 23),
    (0x2001_4200, 23),
    (0x2001_4400, 23),
    (0x2001_4600, 23),
    (0x2001_4800, 23),
    (0x2001_4a00, 23),
    (0x2001_4c00, 23),
    (0x2001_5000, 20),
    (0x2001_8000, 19),
    (0x2001_a000, 20),
    (0x2001_b000, 20),
    (0x2002_0000, 16),
    (0x2003_0000, 18),
    (0x2400_0000, 12),
    (0x2410_0000, 12),
    (0x2600_0000, 12),
    (0x2610_0000, 23),
    (0x2620_0000, 23),
    (0x2630_0000, 12),
    (0x2800_0000, 12),
    (0x2a00_0000, 12),
    (0x2a10_0000, 12),
    (0x2c00_0000, 12),
];

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    None,
    Limited,
    Full,
}

pub struct AllowRule {
    pub hostname: String,
    pub write: bool,
}

/// Configuration from the trusted caller, not deserializable from guest requests.
pub struct UserSettings {
    pub mode: Option<Mode>,
    pub default_domains: bool,
    pub allow: Vec<AllowRule>,
    pub translation: TranslationSettings,
}

pub enum TranslationSettings {
    Unknown,
    NoNetworkSpecific,
    CompleteInventory(Vec<String>),
}

struct TranslationPrefix {
    network: Ipv6Addr,
    bits: u8,
}

impl TranslationPrefix {
    fn parse(value: &str) -> Option<Self> {
        let (network, bits) = value.split_once('/')?;
        let network: Ipv6Addr = network.parse().ok()?;
        let bits: u8 = bits.parse().ok()?;
        (matches!(bits, 32 | 40 | 48 | 56 | 64 | 96)
            && u128::from(network).trailing_zeros() >= 128 - u32::from(bits)
            && network.octets()[8] == 0)
            .then_some(Self { network, bits })
    }

    fn matches(&self, ip: Ipv6Addr) -> bool {
        (u128::from(ip) ^ u128::from(self.network)).leading_zeros() >= u32::from(self.bits)
    }

    fn decode(&self, ip: Ipv6Addr) -> Option<Ipv4Addr> {
        // RFC 6052 §2.2: the IPv4 octets straddle the reserved zero octet
        // for shorter prefixes. Do not admit noncanonical reserved suffixes.
        let octets = ip.octets();
        if self.bits == 96 {
            return Some(Ipv4Addr::new(
                octets[12], octets[13], octets[14], octets[15],
            ));
        }
        let start = usize::from(self.bits / 8);
        let before_u = 8 - start;
        let end = 9 + (4 - before_u);
        if octets[8] != 0 || octets[end..].iter().any(|&byte| byte != 0) {
            return None;
        }
        let mut ipv4 = [0; 4];
        ipv4[..before_u].copy_from_slice(&octets[start..8]);
        ipv4[before_u..].copy_from_slice(&octets[9..end]);
        Some(ipv4.into())
    }
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub scheme: &'a str,
    pub method: &'a str,
    pub hostname: &'a str,
    pub port: u16,
    pub path_and_query: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub body: &'a [u8],
}

#[derive(Debug, serde::Serialize)]
pub struct Rejection {
    pub reason: &'static str,
    pub hostname: Option<String>,
}

/// The URL supplies the original origin identity for HTTP and TLS; the socket
/// is the only network address that may be used for this request.
pub(super) struct Target {
    #[cfg(unix)]
    pub(super) url: Url,
    pub(super) socket: SocketAddr,
}

/// A name and port the launch policy lets the guest reach for some request.
pub(super) struct Destination {
    pub(super) name: String,
    explicitly_named: bool,
    writable: bool,
    from_default: bool,
}

/// A request that passed every check that comes before DNS.
pub(super) struct Checked {
    pub(super) name: String,
    #[cfg(unix)]
    url: Url,
    port: u16,
}

struct Grant {
    name: String,
    subdomains: bool,
    write: bool,
}

pub struct Policy {
    mode: Mode,
    default_domains: bool,
    grants: Vec<Grant>,
    // None is unknown; an empty inventory is an explicit host attestation.
    translation: Option<Vec<TranslationPrefix>>,
    remaining: usize,
}

impl Policy {
    /// Freeze the trusted user's settings for one task.
    ///
    /// # Errors
    /// Rejects invalid hostnames, wildcard rules, and translation inventories.
    pub fn from_user_settings(settings: &UserSettings) -> Result<Self, Rejection> {
        let grants = settings
            .allow
            .iter()
            .map(|rule| {
                let suffix = rule.hostname.strip_prefix("*.");
                let name = normalize_name(suffix.unwrap_or(&rule.hostname))?;
                if suffix.is_some() && !name.contains('.') {
                    return Err(reject("not_allowed", None));
                }
                Ok(Grant {
                    name,
                    subdomains: suffix.is_some(),
                    write: rule.write,
                })
            })
            .collect::<Result<_, _>>()?;
        let translation = match &settings.translation {
            TranslationSettings::Unknown => None,
            TranslationSettings::NoNetworkSpecific => Some(Vec::new()),
            TranslationSettings::CompleteInventory(prefixes) => {
                if prefixes.is_empty() {
                    return Err(reject("invalid_translation_policy", None));
                }
                Some(
                    prefixes
                        .iter()
                        .map(|prefix| {
                            TranslationPrefix::parse(prefix)
                                .ok_or_else(|| reject("invalid_translation_policy", None))
                        })
                        .collect::<Result<_, _>>()?,
                )
            }
        };
        Ok(Self {
            mode: settings.mode.unwrap_or(Mode::Limited),
            default_domains: settings.default_domains,
            grants,
            translation,
            remaining: REQUEST_BUDGET,
        })
    }

    /// Override the per-task request budget with the operator's `max_request_mb`.
    #[must_use]
    pub fn with_request_budget_mb(mut self, mb: u64) -> Self {
        self.remaining = usize::try_from(mb.saturating_mul(1_000_000)).unwrap_or(usize::MAX);
        self
    }

    /// Return a checked socket address. A request that reaches DNS is charged to
    /// this task, whatever the answer is.
    ///
    /// # Errors
    /// Rejects requests outside the launch policy, protocol limits, or remaining budget,
    /// and resolutions that are empty or contain any non-public address. One answer
    /// on any supplied host-interface subnet rejects the whole resolution, even if
    /// otherwise public, including when an IPv6 answer embeds such an IPv4 address.
    /// An unknown translation policy rejects the whole resolution if it contains
    /// any IPv6 answer, even an otherwise public address.
    pub fn decide(
        &mut self,
        request: Request<'_>,
        host_networks: &[(IpAddr, u8)],
        resolve: impl FnOnce(&str) -> Vec<IpAddr>,
    ) -> Result<SocketAddr, Rejection> {
        let checked = self.check(request)?;
        let answers = resolve(&checked.name);
        self.admit(checked, host_networks, &answers)
            .map(|target| target.socket)
    }

    /// Decide whether a name may be reached at all.
    pub(super) fn destination(
        &self,
        scheme: &str,
        hostname: &str,
        port: u16,
    ) -> Result<Destination, Rejection> {
        let name = normalize_name(hostname)?;
        let deny = |reason| reject(reason, Some(&name));
        if matches!(self.mode, Mode::None) {
            return Err(deny("not_allowed"));
        }
        if !matches!(port, 80 | 443) {
            return Err(deny("port"));
        }
        if !matches!(scheme, "http" | "https") {
            return Err(deny("relay_path"));
        }

        let mut explicit = false;
        let mut explicitly_named = false;
        let mut writable = false;
        for grant in &self.grants {
            let matched = if grant.subdomains {
                name.strip_suffix(&grant.name)
                    .is_some_and(|prefix| prefix.ends_with('.'))
            } else {
                name == grant.name
            };
            explicit |= matched;
            explicitly_named |= matched && !grant.subdomains;
            writable |= matched && grant.write;
        }
        let from_default = self.default_domains && DEFAULT_HOSTS.contains(&name.as_str());
        if !(self.full() || explicit || from_default) {
            return Err(deny("not_allowed"));
        }
        Ok(Destination {
            name,
            explicitly_named,
            writable,
            from_default,
        })
    }

    /// Everything about a request that can be decided without its addresses, and
    /// its charge. The charge precedes DNS: the name itself can carry data, so a
    /// lookup that fails or returns a refused address costs as much as one that
    /// succeeds.
    pub(super) fn check(&mut self, request: Request<'_>) -> Result<Checked, Rejection> {
        let Destination {
            name,
            explicitly_named,
            writable,
            from_default,
        } = self.destination(request.scheme, request.hostname, request.port)?;
        let deny = |reason| reject(reason, Some(&name));
        let full = self.full();

        let read = matches!(request.method, "GET" | "HEAD");
        if !request.body.is_empty()
            && (request.method.eq_ignore_ascii_case("GET")
                || request.method.eq_ignore_ascii_case("HEAD"))
        {
            return Err(deny("write_not_allowed"));
        }
        let (path, query) = request
            .path_and_query
            .split_once('?')
            .map_or((request.path_and_query, None), |(path, query)| {
                (path, Some(query))
            });
        if !path.starts_with('/')
            || request
                .path_and_query
                .bytes()
                .any(|b| b.is_ascii_control() || matches!(b, b'\\' | b'#'))
        {
            return Err(deny("relay_path"));
        }
        let method_and_payload = request.body.len().saturating_add(request.method.len());
        let header_and_body =
            request
                .headers
                .iter()
                .fold(method_and_payload, |sum, (key, value)| {
                    sum.saturating_add(key.len())
                        .saturating_add(value.len())
                        .saturating_add(4)
                });
        if header_and_body > self.remaining {
            return Err(deny("request_budget"));
        }

        // Normalize restricted routes and use that same path on the wire.
        let checked_path = if !full && !writable && !read {
            let git = (name == "github.com"
                && request.method == "POST"
                && git_media_type(request.headers))
            .then(|| normalized_path(path))
            .flatten()
            .filter(|path| path.ends_with("/git-upload-pack"));
            Some(git.ok_or_else(|| deny("write_not_allowed"))?)
        } else if !full
            && from_default
            && !explicitly_named
            && matches!(name.as_str(), "proxy.golang.org" | "sum.golang.org")
        {
            let go = normalized_path(path);
            if go
                .as_deref()
                .is_some_and(|path| is_go_checksum_db(&name, path))
            {
                return Err(deny(GO_CHECKSUM_DB));
            }
            let go = go.filter(|path| permits_go_module(&name, path));
            Some(go.ok_or_else(|| deny("relay_path"))?)
        } else {
            None
        };

        let url = origin_url(request, &name, path, query, checked_path.as_deref())
            .ok_or_else(|| deny("relay_path"))?;
        // The HTTP client adds Host from this exact authority, not the guest's headers.
        let host_header = "host: \r\n".len() + url[Position::BeforeHost..Position::AfterPort].len();
        let cost = header_and_body.saturating_add(url.as_str().len() + host_header);
        self.remaining = self
            .remaining
            .checked_sub(cost)
            .ok_or_else(|| deny("request_budget"))?;
        Ok(Checked {
            name,
            #[cfg(unix)]
            url,
            port: request.port,
        })
    }

    /// Check the only DNS answers this request may use.
    pub(super) fn admit(
        &self,
        checked: Checked,
        host_networks: &[(IpAddr, u8)],
        answers: &[IpAddr],
    ) -> Result<Target, Rejection> {
        let deny = |reason| reject(reason, Some(&checked.name));
        let first = *answers.first().ok_or_else(|| deny("not_allowed"))?;
        let translation = self.translation.as_deref();
        if answers
            .iter()
            .any(|&ip| !public_address(ip, host_networks, translation))
        {
            return Err(deny("private_address"));
        }
        Ok(Target {
            #[cfg(unix)]
            url: checked.url,
            socket: SocketAddr::new(first, checked.port),
        })
    }

    fn full(&self) -> bool {
        matches!(self.mode, Mode::Full)
    }

    /// Whether this guest header must not go upstream. Outside full mode this
    /// removes `Cookie`, Basic `Authorization` and the method-override headers.
    /// Other credentials, including the Bearer tokens that registries need,
    /// are not removed here for any host.
    #[cfg(unix)]
    pub(super) fn removes_header(&self, name: &str, value: &str) -> bool {
        let basic = || {
            let scheme = value.trim().split([' ', '\t']).next();
            scheme.is_some_and(|scheme| scheme.eq_ignore_ascii_case("basic"))
        };
        !self.full()
            && (name.eq_ignore_ascii_case("cookie")
                || (name.eq_ignore_ascii_case("authorization") && basic())
                // A method-override header can turn a read-only GET into a
                // write on origins that honour it.
                || name.eq_ignore_ascii_case("x-http-method-override")
                || name.eq_ignore_ascii_case("x-http-method")
                || name.eq_ignore_ascii_case("x-method-override"))
    }
}

/// One policy decides and charges everything that leaves a task's guest.
#[cfg(unix)]
pub(super) fn lock(policy: &Mutex<Policy>) -> MutexGuard<'_, Policy> {
    policy.lock().unwrap_or_else(PoisonError::into_inner)
}

fn origin_url(
    request: Request<'_>,
    name: &str,
    path: &str,
    query: Option<&str>,
    checked_path: Option<&str>,
) -> Option<Url> {
    let mut url = Url::parse(&format!("{}://{name}:{}", request.scheme, request.port)).ok()?;
    if let Some(path) = checked_path {
        url.path_segments_mut()
            .ok()?
            .clear()
            .extend(path[1..].split('/'));
    } else {
        url.set_path(path);
    }
    url.set_query(query);
    Some(url)
}

pub(super) fn reject(reason: &'static str, name: Option<&str>) -> Rejection {
    Rejection {
        reason,
        hostname: name.map(str::to_owned),
    }
}

pub(super) fn normalize_name(raw: &str) -> Result<String, Rejection> {
    if raw.parse::<IpAddr>().is_ok() {
        return Err(reject("private_address", None));
    }
    // Host::parse does IDNA and recognizes legacy IPv4 spellings. Hostnames
    // here are bare DNS names, not percent-encoded URL authority components.
    if raw
        .bytes()
        .any(|b| b.is_ascii_control() || matches!(b, b'%' | b' '))
    {
        return Err(reject("not_allowed", None));
    }
    let mut name = match Host::parse(raw) {
        Ok(Host::Domain(name)) => name,
        Ok(Host::Ipv4(_) | Host::Ipv6(_)) => return Err(reject("private_address", None)),
        Err(_) => return Err(reject("not_allowed", None)),
    };
    if name.ends_with('.') {
        name.truncate(name.len() - 1);
    }
    if name.len() > 253
        || !name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(reject("not_allowed", None));
    }
    Ok(name)
}

fn git_media_type(headers: &[(&str, &str)]) -> bool {
    let mut values = headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    values.next().is_some_and(|(_, value)| {
        value.split(';').next().is_some_and(|media| {
            media
                .trim()
                .eq_ignore_ascii_case("application/x-git-upload-pack-request")
        })
    }) && values.next().is_none()
}

fn normalized_path(path: &str) -> Option<String> {
    let hex = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    };
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        let byte = if byte == b'%' {
            hex(bytes.next()?)? * 16 + hex(bytes.next()?)?
        } else {
            byte
        };
        if byte.is_ascii_control() || matches!(byte, b'%' | b'\\' | b'?' | b'#') {
            return None;
        }
        decoded.push(byte);
    }
    let decoded = std::str::from_utf8(&decoded).ok()?;
    let mut path = String::with_capacity(decoded.len());
    for segment in decoded.split('/') {
        match segment {
            "" | "." => (),
            ".." => path.truncate(path.rfind('/').unwrap_or(0)),
            segment => {
                path.push('/');
                path.push_str(segment);
            }
        }
    }
    if path.is_empty()
        || decoded.ends_with('/')
        || decoded.ends_with("/.")
        || decoded.ends_with("/..")
    {
        path.push('/');
    }
    Some(path)
}

/// The checksum database routes that are refused by default: on the module
/// proxy everything it forwards to the database, and on the database itself the
/// routes that name no module.
fn is_go_checksum_db(name: &str, path: &str) -> bool {
    if name == "proxy.golang.org" {
        return path.starts_with("/sumdb/sum.golang.org/");
    }
    matches!(path, "/supported" | "/latest") || path.starts_with("/tile/")
}

fn permits_go_module(name: &str, path: &str) -> bool {
    let module = if name == "proxy.golang.org" {
        path.strip_prefix('/').and_then(|path| {
            path.strip_suffix("/@latest").or_else(|| {
                let (module, action) = path.rsplit_once("/@v/")?;
                (!action.is_empty() && !action.contains('/')).then_some(module)
            })
        })
    } else {
        path.strip_prefix("/lookup/").and_then(|path| {
            let (module, version) = path.rsplit_once('@')?;
            (!version.is_empty() && !version.contains('/')).then_some(module)
        })
    };
    module.is_some_and(|module| {
        let Some((domain, tail)) = module.split_once('/') else {
            return false;
        };
        matches!(
            domain,
            "github.com"
                | "golang.org"
                | "google.golang.org"
                | "gopkg.in"
                | "go.uber.org"
                | "k8s.io"
                | "sigs.k8s.io"
        ) && !tail.is_empty()
            && tail
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-~!".contains(&byte))
    })
}

fn public_address(
    ip: IpAddr,
    host_networks: &[(IpAddr, u8)],
    translation: Option<&[TranslationPrefix]>,
) -> bool {
    if on_host_network(ip, host_networks) {
        return false;
    }
    match ip {
        IpAddr::V4(ip) => public_v4(ip),
        IpAddr::V6(ip) => {
            let Some(prefixes) = translation else {
                return false;
            };
            let permits_v4 = |v4| public_v4(v4) && !on_host_network(v4.into(), host_networks);
            if prefixes
                .iter()
                .filter(|prefix| prefix.matches(ip))
                .any(|prefix| !prefix.decode(ip).is_some_and(permits_v4))
            {
                return false;
            }
            if let Some(v4) = embedded_v4(ip) {
                return permits_v4(v4);
            }
            // Global unicast only, excluding protocol assignments and documentation.
            let [first, second, ..] = ip.segments();
            let high = (u32::from(first) << 16) | u32::from(second);
            ALLOCATED_V6
                .iter()
                .any(|&(prefix, bits)| (high ^ prefix).leading_zeros() >= u32::from(bits))
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let [first, second, third, fourth, fifth, sixth, seventh, eighth] = ip.segments();
    let words = if first == 0x2002 {
        // 6to4
        [second, third]
    } else if [first, second, third, fourth, fifth, sixth] == [0x64, 0xff9b, 0, 0, 0, 0] {
        [seventh, eighth] // Well-known NAT64 prefix; local-use NAT64 is denied above.
    } else {
        return ip.to_ipv4_mapped();
    };
    let [a, b] = words[0].to_be_bytes();
    let [c, d] = words[1].to_be_bytes();
    Some(Ipv4Addr::new(a, b, c, d))
}

fn public_v4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            // Azure's WireServer is a platform endpoint on a public-looking
            // address; it must not be reachable through the proxy.
            | [168, 63, 129, 16]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

fn on_host_network(ip: IpAddr, networks: &[(IpAddr, u8)]) -> bool {
    networks
        .iter()
        .any(|&(interface, bits)| match (ip, interface) {
            (IpAddr::V4(ip), IpAddr::V4(interface)) => {
                bits > 32
                    || ((u32::from(ip) ^ u32::from(interface)).leading_zeros() >= u32::from(bits))
            }
            (IpAddr::V6(ip), IpAddr::V6(interface)) => {
                bits > 128
                    || ((u128::from(ip) ^ u128::from(interface)).leading_zeros() >= u32::from(bits))
            }
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    #[test]
    fn normalized_path_preserves_the_checked_wire_bytes() {
        for (raw, expected) in [
            ("/", "/"),
            ("////", "/"),
            ("/one/..", "/"),
            ("/one//two", "/one/two"),
            ("/one//two//", "/one/two/"),
            ("/one/two/.", "/one/two/"),
            ("/one/two/..", "/one/"),
        ] {
            assert_eq!(
                super::normalized_path(raw).as_deref(),
                Some(expected),
                "{raw}"
            );
        }
    }
}
