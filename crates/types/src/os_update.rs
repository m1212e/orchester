//! How the nodes that run orchester-os update themselves (D19.8).

use serde::{Deserialize, Serialize};

const MINUTES_PER_DAY: u16 = 24 * 60;

/// When and from where orchester-os updates itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsUpdatePolicy {
    /// When nodes may restart: from and to, in minutes of the day, UTC. It
    /// may span midnight.
    pub window: Option<(u16, u16)>,
    /// How old a release must be before a node installs it.
    pub soak_secs: u64,
    /// Security releases wait for the window too.
    pub strict_window: bool,
    /// The web address below which the files of the newest release are.
    pub source: String,
}

impl OsUpdatePolicy {
    /// What is wrong with the policy, if anything.
    pub fn check(&self) -> Result<(), String> {
        if let Some((from, to)) = self.window
            && (from >= MINUTES_PER_DAY || to >= MINUTES_PER_DAY || from == to)
        {
            return Err(format!("{from}-{to} is not a window of the day"));
        }
        if !self.source.starts_with("https://") && !self.source.starts_with("http://") {
            return Err(format!("{} is not a web address", self.source));
        }
        Ok(())
    }

    /// Whether the window is open at `minute` of the day.
    pub fn is_open(&self, minute: u16) -> bool {
        match self.window {
            None => true,
            Some((from, to)) if from < to => (from..to).contains(&minute),
            Some((from, to)) => minute >= from || minute < to,
        }
    }
}

/// Where a node stands in an update of orchester-os.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsState {
    Running,
    Downloading,
    /// Its replicas move to other nodes.
    Draining,
    Installing,
    Restarting,
    Failed {
        reason: String,
    },
    /// It destroys its data as soon as it is removed (D19.10).
    Resetting,
}

impl std::fmt::Display for OsState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => write!(f, "running"),
            Self::Downloading => write!(f, "downloading"),
            Self::Draining => write!(f, "draining"),
            Self::Installing => write!(f, "installing"),
            Self::Restarting => write!(f, "restarting"),
            Self::Failed { reason } => write!(f, "failed: {reason}"),
            Self::Resetting => write!(f, "resetting"),
        }
    }
}

/// What a node that runs orchester-os says about it, under `os/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsReport {
    pub node_id: [u8; 32],
    pub version: String,
    pub state: OsState,
    /// Since when it runs this version without a restart, in unix seconds.
    pub since: u64,
    pub tpm: bool,
    pub secure_boot: bool,
    pub encrypted: bool,
}

/// A release of orchester-os the cluster knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsRelease {
    pub version: String,
    /// Unix seconds.
    pub released_at: u64,
    pub security: bool,
}

/// What `cluster os-updates --status` and `nodes` show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsUpdateStatus {
    pub policy: Option<OsUpdatePolicy>,
    /// The version the nodes update to now.
    pub target: Option<String>,
    /// Oldest first.
    pub releases: Vec<OsRelease>,
    pub nodes: Vec<OsReport>,
    /// The nodes that should have installed a security release long ago.
    pub overdue: Vec<[u8; 32]>,
}
