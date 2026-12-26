//! What a `compose.rhai` describes. Optional fields use `#[serde(default)]`
//! and are skipped while they hold their default.
//!
//! postcard cannot grow a struct, but specs are kept in signed operations
//! forever. So a [`ContainerSpec`] travels in postcard as one JSON text:
//! fields can be added later, and a spec that does not use them keeps its
//! bytes, and with them its hash, so an upgrade of orchester restarts no
//! container.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::SpacePath;

/// A container as written in a `compose.rhai`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct ContainerSpec {
    pub image: String,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub replicas: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<VolumeSpec>,
    /// Plain strings; a secret is the placeholder `${secret:<name>}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Files the container finds in place, by their absolute path. They are
    /// read-only, and hold secrets the same way `env` does.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<Port>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceHints>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<Pin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<ProxyConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<ProxyBackend>,
    /// Overrides the image's command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    /// When the node must stay awake for this container (§19).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<AwakeWhen>,
    /// What the container may open connections to.
    #[serde(default, skip_serializing_if = "is_default")]
    pub egress: Egress,
    /// How a node tells whether a replica works.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheck>,
    /// What happens when a replica's process ends.
    #[serde(default, skip_serializing_if = "is_default")]
    pub restart: Restart,
    /// How long a replica has to end after SIGTERM, before SIGKILL.
    #[serde(default = "ten", skip_serializing_if = "is_ten")]
    pub stop_seconds: u32,
    /// How many replicas a deployment replaces at once.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub parallel_updates: u32,
    /// Whether several replicas may run on one node when no other has room.
    #[serde(default, skip_serializing_if = "is_default")]
    pub share_node: bool,
}

// `remote = "Self"` makes the derived code inherent functions, which these
// use for formats with field names.
impl Serialize for ContainerSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            return Self::serialize(self, serializer);
        }
        let mut json = Vec::new();
        Self::serialize(self, &mut serde_json::Serializer::new(&mut json))
            .map_err(serde::ser::Error::custom)?;
        let json = String::from_utf8(json).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&json)
    }
}

impl<'de> Deserialize<'de> for ContainerSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            return Self::deserialize(deserializer);
        }
        let json = String::deserialize(deserializer)?;
        Self::deserialize(&mut serde_json::Deserializer::from_str(&json))
            .map_err(serde::de::Error::custom)
    }
}

/// The most replicas a container can have.
pub const MAX_REPLICAS: u32 = 1000;
/// The longest a replica can have to end.
pub const MAX_STOP_SECONDS: u32 = 3600;
/// The most bytes the files of one container can hold together.
pub const MAX_FILES_BYTES: usize = 256 * 1024;

impl ContainerSpec {
    /// One replica of `image`, with the default of everything else.
    pub fn new(image: impl Into<String>) -> Self {
        Self {
            image: image.into(),
            replicas: one(),
            volumes: Vec::new(),
            env: BTreeMap::new(),
            files: BTreeMap::new(),
            ports: Vec::new(),
            resources: None,
            pin: None,
            proxy: None,
            backend: None,
            command: None,
            power: None,
            egress: Egress::default(),
            health_check: None,
            restart: Restart::default(),
            stop_seconds: ten(),
            parallel_updates: one(),
            share_node: false,
        }
    }

    /// How to probe a replica, if the spec says so: its `health_check`,
    /// else its proxy's, which asks the port the proxy leads to.
    pub fn health(&self) -> Result<Option<Health>, String> {
        let (check, proxied) = match (&self.health_check, &self.proxy) {
            (Some(check), _) => (check, None),
            (None, Some(proxy)) => match &proxy.health_check {
                Some(check) => (check, Some(proxy.port)),
                None => return Ok(None),
            },
            (None, None) => return Ok(None),
        };
        // Without a number: the only port there is.
        let known: BTreeSet<u16> = self
            .ports
            .iter()
            .filter(|port| port.protocol == Protocol::Tcp)
            .map(|port| port.container)
            .chain(self.proxy.as_ref().map(|proxy| proxy.port))
            .collect();
        let only = known.first().copied().filter(|_| known.len() == 1);
        check
            .probe(check.port.or(proxied).or(only))
            .map(|probe| {
                Some(Health {
                    probe,
                    interval: Duration::from_secs(check.interval_seconds.into()),
                    timeout: Duration::from_secs(check.timeout_seconds.into()),
                    retries: check.retries,
                    start: Duration::from_secs(check.start_seconds.into()),
                    restart: check.restart,
                })
            })
            .map_err(|e| format!("health_check: {e}"))
    }

