//! What the daemon asks the helper, and what it answers. Both enums only
//! grow at the end (a wire format).
//!
//! A connection carries one request, postcard-encoded, ended by the client
//! closing its sending side, like the control socket. Each response is
//! framed as a 4-byte big-endian length and the postcard bytes, so a
//! request can be answered with several responses (`Logs`, D7.3).

use ipnet::Ipv6Net;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
pub use types::PeerPath;
use types::{ContainerStatus, SpacePath};

/// The largest request or response, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperRequest {
    Version,
    PullImage {
        image: String,
    },
    CreateContainer {
        id: HelperContainerId,
        spec: HelperContainerSpec,
    },
    Start {
        id: HelperContainerId,
    },
    /// SIGTERM, then SIGKILL after `timeout_secs`.
    Stop {
        id: HelperContainerId,
        timeout_secs: u32,
    },
    Delete {
        id: HelperContainerId,
    },
    Status {
        id: HelperContainerId,
    },
    /// Answered with a `LogLine` per line of the container's output so
    /// far, then `Done`.
    Logs {
        id: HelperContainerId,
    },
    /// Every container in orchester's namespaces (D8.5).
    List,
    /// Creates (or reuses) the TUN device `orch0`, owned by the daemon's
    /// user, with the node's overlay address (D6.2).
    CreateTun {
        /// The node's address, `.1` of its /24.
        address: Ipv4Addr,
        /// The overlay's prefix length (16).
        prefix_len: u8,
    },
    /// Makes the container's network namespace and veth pair, answered
    /// with `Netns` (D6.2).
    ContainerNetwork {
        id: HelperContainerId,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
    },
    /// Removes what `ContainerNetwork` made (D6.2).
    DeleteContainerNetwork {
        id: HelperContainerId,
    },
    /// Replaces the `inet orchester` nftables table (D6.5): each local
    /// container's address with the addresses that may reach it.
    ApplyFirewall {
        allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
    },
    /// Creates (or reuses) the WireGuard interface `orchwg0` and sets its
    /// key, port, address and peers; peers not listed are removed (D6.6).
    ConfigureWireGuard {
        private_key: WgPrivateKey,
        port: u16,
        /// The node's address, `.1` of its /24.
        address: Ipv4Addr,
        peers: Vec<WgPeer>,
    },
    /// Asks for the handshakes and traffic of `orchwg0`'s peers, answered
    /// with `WireGuardStatus` (D6.6).
    WireGuardStatus,
    /// Routes a peer's /24 over `orchwg0` or `orch0` (D6.6).
    SetPeerRoute {
        subnet: [u8; 3],
        path: PeerPath,
    },
    /// `CreateTun` for both families (D6.9): `address_v6` is the node's
    /// IPv6 address with the cluster's /48.
    CreateTunDual {
        address: Ipv4Addr,
        prefix_len: u8,
        address_v6: Ipv6Net,
    },
    /// `ContainerNetwork` for both families (D6.9).
    ContainerNetworkDual {
        id: HelperContainerId,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
        address_v6: Ipv6Addr,
        gateway_v6: Ipv6Addr,
    },
    /// `ConfigureWireGuard` for both families (D6.9).
    ConfigureWireGuardDual {
        private_key: WgPrivateKey,
        port: u16,
        address: Ipv4Addr,
        peers: Vec<WgPeerDual>,
        address_v6: Ipv6Addr,
    },
    /// `SetPeerRoute` for both families (D6.9).
    SetPeerRouteDual {
        subnet: [u8; 3],
        path: PeerPath,
        subnet_v6: Ipv6Net,
    },
    /// `ApplyFirewall` for both families (D6.9).
    ApplyFirewallDual {
        allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
        allowed_v6: BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
    },
    /// Binds a privileged port and passes the socket (D11.2): answered by
    /// `HelperResponse::Socket` with the file descriptor attached
    /// (`SCM_RIGHTS`). Allowed only for port 53 on an address of `orch0`.
    BindPort {
        address: Ipv4Addr,
        port: u16,
        protocol: Protocol,
    },
    /// Runs `command` in the container's running task and answers with
    /// `Exited` once it ends (D14.4: a container's busy check). At most 10
    /// s; the process is killed after that.
    Exec {
        id: HelperContainerId,
        command: Vec<String>,
    },
    /// Replaces the `inet orchester` nftables table: who may reach each
    /// local container, as in `ApplyFirewallDual`, and what each may reach
    /// outside the overlay. Packets of a container that `egress` does not
    /// name are dropped.
    ApplyIsolation {
        allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
        allowed_v6: BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
        egress: BTreeMap<Ipv4Addr, ContainerEgress>,
    },
    /// Writes a release of orchester-os to the inactive slot (D19.7). The
    /// next restart starts it.
    InstallSystem {
        /// Postcard of [`crate::release::SignedManifest`].
        manifest: Vec<u8>,
        /// The directory with the files the manifest names.
        dir: String,
    },
    /// Asks which system runs, answered with `SystemStatus` (D19.7).
    SystemStatus,
    /// Restarts the machine (D19.7).
    RestartSystem,
    /// `CreateContainer` for a container with volumes or files.
    CreateWithMounts {
        id: HelperContainerId,
        spec: HelperContainerSpec,
        mounts: HelperMounts,
    },
    /// Asks which volumes have data here, answered with `Volumes`.
    ListVolumes,
    /// Deletes the data of the volume `name` of a container for good.
    DeleteVolume {
        id: HelperContainerId,
        name: String,
    },
    /// `ApplyIsolation`, and the ports of the node that lead to containers.
    ApplyIsolationWithPorts {
        allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
        allowed_v6: BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
        egress: BTreeMap<Ipv4Addr, ContainerEgress>,
        published: PublishedPorts,
    },
    /// The last lines of the journal of one of orchester's units or
    /// `kernel`, or of all those units, answered with `SystemLogs` (D19.10).
    SystemLogs {
        unit: Option<String>,
        lines: u32,
    },
    /// Destroys the header of the encrypted `/var` and powers off (D19.10).
    ResetSystem,
    /// Pulls an image with credentials, also into the namespace of `space`,
    /// so that creating a container there needs none.
    PullPrivateImage {
        image: String,
        space: SpacePath,
        credentials: types::RegistryCredentials,
    },
    /// Writes a file of the container's `VolumeSource::Config`.
    WriteConfig {
        id: HelperContainerId,
        file: String,
        contents: String,
    },
    /// Follows the output of a container or runs a command in it. Answered
    /// with a `Socket` that carries the session.
    Session {
        id: HelperContainerId,
        kind: types::SessionKind,
    },
}

