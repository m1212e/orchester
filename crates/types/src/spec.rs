//! What a `compose.rhai` describes. Optional fields use `#[serde(default)]`;
//! nothing is skipped when serializing, because postcard needs every field.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::SpacePath;

/// A container as written in a `compose.rhai`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerSpec {
    pub image: String,
    #[serde(default = "one")]
    pub replicas: u32,
    #[serde(default)]
    pub volumes: Vec<VolumeSpec>,
    /// Plain strings; a secret is the placeholder `${secret:<name>}`.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: Vec<Port>,
    #[serde(default)]
    pub resources: Option<ResourceHints>,
    #[serde(default)]
    pub pin: Option<Pin>,
    #[serde(default)]
    pub proxy: Option<ProxyConfig>,
    #[serde(default)]
    pub backend: Option<ProxyBackend>,
    /// Overrides the image's command.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// When the node must stay awake for this container (§19).
    #[serde(default)]
    pub power: Option<AwakeWhen>,
    /// What the container may open connections to.
    #[serde(default)]
    pub egress: Egress,
}

/// The most replicas a container can have.
pub const MAX_REPLICAS: u32 = 1000;

impl ContainerSpec {
    /// Checks what the types cannot: the number of replicas and the egress
    /// domains.
    pub fn validate(&self) -> Result<(), String> {
        if self.replicas > MAX_REPLICAS {
            return Err(format!(
                "{} replicas are too many: at most {MAX_REPLICAS}",
                self.replicas
            ));
        }
        self.egress.validate()
    }
}

fn one() -> u32 {
    1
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
    pub name: String,
    pub mount: String,
    pub mode: VolumeMode,
    #[serde(default)]
    pub replicas: Option<u32>,
    /// The directory on the node a static volume mounts (D16).
    #[serde(default)]
    pub host_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum VolumeMode {
    Static,
    Dynamic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Port {
    pub container: u16,
    #[serde(default)]
    pub host: Option<u16>,
    #[serde(default)]
    pub expose: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceHints {
    #[serde(default)]
    pub memory_mb: Option<u64>,
    #[serde(default)]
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
    #[serde(default)]
    pub strategy: LoadBalance,
    #[serde(default)]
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
                mode: VolumeMode::Dynamic,
                replicas: Some(2),
                host_path: Some("/srv/pgdata".to_owned()),
            }],
            env: BTreeMap::from([("POSTGRES_DB".to_owned(), "myapp".to_owned())]),
            ports: vec![Port {
                container: 5432,
                host: None,
                expose: false,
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
