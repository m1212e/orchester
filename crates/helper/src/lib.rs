//! `orchester helper`: the small root service that does what the
//! unprivileged daemon may not (§16). It listens on a Unix socket, answers
//! only the configured user, and offers a narrow set of high-level
//! requests, never raw access to what runs below it.
//!
//! It runs on Linux only. Elsewhere this crate is what the CLI needs to
//! compile.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

#[cfg(target_os = "linux")]
mod archive;
#[cfg(target_os = "linux")]
pub mod attach;
pub mod client;
pub mod config;
#[cfg(target_os = "linux")]
pub mod containerd;
pub mod firewall;
pub mod logs;
pub mod net;
#[cfg(target_os = "linux")]
pub mod oci;
pub mod ports;
pub mod programs;
pub mod protocol;
pub mod release;
#[cfg(target_os = "linux")]
pub mod rootfs;
#[cfg(target_os = "linux")]
pub mod seccomp;
#[cfg(target_os = "linux")]
pub mod server;
#[cfg(target_os = "linux")]
pub mod service;
#[cfg(target_os = "linux")]
pub mod session;
#[cfg(target_os = "linux")]
pub mod system;
#[cfg(target_os = "linux")]
pub mod volumes;
pub mod wireguard;

pub use client::request;
pub use config::HelperConfig;
pub use protocol::{HelperRequest, HelperResponse};
#[cfg(target_os = "linux")]
pub use server::{Handler, serve};

/// Where the helper listens in production.
pub const SOCKET: &str = "/run/orchester/helper.sock";

/// The version this helper reports.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether this process runs as root.
pub fn running_as_root() -> bool {
    nix::unistd::geteuid().is_root()
}
