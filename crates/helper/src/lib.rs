//! `orchester helper`: the small root service that does what the
//! unprivileged daemon may not (§16). It listens on a Unix socket, answers
//! only the configured user, and offers a narrow set of high-level
//! requests, never raw access to what runs below it.

mod archive;
pub mod attach;
pub mod client;
pub mod config;
pub mod containerd;
pub mod firewall;
pub mod logs;
pub mod net;
pub mod oci;
pub mod ports;
pub mod programs;
pub mod protocol;
pub mod release;
pub mod rootfs;
pub mod seccomp;
pub mod server;
pub mod service;
pub mod session;
pub mod system;
pub mod volumes;
pub mod wireguard;

pub use client::request;
pub use config::HelperConfig;
pub use protocol::{HelperRequest, HelperResponse};
pub use server::{Handler, serve};

/// Where the helper listens in production.
pub const SOCKET: &str = "/run/orchester/helper.sock";

/// The version this helper reports.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Whether this process runs as root.
pub fn running_as_root() -> bool {
    nix::unistd::geteuid().is_root()
}