/// What a container sees besides its image.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HelperMounts {
    pub volumes: Vec<HelperVolume>,
    /// Path in the container and contents; read-only there.
    pub files: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperVolume {
    pub name: String,
    /// The path in the container.
    pub target: String,
    pub read_only: bool,
    pub source: VolumeSource,
}

/// Where the data of a volume lies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VolumeSource {
    /// In a directory of the helper's, which it makes if it is missing.
    Managed,
    /// In this directory of the node, which root has to have allowed.
    HostPath(String),
    /// A directory with these files, which `WriteConfig` replaces.
    Config(BTreeMap<String, String>),
    /// On a disk with copies on other nodes. It is mounted before the
    /// container is made, and let go of once it is deleted.
    Replicated(ReplicatedSource),
}

/// Where a replicated volume comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicatedSource {
    pub size_bytes: u64,
    /// The daemon's socket for the process that serves the volume.
    pub socket: String,
    /// The daemon's directory for this node's copy.
    pub dir: String,
}

/// A volume with data on this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredVolume {
    pub id: HelperContainerId,
    pub name: String,
    /// When its directory last changed, in Unix milliseconds.
    pub modified_ms: u64,
}

/// What a local container may reach, by its two addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerEgress {
    pub address_v6: Ipv6Addr,
    pub reach: Reach,
}

/// Where a container may open connections to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reach {
    /// Anywhere.
    All,
    /// The overlay, and these addresses outside it.
    Addresses(BTreeSet<IpAddr>),
    /// The overlay.
    Overlay,
    /// Nowhere; it may only answer.
    None,
}

/// The ports of a node that lead to containers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPorts {
    /// The node's own addresses in the overlay.
    pub gateway: Ipv4Addr,
    pub gateway_v6: Ipv6Addr,
    pub ports: Vec<PublishedPort>,
    /// The ports of this node's containers that other nodes may pass
    /// connections on to.
    pub exposed: Vec<ExposedPort>,
}

