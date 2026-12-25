//! What the network asks of the host: the helper's network requests
//! (D6.2), behind a trait so tests use a fake. The daemon sends only the
//! `…Dual` requests, which carry the IPv6 counterparts too (D6.9).

use helper::protocol::{HelperContainerId, PeerPath, PublishedPorts, WgPeerDual, WgPrivateKey};
use helper::{HelperRequest, HelperResponse};
use ipnet::Ipv6Net;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use types::BoxFuture;

/// The host's side of the overlay.
pub(crate) trait NetHost: Send + Sync + std::fmt::Debug + 'static {
    /// Creates (or reuses) `orch0` with the node's addresses.
    fn create_tun(
        &self,
        address: Ipv4Addr,
        prefix_len: u8,
        address_v6: Ipv6Net,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Makes a container's network namespace and veth pair.
    fn container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
        address_v6: Ipv6Addr,
        gateway_v6: Ipv6Addr,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>>;

    /// Removes what `container_network` made.
    fn delete_container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
    ) -> BoxFuture<'a, anyhow::Result<()>>;

    /// Replaces the isolation rules (D6.5) and what each local container
    /// may reach outside the overlay.
    fn apply_isolation(&self, rules: Rules) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Creates or updates `orchwg0` with this node's key, port, addresses
    /// and peers (D6.6).
    fn configure_wireguard(
        &self,
        private_key: [u8; 32],
        port: u16,
        address: Ipv4Addr,
        address_v6: Ipv6Addr,
        peers: Vec<WgPeerDual>,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// `orchwg0`'s peers: key, last handshake (s since the epoch), bytes
    /// received and sent (D6.6).
    fn wireguard_status(&self) -> BoxFuture<'_, anyhow::Result<Vec<WgPeerStatus>>>;

    /// Routes a peer's /24 and /64 over `orchwg0` or `orch0` (D6.6).
    fn set_peer_route(
        &self,
        subnet: [u8; 3],
        subnet_v6: Ipv6Net,
        path: PeerPath,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// A socket the helper bound for this node: port 53 on its address
    /// (D11.2).
    fn bind_port(
        &self,
        address: Ipv4Addr,
        port: u16,
        protocol: helper::protocol::Protocol,
    ) -> BoxFuture<'_, anyhow::Result<std::os::fd::OwnedFd>>;
}

/// A peer of `orchwg0` as the helper reports it: key, last handshake (s
/// since the epoch), bytes received and sent.
pub(crate) type WgPeerStatus = ([u8; 32], Option<u64>, u64, u64);

/// Each local container's address with the addresses that may reach it.
pub(crate) type Allowed =
    std::collections::BTreeMap<Ipv4Addr, std::collections::BTreeSet<Ipv4Addr>>;

/// [`Allowed`] for the containers' IPv6 addresses (D6.9).
pub(crate) type AllowedV6 =
    std::collections::BTreeMap<Ipv6Addr, std::collections::BTreeSet<Ipv6Addr>>;

/// What each local container may reach outside the overlay.
pub(crate) type EgressRules =
    std::collections::BTreeMap<Ipv4Addr, helper::protocol::ContainerEgress>;

/// The rules for this node's containers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Rules {
    pub(crate) allowed: Allowed,
    pub(crate) allowed_v6: AllowedV6,
    pub(crate) egress: EgressRules,
    pub(crate) published: Option<PublishedPorts>,
}

/// [`NetHost`] by way of the helper listening on `socket`.
#[derive(Debug, Clone)]
pub(crate) struct HelperNet {
    socket: PathBuf,
}

impl HelperNet {
    pub(crate) fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
        }
    }

    async fn ask(&self, request: &HelperRequest) -> anyhow::Result<HelperResponse> {
        match helper::request(&self.socket, request).await? {
            HelperResponse::Error { message } => Err(anyhow::anyhow!(message)),
            response => Ok(response),
        }
    }

    async fn ask_done(&self, request: &HelperRequest) -> anyhow::Result<()> {
        match self.ask(request).await? {
            HelperResponse::Done => Ok(()),
            other => anyhow::bail!("the helper answered {other:?}"),
        }
    }
}

impl NetHost for HelperNet {
    fn create_tun(
        &self,
        address: Ipv4Addr,
        prefix_len: u8,
        address_v6: Ipv6Net,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::CreateTunDual {
                address,
                prefix_len,
                address_v6,
            })
            .await
        })
    }

    fn container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
        address_v6: Ipv6Addr,
        gateway_v6: Ipv6Addr,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>> {
        Box::pin(async move {
            match self
                .ask(&HelperRequest::ContainerNetworkDual {
                    id: id.clone(),
                    address,
                    gateway,
                    address_v6,
                    gateway_v6,
                })
                .await?
            {
                HelperResponse::Netns { path } => Ok(path),
                other => anyhow::bail!("the helper answered {other:?}"),
            }
        })
    }

    fn delete_container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::DeleteContainerNetwork { id: id.clone() })
                .await
        })
    }

    fn apply_isolation(&self, rules: Rules) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            let Rules {
                allowed,
                allowed_v6,
                egress,
                published,
            } = rules;
            // A helper of an earlier version knows only the second.
            self.ask_done(&match published {
                Some(published) => HelperRequest::ApplyIsolationWithPorts {
                    allowed,
                    allowed_v6,
                    egress,
                    published,
                },
                None => HelperRequest::ApplyIsolation {
                    allowed,
                    allowed_v6,
                    egress,
                },
            })
            .await
        })
    }

    fn configure_wireguard(
        &self,
        private_key: [u8; 32],
        port: u16,
        address: Ipv4Addr,
        address_v6: Ipv6Addr,
        peers: Vec<WgPeerDual>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::ConfigureWireGuardDual {
                private_key: WgPrivateKey(private_key),
                port,
                address,
                peers,
                address_v6,
            })
            .await
        })
    }

    fn wireguard_status(&self) -> BoxFuture<'_, anyhow::Result<Vec<WgPeerStatus>>> {
        Box::pin(async move {
            match self.ask(&HelperRequest::WireGuardStatus).await? {
                HelperResponse::WireGuardStatus { peers } => Ok(peers),
                other => anyhow::bail!("the helper answered {other:?}"),
            }
        })
    }

    fn set_peer_route(
        &self,
        subnet: [u8; 3],
        subnet_v6: Ipv6Net,
        path: PeerPath,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::SetPeerRouteDual {
                subnet,
                path,
                subnet_v6,
            })
            .await
        })
    }

    fn bind_port(
        &self,
        address: Ipv4Addr,
        port: u16,
        protocol: helper::protocol::Protocol,
    ) -> BoxFuture<'_, anyhow::Result<std::os::fd::OwnedFd>> {
        Box::pin(helper::client::bind_port(
            &self.socket,
            address,
            port,
            protocol,
        ))
    }
}
