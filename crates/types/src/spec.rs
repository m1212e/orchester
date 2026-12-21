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