    /// The spec without what a running replica does not notice: how many
    /// there are, where they go, how they are probed and replaced. Two specs
    /// that agree in it run the same.
    pub fn as_run(&self) -> Self {
        Self {
            replicas: one(),
            pin: None,
            proxy: None,
            backend: None,
            power: None,
            health_check: None,
            parallel_updates: one(),
            share_node: false,
            ..self.clone()
        }
    }

    /// Whether replicas keep data on their node, so that they must start
    /// where it is.
    pub fn keeps_data(&self) -> bool {
        self.volumes
            .iter()
            .any(|volume| volume.mode == VolumeMode::Static)
    }

    /// Whether replicas have a volume that follows them to other nodes.
    pub fn has_replicated_volume(&self) -> bool {
        self.volumes
            .iter()
            .any(|volume| volume.mode == VolumeMode::Dynamic)
    }

    /// Checks what a proxy's environment tells orchester.
    fn validate_backend(&self) -> Result<(), String> {
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"@.-_+".contains(&b);
        for (name, value) in &self.env {
            let expected = match name.as_str() {
                "BASE_DOMAIN" if !is_domain_pattern(value) || value.contains('*') => {
                    "a domain such as `example.com`"
                }
                "HTTPS" if !["auto", "internal", "off"].contains(&value.as_str()) => {
                    "`auto`, `internal` or `off`"
                }
                "ACME_EMAIL" if !value.contains('@') || !value.bytes().all(plain) => {
                    "an email address"
                }
                _ => continue,
            };
            return Err(format!("{name} of a proxy is {expected}, not `{value}`"));
        }
        Ok(())
    }

    /// Checks what the types cannot: the number of replicas, the volumes,
    /// the files and the egress domains.
    pub fn validate(&self) -> Result<(), String> {
        if self.replicas > MAX_REPLICAS {
            return Err(format!(
                "{} replicas are too many: at most {MAX_REPLICAS}",
                self.replicas
            ));
        }
        let mut targets = BTreeSet::new();
        let mut names = BTreeSet::new();
        for volume in &self.volumes {
            volume.validate()?;
            if !names.insert(volume.name.as_str()) {
                return Err(format!("two volumes are named `{}`", volume.name));
            }
            if !targets.insert(volume.mount.as_str()) {
                return Err(format!("two volumes are mounted at `{}`", volume.mount));
            }
        }
        let bytes: usize = self.files.values().map(String::len).sum();
        if bytes > MAX_FILES_BYTES {
            return Err(format!(
                "the files hold {bytes} bytes; at most {MAX_FILES_BYTES} are possible"
            ));
        }
        for path in self.files.keys() {
            check_mount_target(path).map_err(|e| format!("file {e}"))?;
            if !targets.insert(path) {
                return Err(format!("`{path}` is both a volume and a file"));
            }
        }
        let mut published = BTreeSet::new();
        for port in &self.ports {
            if port.container == 0 || port.host == Some(0) {
                return Err("a port is a number from 1 to 65535".to_owned());
            }
            if let Some((protocol, number)) = port.published()
                && !published.insert((protocol, number))
            {
                return Err(format!("two ports use {number}/{protocol} of the node"));
            }
        }
        if self.stop_seconds > MAX_STOP_SECONDS {
            return Err(format!("stop_seconds can be at most {MAX_STOP_SECONDS}"));
        }
        if self.parallel_updates == 0 {
            return Err("parallel_updates is at least 1".to_owned());
        }
        if self.backend.is_some() {
            self.validate_backend()?;
        }
        if let Some(proxy) = &self.proxy {
            proxy.validate().map_err(|e| format!("proxy: {e}"))?;
        }
        self.health()?;
        self.egress.validate()
    }
}

fn one() -> u32 {
    1
}

fn is_one(value: &u32) -> bool {
    *value == 1
}

