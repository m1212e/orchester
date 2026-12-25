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
        }
    }

    /// Whether replicas keep data on their node, so that they must start
    /// where it is.
    pub fn keeps_data(&self) -> bool {
        self.volumes
            .iter()
            .any(|volume| volume.mode == VolumeMode::Static)
    }

    /// What this version of orchester reads but cannot do yet. A container
    /// that asks for it must not start as if it had not.
    pub fn unsupported(&self) -> Option<String> {
        let volume = self
            .volumes
            .iter()
            .find(|volume| volume.mode == VolumeMode::Dynamic)?;
        Some(format!(
            "volume `{}`: orchester cannot replicate volumes yet; use VolumeMode::Static, which keeps the data on one node",
            volume.name
        ))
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
        self.egress.validate()
    }
}

fn one() -> u32 {
    1
}

fn is_one(value: &u32) -> bool {
    *value == 1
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replicas: Option<u32>,
    /// The directory on the node a static volume mounts, instead of one
    /// orchester makes. Needs the `host-access` right, and the node's
    /// administrator has to allow it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub read_only: bool,
}

impl VolumeSpec {
    fn validate(&self) -> Result<(), String> {
        let name = &self.name;
        if !crate::is_valid_segment(name) {
            return Err(format!(
                "`{name}` is not a valid volume name: use a-z, 0-9 and `-`"
            ));
        }
        check_mount_target(&self.mount).map_err(|e| format!("volume `{name}`: mount {e}"))?;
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
    pub subdomain: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "is_default")]
    pub strategy: LoadBalance,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum LoadBalance {
    #[default]
    RoundRobin,
    LeastConnections,
    Sticky,
    Random,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    pub path: String,
    #[serde(default = "ten")]
    pub interval_seconds: u32,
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
                replicas: Some(2),
                host_path: Some("/srv/pgdata".to_owned()),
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
                subdomain: "db".to_owned(),
                port: 5432,
                strategy: LoadBalance::Sticky,
                health_check: Some(HealthCheck {
                    path: "/health".to_owned(),
                    interval_seconds: 5,
                }),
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
        }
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
    fn a_replicated_volume_is_named_as_unsupported() {
        let mut spec = spec();
        assert_eq!(spec.unsupported(), None);
        spec.volumes[0].mode = VolumeMode::Dynamic;
        assert!(spec.unsupported().unwrap().contains("`pgdata`"));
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
