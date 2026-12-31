//! Experimental microVM host-side contracts, disabled in ordinary builds.

/// The only port the guest endpoint serves. The image's hook configuration,
/// the token's `allowedPorts`, and the tunnel's port subprotocol all agree on
/// it, so it is fixed here rather than configured.
#[cfg(unix)]
pub const GUEST_PORT: u16 = 8080;

pub mod admission;
#[cfg(unix)]
mod attach;
#[cfg(unix)]
pub mod aws;
#[cfg(unix)]
pub(crate) mod bridge;
pub mod config;
#[cfg(unix)]
pub mod connect;
#[cfg(unix)]
pub mod controller;
#[cfg(unix)]
pub mod driver;
pub mod egress;
#[cfg(unix)]
pub(crate) mod guest;
#[cfg(unix)]
pub mod hardening;
#[cfg(unix)]
pub mod host_release;
#[cfg(unix)]
mod http1;
pub(crate) mod isolation;
#[cfg(unix)]
pub mod ledger;
#[cfg(unix)]
pub mod lifecycle;
#[cfg(unix)]
pub(crate) mod messages;
#[cfg(unix)]
pub mod namespace;
#[cfg(unix)]
pub mod pack;
#[cfg(unix)]
pub mod pack_cmd;
#[cfg(unix)]
pub mod proxy;
#[cfg(unix)]
pub mod reconcile;
#[cfg(unix)]
pub(crate) mod records;
#[cfg(unix)]
mod relay;
#[cfg(unix)]
pub mod run;
#[cfg(unix)]
pub mod serve;
#[cfg(unix)]
pub mod session;
#[cfg(unix)]
mod streams;
#[cfg(unix)]
mod tunnel;