fn is_ten(value: &u32) -> bool {
    *value == 10
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

/// Checks where something is mounted in a container: an absolute path
/// without `.`, `..` and empty parts, outside what the runtime mounts.
pub fn check_mount_target(path: &str) -> Result<(), String> {
    let plain = path.strip_prefix('/').is_some_and(|rest| {
        rest.split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'))
    });
    if !plain {
        return Err(format!(
            "`{path}`: write an absolute path such as `/data`, without `.`, `..` or a `/` at the end"
        ));
    }
    let taken = ["/proc", "/sys", "/dev", "/etc/resolv.conf"]
        .into_iter()
        .find(|taken| {
            path.strip_prefix(taken)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
    match taken {
        Some(taken) => Err(format!("`{path}`: orchester itself fills `{taken}`")),
        None => Ok(()),
    }
}

/// A spec with where it is deployed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Container {
    pub space: SpacePath,
    pub name: String,
    pub spec: ContainerSpec,
}

/// Where a container lives: its space and its name, written
/// `<space>/<name>` (D8.1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ContainerPath {
    pub space: SpacePath,
    pub name: String,
}

impl ContainerPath {
    pub fn new(space: SpacePath, name: impl Into<String>) -> Self {
        Self {
            space,
            name: name.into(),
        }
    }
}

impl std::fmt::Display for ContainerPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.space, self.name)
    }
}

impl std::str::FromStr for ContainerPath {
    type Err = String;

    /// `<space>/<name>`: the last segment is the name.
    fn from_str(text: &str) -> Result<Self, String> {
        let invalid = || format!("`{text}` is not a container path (<space>/<name>)");
        let (space, name) = text.rsplit_once('/').ok_or_else(invalid)?;
        if !crate::is_valid_segment(name) {
            return Err(invalid());
        }
        let space = space.parse().map_err(|_| invalid())?;
        Ok(Self::new(space, name))
    }
}

