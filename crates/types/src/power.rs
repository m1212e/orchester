//! Power management (§19, D14): what a node reports about its power state,
//! and the traits the daemon suspends and wakes machines through.

use std::net::Ipv4Addr;
use std::pin::Pin;

use crate::BoxFuture;

/// Whether a node is awake or asleep, as it reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PowerState {
    Awake,
    Asleep,
}

/// A node's power report, the value of `power/<id>` in the registry (D14.2).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PowerReport {
    pub node_id: [u8; 32],
    pub state: PowerState,
    /// Since when the node is in `state`, in unix milliseconds.
    pub since_ms: u64,
    /// The MAC address of the interface carrying the default route.
    pub mac: Option<[u8; 6]>,
    /// That interface's name.
    pub interface: Option<String>,
    /// Whether Wake-on-LAN is armed on it.
    pub wol_armed: bool,
    /// The IPv4 subnets of the node's interfaces, as (network address,
    /// prefix length).
    pub subnets: Vec<(Ipv4Addr, u8)>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PowerError {
    /// No power manager to talk to (no logind over D-Bus).
    #[error("power management is not available: {0}")]
    Unavailable(String),
    /// The target cannot be woken this way (no MAC, no interface on its
    /// subnet).
    #[error("cannot wake the node: {0}")]
    CannotWake(String),
    #[error("{0}")]
    Other(String),
}

/// A held delay inhibitor: suspending waits until it is dropped.
pub struct InhibitorGuard {
    _held: Option<Box<dyn Send + Sync>>,
}

impl InhibitorGuard {
    /// A guard that releases `held` when it is dropped.
    pub fn new(held: impl Send + Sync + 'static) -> Self {
        Self {
            _held: Some(Box::new(held)),
        }
    }

    /// A guard that holds nothing.
    pub fn none() -> Self {
        Self { _held: None }
    }
}

impl std::fmt::Debug for InhibitorGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InhibitorGuard").finish_non_exhaustive()
    }
}

/// The `PrepareForSleep` signals: `true` before the machine sleeps, `false`
/// after it resumed.
pub type SleepSignals = Pin<Box<dyn futures_core::Stream<Item = bool> + Send>>;

/// Suspends this machine and tells the daemon when it sleeps (§19).
/// Object-safe: the node holds it as `Arc<dyn PowerControl>`.
pub trait PowerControl: Send + Sync + 'static {
    fn suspend(&self) -> BoxFuture<'_, Result<(), PowerError>>;
    fn hibernate(&self) -> BoxFuture<'_, Result<(), PowerError>>;
    fn can_suspend(&self) -> BoxFuture<'_, Result<bool, PowerError>>;
    fn hold_delay_inhibitor(&self) -> BoxFuture<'_, Result<InhibitorGuard, PowerError>>;
    fn sleep_signals(&self) -> BoxFuture<'_, Result<SleepSignals, PowerError>>;

    /// Whether other programs hold a sleep inhibitor or a user is logged
    /// in (D14.4): either keeps the node awake. Without a way to tell,
    /// nothing does.
    fn held_by_others(&self) -> BoxFuture<'_, Result<bool, PowerError>> {
        Box::pin(async { Ok(false) })
    }
}

/// Wakes another machine (§19): the magic packet, a hook, or a fake.
pub trait Waker: Send + Sync + 'static {
    fn wake<'a>(&'a self, target: &'a PowerReport) -> BoxFuture<'a, Result<(), PowerError>>;
}

/// The cluster's own config, from `cluster.rhai` (D14.3): one section per
/// node.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClusterConfig {
    pub nodes: Vec<NodeSection>,
}

/// The section of `cluster.rhai` for one node.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NodeSection {
    pub selector: NodeSelector,
    pub power: PowerPolicy,
}

/// Which node a section is for: by the name it reports, or by its id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum NodeSelector {
    Name(String),
    Id(String),
}

impl std::fmt::Display for NodeSelector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Id(id) => f.write_str(id),
        }
    }
}

/// A node's power policy (§19).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PowerPolicy {
    pub enabled: bool,
    pub idle_timeout_secs: u64,
    pub mode: PowerMode,
}

impl Default for PowerPolicy {
    /// Disabled, 30 minutes, suspend.
    fn default() -> Self {
        Self {
            enabled: false,
            idle_timeout_secs: 30 * 60,
            mode: PowerMode::Suspend,
        }
    }
}

/// How an idle node sleeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum PowerMode {
    Suspend,
    Hibernate,
}