/// A port of the node and the containers its connections go to, in turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishedPort {
    pub protocol: Protocol,
    pub port: u16,
    pub container_port: u16,
    /// The containers' two addresses.
    pub targets: Vec<(Ipv4Addr, Ipv6Addr)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposedPort {
    pub protocol: Protocol,
    pub address: (Ipv4Addr, Ipv6Addr),
    pub port: u16,
}

/// The transport of a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Protocol {
    Udp,
    /// A listening TCP socket.
    Tcp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperResponse {
    Version {
        version: String,
    },
    Error {
        message: String,
    },
    Done,
    Status {
        status: ContainerStatus,
    },
    LogLine {
        line: String,
    },
    Containers {
        containers: Vec<HelperContainer>,
    },
    /// The path of a container's network namespace (D6.2).
    Netns {
        path: PathBuf,
    },
    /// Per peer of `orchwg0`: its public key, its last handshake (seconds
    /// since the epoch), and the bytes received and sent (D6.6).
    WireGuardStatus {
        peers: Vec<([u8; 32], Option<u64>, u64, u64)>,
    },
    /// The socket `BindPort` asked for travels with this response as an
    /// `SCM_RIGHTS` file descriptor (D11.2).
    Socket,
    /// The exit status of an `Exec` (D14.4).
    Exited {
        code: u32,
    },
    /// What orchester-os says about itself (D19.7).
    SystemStatus {
        version: String,
        /// The version in the other slot.
        other: Option<String>,
        /// The starts of this version are still counted.
        counting: bool,
        tpm: bool,
        secure_boot: bool,
        /// The TPM keeps the key of `/var`.
        encrypted: bool,
    },
    /// The volumes with data on this node.
    Volumes {
        volumes: Vec<StoredVolume>,
    },
    /// Oldest first (D19.10).
    SystemLogs {
        lines: Vec<String>,
    },
}

/// A WireGuard private key. Serialized as its 32 bytes; its `Debug` never
/// shows them, so a logged request does not leak it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WgPrivateKey(pub [u8; 32]);

impl fmt::Debug for WgPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WgPrivateKey(..)")
    }
}

/// A peer of `orchwg0` (D6.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WgPeer {
    pub public_key: [u8; 32],
    /// Where the peer may be reached, the one to use first.
    pub endpoints: Vec<SocketAddr>,
    /// The first three octets of the peer's /24.
    pub subnet: [u8; 3],
}

/// A peer of `orchwg0` with its IPv6 /64 too (D6.9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WgPeerDual {
    pub public_key: [u8; 32],
    pub endpoints: Vec<SocketAddr>,
    pub subnet: [u8; 3],
    pub subnet_v6: Ipv6Net,
}

impl WgPeerDual {
    /// The peer without its IPv6 subnet.
    pub fn v4(&self) -> WgPeer {
        WgPeer {
            public_key: self.public_key,
            endpoints: self.endpoints.clone(),
            subnet: self.subnet,
        }
    }
}

/// A container the helper lists (D8.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperContainer {
    pub id: HelperContainerId,
    pub status: ContainerStatus,
    pub labels: BTreeMap<String, String>,
}

/// A container of a placement: replica `replica` of `name` in `space`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HelperContainerId {
    pub space: SpacePath,
    pub name: String,
    pub replica: u32,
}

/// The containerd namespace of a space.
pub fn namespace_of(space: &SpacePath) -> String {
    format!("orchester-{}", space.as_str().replace('/', "."))
}

impl HelperContainerId {
    /// The containerd namespace of the container's space: `orchester-`
    /// and the space path with `/` turned into `.`.
    pub fn namespace(&self) -> String {
        namespace_of(&self.space)
    }

    /// The id of the container `containerd_id` names in `namespace`, if
    /// they are orchester's.
    pub fn from_containerd(namespace: &str, containerd_id: &str) -> Option<Self> {
        let space = namespace.strip_prefix("orchester-")?.replace('.', "/");
        let (name, replica) = containerd_id.rsplit_once('-')?;
        if !types::is_valid_segment(name) || replica.starts_with('+') {
            return None;
        }
        Some(Self {
            space: space.parse().ok()?,
            name: name.to_owned(),
            replica: replica.parse().ok()?,
        })
    }