impl Container {
    /// The path of this container.
    pub fn path(&self) -> ContainerPath {
        ContainerPath::new(self.space.clone(), self.name.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeSpec {
    /// Names the data: a container deployed again finds it by this name.
    pub name: String,
    /// Where the container sees it.
    pub mount: String,
    #[serde(default, skip_serializing_if = "is_default")]
    pub mode: VolumeMode,
    /// On how many nodes a replicated volume has its data; 3 if not given,
    /// and at most as many as there are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<u32>,
    /// How large a replicated volume may get; 10 if not given. It takes
    /// only the space of what is in it, and can grow but not shrink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_gb: Option<u32>,
    /// The directory on the node a static volume mounts, instead of one
    /// orchester makes. Needs the `host-access` right, and the node's
    /// administrator has to allow it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub read_only: bool,
}

/// The largest a replicated volume may be: the largest file of ext4, where
/// most nodes keep the copies.
const MAX_VOLUME_GB: u32 = 16_000;

impl VolumeSpec {
    /// On how many nodes a replicated volume has its data.
    pub fn copies(&self) -> u32 {
        self.replicas.unwrap_or(3)
    }

    /// How large a replicated volume may get.
    pub fn size_gb(&self) -> u32 {
        self.size_gb.unwrap_or(10)
    }

    fn validate(&self) -> Result<(), String> {
        let name = &self.name;
        if !crate::is_valid_segment(name) {
            return Err(format!(
                "`{name}` is not a valid volume name: use a-z, 0-9 and `-`"
            ));
        }
        check_mount_target(&self.mount).map_err(|e| format!("volume `{name}`: mount {e}"))?;
        if self.mode == VolumeMode::Static && (self.replicas.is_some() || self.size_gb.is_some()) {
            return Err(format!(
                "volume `{name}`: `replicas` and `size_gb` are for replicated volumes: add `mode: VolumeMode::Dynamic`"
            ));
        }
        if !(1..=9).contains(&self.copies()) {
            return Err(format!("volume `{name}`: replicas is 1 to 9"));
        }
        if !(1..=MAX_VOLUME_GB).contains(&self.size_gb()) {
            return Err(format!("volume `{name}`: size_gb is 1 to {MAX_VOLUME_GB}"));
        }
        let Some(host_path) = &self.host_path else {
            return Ok(());
        };
        if self.mode == VolumeMode::Dynamic {
            return Err(format!(
                "volume `{name}`: only a static volume has a `host_path`"
            ));
        }
        check_host_path(host_path).map_err(|e| format!("volume `{name}`: host_path {e}"))
    }
}

/// Checks a directory of the node a volume names: an absolute path without
/// `.`, `..` and empty parts, and not `/` itself.
pub fn check_host_path(path: &str) -> Result<(), String> {
    let plain = path.strip_prefix('/').is_some_and(|rest| {
        rest.split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains('\0'))
    });
    plain.then_some(()).ok_or_else(|| {
        format!(
            "`{path}`: write an absolute path such as `/srv/data`, without `.`, `..` or a `/` at the end"
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum VolumeMode {
    /// The data stays on the node its replica first ran on, and the replica
    /// with it.
    #[default]
    Static,
    /// Replicated to several nodes (D18).
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    /// The port the container listens on.
    pub container: u16,
    /// The port of the nodes that run a replica which leads to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<u16>,
    /// Whether every node of the cluster has that port (without `host`: the
    /// container's own) and passes connections on to a replica.
    #[serde(default, skip_serializing_if = "is_default")]
    pub expose: bool,
    #[serde(default, skip_serializing_if = "is_default")]
    pub protocol: Protocol,
}

impl Port {
    /// The port on the nodes that leads to this one, if any.
    pub fn published(&self) -> Option<(Protocol, u16)> {
        let port = self.host.or(self.expose.then_some(self.container))?;
        Some((self.protocol, port))
    }
}

/// The transport of a port.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl std::fmt::Display for Protocol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mb: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millicores: Option<u32>,
}

/// When a container keeps its node awake (orchester.md §19).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AwakeWhen {
    /// As long as the container runs.
    Running,
    /// While the container is busy: `busy_check` is a command run in the
    /// container that exits 0 while it is.
    Busy { busy_check: Option<Vec<String>> },
}

/// What a container may open connections to. Answers to connections that
/// others opened to it always pass.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Egress {
    /// Anything: the containers it may reach in the overlay, the internet
    /// and the node's local network.
    #[default]
    All,
    /// The containers it may reach in the overlay, and the addresses these
    /// domains resolve to. `*.example.com` covers every name below
    /// `example.com`, not `example.com` itself.
    Domains(Vec<String>),
    /// Only the containers it may reach in the overlay.
    Overlay,
    /// Nothing, not even other containers.
    None,
}

/// The most domains one container can name.
pub const MAX_EGRESS_DOMAINS: usize = 256;

impl Egress {
    pub fn validate(&self) -> Result<(), String> {
        let Self::Domains(domains) = self else {
            return Ok(());
        };
        if domains.is_empty() {
            return Err("Egress::Domains names no domain; use Egress::Overlay".to_owned());
        }
        if domains.len() > MAX_EGRESS_DOMAINS {
            return Err(format!(
                "Egress::Domains names more than {MAX_EGRESS_DOMAINS} domains"
            ));
        }
        match domains.iter().find(|domain| !is_domain_pattern(domain)) {
            Some(domain) => Err(format!(
                "`{domain}` is not a domain: write `example.com` or `*.example.com`"
            )),
            None => Ok(()),
        }
    }

    /// Whether the container may look up `name`, a name outside the
    /// overlay's zone (in any case, with or without the final dot).
    pub fn allows_name(&self, name: &str) -> bool {
        match self {
            Self::All => true,
            Self::Overlay | Self::None => false,
            Self::Domains(domains) => {
                let name = name.trim_end_matches('.').to_ascii_lowercase();
                domains.iter().any(|domain| {
                    let domain = domain.to_ascii_lowercase();
                    match domain.strip_prefix("*.") {
                        Some(parent) => name
                            .strip_suffix(parent)
                            .is_some_and(|below| below.len() > 1 && below.ends_with('.')),
                        None => name == domain,
                    }
                })
            }
        }
    }
}

/// `example.com` or `*.example.com`: at least two labels, so no pattern
/// covers a whole top-level domain by accident.
fn is_domain_pattern(text: &str) -> bool {
    let name = text.strip_prefix("*.").unwrap_or(text);
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    };
    // An address is no name: its last label is a number.
    let numeric = |label: &str| label.bytes().all(|b| b.is_ascii_digit());
    name.len() <= 253
        && name.split('.').count() >= 2
        && name.split('.').all(label)
        && !name.rsplit('.').next().is_some_and(numeric)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Pin {
    Auto,
    /// A node by name.
    Node(String),
    NodeId(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyConfig {
    /// The label (or labels) in front of the proxy's `BASE_DOMAIN`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdomain: Option<String>,
    /// The whole name instead, e.g. `shop.example.com`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// Only requests for this path and what is below it, e.g. `/api`; the
    /// container sees the path as it was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub port: u16,
    #[serde(default, skip_serializing_if = "is_default")]
    pub strategy: LoadBalance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheck>,
}

impl ProxyConfig {
    /// Checks what ends up in the proxy's configuration.
    fn validate(&self) -> Result<(), String> {
        let name = match (&self.subdomain, &self.domain) {
            (Some(_), Some(_)) => return Err("write either `subdomain` or `domain`".to_owned()),
            (None, None) => return Err("write a `subdomain` or a `domain`".to_owned()),
            (Some(subdomain), None) => format!("{subdomain}.example.com"),
            (None, Some(domain)) => domain.clone(),
        };
        if !is_domain_pattern(&name) || name.contains('*') {
            return Err(format!(
                "`{}` is not a domain",
                self.subdomain
                    .as_ref()
                    .or(self.domain.as_ref())
                    .unwrap_or(&name)
            ));
        }
        if self.port == 0 {
            return Err("a port is a number from 1 to 65535".to_owned());
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b);
        if !path.starts_with('/') || path.ends_with('/') || !path.bytes().all(plain) {
            return Err(format!(
                "`{path}`: write a path such as `/api`, without a `/` at the end"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum LoadBalance {
    #[default]
    RoundRobin,
    LeastConnections,
    Sticky,
    Random,
}

/// Tells whether a replica works: `path` is asked over HTTP and has to
/// answer with a status below 400; with a `port` alone that port has to
/// accept connections; a `command` runs in the container and has to exit
/// with 0.
///
/// A replica that has not passed yet, or fails `retries` times in a row,
/// gets no connections through its name or the ports of nodes, and a
/// deployment waits for it before it replaces the next one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Can be left out if the container has only one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    #[serde(default = "ten")]
    pub interval_seconds: u32,
    #[serde(default = "five", skip_serializing_if = "is_five")]
    pub timeout_seconds: u32,
    /// How many failures in a row make a replica unhealthy.
    #[serde(default = "three", skip_serializing_if = "is_three")]
    pub retries: u32,
    /// How long after its start a replica may fail before it counts.
    #[serde(default = "sixty", skip_serializing_if = "is_sixty")]
    pub start_seconds: u32,
    /// Whether an unhealthy replica starts again.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub restart: bool,
}

impl HealthCheck {
    /// What to do; `port` is the one to ask, if any is known.
    fn probe(&self, port: Option<u16>) -> Result<Probe, String> {
        if self.interval_seconds == 0 || self.timeout_seconds == 0 || self.retries == 0 {
            return Err("interval_seconds, timeout_seconds and retries are at least 1".to_owned());
        }
        if port == Some(0) {
            return Err("a port is a number from 1 to 65535".to_owned());
        }
        let need_port = || port.ok_or("say which `port` to ask".to_owned());
        match (&self.command, &self.path) {
            (Some(_), Some(_)) => Err("write either `command` or `path`".to_owned()),
            (Some(_), None) if self.port.is_some() => {
                Err("write either `command` or `port`".to_owned())
            }
            (Some(command), None) if command.is_empty() => Err("the `command` is empty".to_owned()),
            (Some(command), None) => Ok(Probe::Command(command.clone())),
            (None, Some(path)) => {
                // It goes into the first line of a request as it is.
                if !path.starts_with('/') || !path.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err(format!("`{path}`: write a path such as `/health`"));
                }
                Ok(Probe::Http {
                    port: need_port()?,
                    path: path.clone(),
                })
            }
            (None, None) if self.port.is_none() => {
                Err("write a `path`, a `port` or a `command`".to_owned())
            }
            (None, None) => Ok(Probe::Tcp { port: need_port()? }),
        }
    }
}

/// A health check with everything filled in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub probe: Probe,
    pub interval: Duration,
    pub timeout: Duration,
    pub retries: u32,
    pub start: Duration,
    pub restart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Http { port: u16, path: String },
    Tcp { port: u16 },
    Command(Vec<String>),
}

/// What happens when a replica's process ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Restart {
    /// It starts again: for services.
    #[default]
    Always,
    /// It starts again unless it exited with 0: for jobs that must succeed.
    OnFailure,
    /// It stays as it is.
    Never,
}

fn five() -> u32 {
    5
}

fn is_five(value: &u32) -> bool {
    *value == 5
}

fn three() -> u32 {
    3
}

fn is_three(value: &u32) -> bool {
    *value == 3
}

fn sixty() -> u32 {
    60
}

fn is_sixty(value: &u32) -> bool {
    *value == 60
}

fn yes() -> bool {
    true
}

fn is_yes(value: &bool) -> bool {
    *value
}

fn ten() -> u32 {
    10
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum ProxyBackend {
    Caddy,
    Traefik,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ContainerSpec {
        ContainerSpec {
            image: "postgres:16".to_owned(),
            replicas: 3,
            volumes: vec![VolumeSpec {
                name: "pgdata".to_owned(),
                mount: "/var/lib/postgresql/data".to_owned(),
                mode: VolumeMode::Static,
                replicas: None,
                host_path: Some("/srv/pgdata".to_owned()),
                size_gb: None,
                read_only: true,
            }],
            env: BTreeMap::from([("POSTGRES_DB".to_owned(), "myapp".to_owned())]),
            files: BTreeMap::from([("/etc/motd".to_owned(), "hello\n".to_owned())]),
            ports: vec![Port {
                container: 5432,
                host: None,
                expose: false,
                protocol: Protocol::Tcp,
            }],
            resources: Some(ResourceHints {
                memory_mb: Some(512),
                cpu_millicores: None,
            }),
            pin: Some(Pin::Node("node-4".to_owned())),
            proxy: Some(ProxyConfig {
                subdomain: Some("db".to_owned()),
                domain: None,
                path: Some("/sql".to_owned()),
                port: 5432,
                strategy: LoadBalance::Sticky,
                health_check: Some(http_check("/health")),
            }),
            backend: Some(ProxyBackend::Caddy),
            command: Some(vec![
                "postgres".to_owned(),
                "-c".to_owned(),
                "fsync=off".to_owned(),
            ]),
            power: Some(AwakeWhen::Busy {
                busy_check: Some(vec!["pg_isready".to_owned()]),
            }),
            egress: Egress::Domains(vec!["example.com".to_owned()]),
            health_check: Some(HealthCheck {
                path: None,
                command: Some(vec!["pg_isready".to_owned()]),
                ..http_check("/")
            }),
            restart: Restart::OnFailure,
            stop_seconds: 60,
            parallel_updates: 2,
            share_node: true,
        }
    }

    fn http_check(path: &str) -> HealthCheck {
        HealthCheck {
            path: Some(path.to_owned()),
            port: None,
            command: None,
            interval_seconds: 5,
            timeout_seconds: 5,
            retries: 3,
            start_seconds: 60,
            restart: true,
        }
    }

    #[test]
    fn a_health_check_asks_the_only_port_there_is() {
        let port = |container| Port {
            container,
            host: None,
            expose: false,
            protocol: Protocol::Tcp,
        };
        let with = |check, ports: Vec<Port>| {
            let spec = ContainerSpec {
                health_check: Some(check),
                ports,
                ..ContainerSpec::new("x")
            };
            spec.health().map(|health| health.unwrap().probe)
        };
        let http = |port| Probe::Http {
            port,
            path: "/up".to_owned(),
        };
        let numbered = HealthCheck {
            port: Some(9000),
            ..http_check("/up")
        };

        assert_eq!(with(http_check("/up"), vec![port(80)]), Ok(http(80)));
        assert_eq!(with(numbered.clone(), vec![port(80)]), Ok(http(9000)));
        let error = with(http_check("/up"), vec![port(80), port(81)]).unwrap_err();
        assert!(error.contains("which `port`"), "{error}");
        let tcp = HealthCheck {
            path: None,
            ..numbered.clone()
        };
        assert_eq!(with(tcp, vec![]), Ok(Probe::Tcp { port: 9000 }));
        for bad in [
            http_check("up"),
            http_check("/a b"),
            HealthCheck {
                command: Some(vec!["true".to_owned()]),
                ..numbered.clone()
            },
            HealthCheck {
                path: None,
                port: None,
                ..numbered.clone()
            },
            HealthCheck {
                retries: 0,
                ..numbered
            },
        ] {
            assert!(with(bad.clone(), vec![port(80)]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_check_of_a_proxy_asks_the_port_it_leads_to() {
        let spec = ContainerSpec {
            health_check: None,
            ..spec()
        };

        assert_eq!(
            spec.health().unwrap().unwrap().probe,
            Probe::Http {
                port: 5432,
                path: "/health".to_owned()
            }
        );
    }

    #[test]
    fn a_proxied_container_needs_a_plain_name_and_path() {
        let with = |subdomain: Option<&str>, domain: Option<&str>, path: Option<&str>| {
            let mut spec = spec();
            let proxy = spec.proxy.as_mut().unwrap();
            proxy.subdomain = subdomain.map(str::to_owned);
            proxy.domain = domain.map(str::to_owned);
            proxy.path = path.map(str::to_owned);
            spec.validate()
        };

        with(Some("api.v2"), None, None).unwrap();
        with(None, Some("shop.example.com"), Some("/api/v1")).unwrap();
        for (subdomain, domain, path) in [
            (None, None, None),
            (Some("api"), Some("shop.example.com"), None),
            (Some("a b"), None, None),
            (Some("*"), None, None),
            (None, Some("x.com {\n}"), None),
            (Some("api"), None, Some("api")),
            (Some("api"), None, Some("/")),
            (Some("api"), None, Some("/a`b")),
        ] {
            assert!(
                with(subdomain, domain, path).is_err(),
                "{subdomain:?} {domain:?} {path:?}"
            );
        }
    }

    #[test]
    fn more_replicas_run_the_same_and_another_image_does_not() {
        let more = ContainerSpec {
            replicas: 9,
            pin: None,
            ..spec()
        };
        let other = ContainerSpec {
            image: "postgres:17".to_owned(),
            ..spec()
        };

        assert_eq!(more.as_run(), spec().as_run());
        assert_ne!(other.as_run(), spec().as_run());
    }

    #[test]
    fn a_full_spec_survives_a_postcard_round_trip() {
        let container = Container {
            space: "my-app/api".parse().unwrap(),
            name: "db".to_owned(),
            spec: spec(),
        };

        let bytes = postcard::to_allocvec(&container).unwrap();

        assert_eq!(
            postcard::from_bytes::<Container>(&bytes).unwrap(),
            container
        );
    }

    #[test]
    fn a_field_with_its_default_leaves_the_stored_bytes_as_they_were() {
        let json: String =
            postcard::from_bytes(&postcard::to_allocvec(&ContainerSpec::new("x")).unwrap())
                .unwrap();

        assert_eq!(json, r#"{"image":"x"}"#);
    }

    #[test]
    fn volumes_and_files_are_checked() {
        let volume = |name: &str, mount: &str| VolumeSpec {
            name: name.to_owned(),
            mount: mount.to_owned(),
            mode: VolumeMode::Static,
            replicas: None,
            host_path: None,
            size_gb: None,
            read_only: false,
        };
        let with = |volumes: Vec<VolumeSpec>, files: &[&str]| {
            let files = files.iter().map(|f| ((*f).to_owned(), String::new()));
            ContainerSpec {
                volumes,
                files: files.collect(),
                ..ContainerSpec::new("x")
            }
            .validate()
        };

        with(vec![volume("a", "/a"), volume("b", "/b")], &["/a/c"]).unwrap();
        for bad in [
            "data", "/", "/a/", "/a/../b", "/a//b", "/proc", "/dev/shm", "",
        ] {
            assert!(with(vec![volume("a", bad)], &[]).is_err(), "{bad}");
            assert!(with(vec![], &[bad]).is_err(), "{bad}");
        }
        assert!(with(vec![volume("A_b", "/a")], &[]).is_err());
        assert!(with(vec![volume("a", "/a"), volume("a", "/b")], &[]).is_err());
        assert!(with(vec![volume("a", "/a"), volume("b", "/a")], &[]).is_err());
        assert!(with(vec![volume("a", "/a")], &["/a"]).is_err());
        let host = |path: &str| VolumeSpec {
            host_path: Some(path.to_owned()),
            ..volume("a", "/a")
        };
        with(vec![host("/srv/a")], &[]).unwrap();
        for bad in ["/", "srv", "/srv/../etc", "/srv/"] {
            assert!(with(vec![host(bad)], &[]).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_replicated_volume_has_a_number_of_copies_and_a_size() {
        let mut spec = spec();
        spec.volumes[0].host_path = None;
        spec.volumes[0].mode = VolumeMode::Dynamic;
        spec.validate().unwrap();
        assert!(!spec.keeps_data(), "it is not bound to one node");
        assert_eq!(spec.volumes[0].copies(), 3);
        assert_eq!(spec.volumes[0].size_gb(), 10);

        for (replicas, size_gb) in [(Some(0), None), (Some(10), None), (None, Some(0))] {
            spec.volumes[0].replicas = replicas;
            spec.volumes[0].size_gb = size_gb;
            assert!(spec.validate().is_err(), "{replicas:?}, {size_gb:?}");
        }
        spec.volumes[0].replicas = None;
        spec.volumes[0].mode = VolumeMode::Static;
        spec.volumes[0].size_gb = Some(5);
        let error = spec.validate().unwrap_err().to_string();
        assert!(error.contains("VolumeMode::Dynamic"), "{error}");
    }

    #[test]
    fn a_minimal_spec_gets_its_defaults() {
        let value = from_pairs(&[("image", "x")]).unwrap();

        assert_eq!(value.replicas, 1);
        assert!(value.volumes.is_empty() && value.env.is_empty() && value.ports.is_empty());
        assert_eq!(value.pin, None);
        assert_eq!(value.egress, Egress::All);
    }

    /// Reads a spec from the given string fields, as a Rhai map would give
    /// them (postcard has no field names, so it cannot read a partial spec).
    fn from_pairs(pairs: &[(&str, &str)]) -> Result<ContainerSpec, serde::de::value::Error> {
        use serde::de::IntoDeserializer;
        use serde::de::value::MapDeserializer;

        ContainerSpec::deserialize(MapDeserializer::new(
            pairs.iter().map(|(k, v)| (*k, (*v).into_deserializer())),
        ))
    }

    #[test]
    fn egress_domains_match_names_exactly_or_below_a_wildcard() {
        let egress = Egress::Domains(vec!["api.example.com".into(), "*.GitHub.com".into()]);
        egress.validate().unwrap();
        for allowed in [
            "api.example.com",
            "API.example.com.",
            "raw.github.com",
            "a.b.github.com",
        ] {
            assert!(egress.allows_name(allowed), "{allowed}");
        }
        for refused in [
            "example.com",
            "x.api.example.com",
            "github.com",
            "evilgithub.com",
            ".github.com",
        ] {
            assert!(!egress.allows_name(refused), "{refused}");
        }
        assert!(Egress::All.allows_name("anything.example"));
        assert!(!Egress::Overlay.allows_name("api.example.com"));
        assert!(!Egress::None.allows_name("api.example.com"));
    }

    #[test]
    fn bad_egress_domains_and_too_many_replicas_are_refused() {
        for bad in [
            "com",
            "*",
            "*.com",
            "http://a.com",
            "a..com",
            "10.0.0.1",
            "a.*.com",
            "",
        ] {
            assert!(
                Egress::Domains(vec![bad.into()]).validate().is_err(),
                "{bad}"
            );
        }
        assert!(Egress::Domains(vec![]).validate().is_err());
        assert!(spec().validate().is_ok());
        let many = ContainerSpec {
            replicas: MAX_REPLICAS + 1,
            ..spec()
        };
        assert!(many.validate().unwrap_err().contains("too many"));
    }

    #[test]
    fn an_unknown_field_is_refused() {
        let error = from_pairs(&[("image", "x"), ("imag", "y")]).unwrap_err();

        assert!(error.to_string().contains("unknown field `imag`"));
    }

    #[test]
    fn an_image_is_required() {
        let error = from_pairs(&[]).unwrap_err();

        assert!(error.to_string().contains("missing field `image`"));
    }

    #[test]
    fn a_container_path_shows_space_and_name() {
        let path = ContainerPath::new("my-app/api".parse().unwrap(), "db");

        assert_eq!(path.to_string(), "my-app/api/db");
    }

    #[test]
    fn defaults_of_the_nested_types() {
        assert_eq!(LoadBalance::default(), LoadBalance::RoundRobin);
    }
}
