//! Rust implementation of browser orchestration and identity contracts.
//!
//! Native engine implementation and browser-observed evidence are separate
//! from protocol/configuration support. See `PARITY.md` for exact coverage.
#![forbid(unsafe_code)]

#[cfg(feature = "runtime")]
pub mod artifact;
#[cfg(feature = "runtime")]
pub mod automation;
#[cfg(feature = "runtime")]
pub mod blocking;
#[cfg(feature = "runtime")]
pub mod cdp;
#[cfg(feature = "runtime")]
pub mod compat;
pub mod config;
#[cfg(feature = "runtime")]
pub mod engine;
#[cfg(feature = "runtime")]
pub mod geoip;
pub mod humanize;
#[cfg(feature = "runtime")]
pub mod input;
pub mod native_profile;
pub mod profile;
#[cfg(feature = "runtime")]
pub mod proxy;
#[cfg(feature = "runtime")]
pub mod runtime;
#[cfg(feature = "runtime")]
pub mod server;
#[cfg(feature = "runtime")]
pub mod storage;

#[cfg(feature = "runtime")]
pub(crate) fn init_tls() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}