    /// The containerd id within the namespace: `<name>-<replica>`.
    pub fn containerd_id(&self) -> String {
        format!("{}-{}", self.name, self.replica)
    }

    /// The path of the container's cgroup, from the root of the cgroups.
    pub fn cgroup(&self) -> String {
        format!("/{}/{}", self.namespace(), self.containerd_id())
    }

    /// A short hash of the id (16 hex digits) that names what the helper
    /// makes for this container on the host, such as its network namespace.
    pub fn hash(&self) -> String {
        let digest = Sha256::digest(format!("{}/{}/{}", self.space, self.name, self.replica));
        digest[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Display for HelperContainerId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.space, self.name, self.replica)
    }
}

/// What a container runs, as the daemon may ask for it. The helper builds
/// the OCI runtime spec from it (`oci::runtime_spec`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HelperContainerSpec {
    pub image: String,
    /// Replaces the image's entrypoint and cmd (`ContainerSpec::command`).
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub memory_mb: Option<u64>,
    pub cpu_millicores: Option<u32>,
    /// Join the network namespace the helper made for this id (D6).
    pub network: bool,
    /// The container's `/etc/resolv.conf` (D11).
    pub resolv_conf: Option<String>,
    /// containerd container labels; keys start with `orchester.`.
    pub labels: BTreeMap<String, String>,
}

