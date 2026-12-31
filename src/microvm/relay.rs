//! Host facts and launch options that the egress relay in `proxy` is built from.

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;

use super::egress::{AllowRule, Mode, Policy, TranslationSettings, UserSettings};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs},
};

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

/// Ask the host's DNS for an absolute name. Local search suffixes are not user
/// grants.
pub(super) fn lookup(name: &str) -> io::Result<Vec<IpAddr>> {
    let answers = (format!("{name}."), 0).to_socket_addrs()?;
    Ok(answers.map(|answer| answer.ip()).collect())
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
