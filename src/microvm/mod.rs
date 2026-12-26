//! Experimental microVM host-side contracts, disabled in ordinary builds.

pub mod egress;
pub(crate) mod isolation;
#[cfg(all(test, unix))]
mod relay;