/// Checks a container id: a namespace of orchester's own and a name that
/// is one segment of a space path.
pub fn validate_id(id: &HelperContainerId) -> anyhow::Result<()> {
    anyhow::ensure!(
        id.namespace().starts_with("orchester-"),
        "not an orchester namespace"
    );
    anyhow::ensure!(
        types::is_valid_segment(&id.name),
        "{:?} is not a valid container name",
        id.name
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> HelperContainerId {
        HelperContainerId {
            space: "my-app/api".parse().unwrap(),
            name: "web".into(),
            replica: 2,
        }
    }

    #[test]
    fn requests_survive_a_postcard_round_trip() {
        let spec = HelperContainerSpec {
            image: "registry:5000/orchester-test:1".into(),
            command: Some(vec!["busybox".into(), "httpd".into()]),
            env: BTreeMap::from([("A".into(), "b".into())]),
            memory_mb: Some(64),
            cpu_millicores: Some(250),
            network: true,
            resolv_conf: Some("nameserver 10.213.0.1\n".into()),
            labels: BTreeMap::from([("orchester.placement".into(), "x".into())]),
        };
        for request in [
            HelperRequest::Version,
            HelperRequest::PullImage {
                image: spec.image.clone(),
            },
            HelperRequest::CreateContainer { id: id(), spec },
            HelperRequest::Start { id: id() },
            HelperRequest::Stop {
                id: id(),
                timeout_secs: 10,
            },
            HelperRequest::Delete { id: id() },
            HelperRequest::Status { id: id() },
            HelperRequest::Logs { id: id() },
            HelperRequest::List,
            HelperRequest::CreateTun {
                address: Ipv4Addr::new(10, 213, 4, 1),
                prefix_len: 16,
            },
            HelperRequest::ContainerNetwork {
                id: id(),
                address: Ipv4Addr::new(10, 213, 4, 2),
                gateway: Ipv4Addr::new(10, 213, 4, 1),
            },
            HelperRequest::DeleteContainerNetwork { id: id() },
            HelperRequest::ApplyFirewall {
                allowed: BTreeMap::from([(
                    Ipv4Addr::new(10, 213, 4, 2),
                    BTreeSet::from([Ipv4Addr::new(10, 213, 5, 2)]),
                )]),
            },
            HelperRequest::ConfigureWireGuard {
                private_key: WgPrivateKey([7; 32]),
                port: 51820,
                address: Ipv4Addr::new(10, 213, 4, 1),
                peers: vec![WgPeer {
                    public_key: [8; 32],
                    endpoints: vec!["192.168.1.2:51820".parse().unwrap()],
                    subnet: [10, 213, 5],
                }],
            },
            HelperRequest::WireGuardStatus,
            HelperRequest::SetPeerRoute {
                subnet: [10, 213, 5],
                path: PeerPath::WireGuard,
            },
            HelperRequest::CreateTunDual {
                address: Ipv4Addr::new(10, 213, 4, 1),
                prefix_len: 16,
                address_v6: "fd12:3456:789a:4::1/48".parse().unwrap(),
            },
            HelperRequest::ContainerNetworkDual {
                id: id(),
                address: Ipv4Addr::new(10, 213, 4, 2),
                gateway: Ipv4Addr::new(10, 213, 4, 1),
                address_v6: "fd12:3456:789a:4::2".parse().unwrap(),
                gateway_v6: "fd12:3456:789a:4::1".parse().unwrap(),
            },
            HelperRequest::ConfigureWireGuardDual {
                private_key: WgPrivateKey([7; 32]),
                port: 51820,
                address: Ipv4Addr::new(10, 213, 4, 1),
                peers: vec![WgPeerDual {
                    public_key: [8; 32],
                    endpoints: vec!["192.168.1.2:51820".parse().unwrap()],
                    subnet: [10, 213, 5],
                    subnet_v6: "fd12:3456:789a:5::/64".parse().unwrap(),
                }],
                address_v6: "fd12:3456:789a:4::1".parse().unwrap(),
            },
            HelperRequest::SetPeerRouteDual {
                subnet: [10, 213, 5],
                path: PeerPath::Iroh,
                subnet_v6: "fd12:3456:789a:5::/64".parse().unwrap(),
            },
            HelperRequest::ApplyFirewallDual {
                allowed: BTreeMap::new(),
                allowed_v6: BTreeMap::from([(
                    "fd12:3456:789a:4::2".parse().unwrap(),
                    BTreeSet::from(["fd12:3456:789a:5::2".parse().unwrap()]),
                )]),
            },
            HelperRequest::BindPort {
                address: Ipv4Addr::new(10, 213, 4, 1),
                port: 53,
                protocol: Protocol::Tcp,
            },
            HelperRequest::Exec {
                id: id(),
                command: vec!["pgrep".into(), "rsync".into()],
            },
        ] {
            let bytes = postcard::to_allocvec(&request).unwrap();
            assert_eq!(
                postcard::from_bytes::<HelperRequest>(&bytes).unwrap(),
                request
            );
        }
        for response in [
            HelperResponse::Version {
                version: "1.2.3".into(),
            },
            HelperResponse::Error {
                message: "no".into(),
            },
            HelperResponse::Done,
            HelperResponse::Socket,
            HelperResponse::Status {
                status: ContainerStatus::Running,
            },
            HelperResponse::LogLine { line: "hi".into() },
            HelperResponse::Containers {
                containers: vec![HelperContainer {
                    id: id(),
                    status: ContainerStatus::Stopped,
                    labels: BTreeMap::from([("orchester.fencing".into(), "3".into())]),
                }],
            },
            HelperResponse::Netns {
                path: "/run/netns/orchester-0123456789abcdef".into(),
            },
            HelperResponse::WireGuardStatus {
                peers: vec![
                    ([8; 32], Some(1_700_000_000), 10, 20),
                    ([9; 32], None, 0, 0),
                ],
            },
        ] {
            let bytes = postcard::to_allocvec(&response).unwrap();
            assert_eq!(
                postcard::from_bytes::<HelperResponse>(&bytes).unwrap(),
                response
            );
        }
    }
}

#[cfg(test)]
mod id_tests {
    use super::*;

    #[test]
    fn the_namespace_and_containerd_id_come_from_the_id() {
        let id = HelperContainerId {
            space: "my-app/api".parse().unwrap(),
            name: "web".into(),
            replica: 2,
        };
        assert_eq!(id.namespace(), "orchester-my-app.api");
        assert_eq!(id.containerd_id(), "web-2");
        assert_eq!(id.hash().len(), 16);
        assert_eq!(id.to_string(), "my-app/api/web/2");
        assert_eq!(
            HelperContainerId::from_containerd(&id.namespace(), &id.containerd_id()),
            Some(id)
        );
        assert_eq!(HelperContainerId::from_containerd("default", "web-2"), None);
        assert_eq!(
            HelperContainerId::from_containerd("orchester-my-app", "web"),
            None
        );
    }
}
