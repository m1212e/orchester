//! What the network asks of the host: the helper's network requests
//! (D6.2), behind a trait so tests use a fake.

use helper::protocol::{HelperContainerId, PeerPath, WgPeer, WgPrivateKey};
use helper::{HelperRequest, HelperResponse};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use types::BoxFuture;

/// The host's side of the overlay.
pub(crate) trait NetHost: Send + Sync + std::fmt::Debug + 'static {
    /// Creates (or reuses) `orch0` with the node's address.
    fn create_tun(&self, address: Ipv4Addr, prefix_len: u8) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Makes a container's network namespace and veth pair.
    fn container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>>;

    /// Removes what `container_network` made.
    fn delete_container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
    ) -> BoxFuture<'a, anyhow::Result<()>>;

    /// Replaces the isolation rules (D6.5).
    fn apply_firewall(&self, allowed: Allowed) -> BoxFuture<'_, anyhow::Result<()>>;

    /// Creates or updates `orchwg0` with this node's key, port, address
    /// and peers (D6.6).
    fn configure_wireguard(
        &self,
        private_key: [u8; 32],
        port: u16,
        address: Ipv4Addr,
        peers: Vec<WgPeer>,
    ) -> BoxFuture<'_, anyhow::Result<()>>;

    /// `orchwg0`'s peers: key, last handshake (s since the epoch), bytes
    /// received and sent (D6.6).
    fn wireguard_status(&self) -> BoxFuture<'_, anyhow::Result<Vec<WgPeerStatus>>>;

    /// Routes a peer's /24 over `orchwg0` or `orch0` (D6.6).
    fn set_peer_route(&self, subnet: [u8; 3], path: PeerPath) -> BoxFuture<'_, anyhow::Result<()>>;
}

/// A peer of `orchwg0` as the helper reports it: key, last handshake (s
/// since the epoch), bytes received and sent.
pub(crate) type WgPeerStatus = ([u8; 32], Option<u64>, u64, u64);

/// Each local container's address with the addresses that may reach it.
pub(crate) type Allowed =
    std::collections::BTreeMap<Ipv4Addr, std::collections::BTreeSet<Ipv4Addr>>;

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
    fn create_tun(&self, address: Ipv4Addr, prefix_len: u8) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::CreateTun {
                address,
                prefix_len,
            })
            .await
        })
    }

    fn container_network<'a>(
        &'a self,
        id: &'a HelperContainerId,
        address: Ipv4Addr,
        gateway: Ipv4Addr,
    ) -> BoxFuture<'a, anyhow::Result<PathBuf>> {
        Box::pin(async move {
            match self
                .ask(&HelperRequest::ContainerNetwork {
                    id: id.clone(),
                    address,
                    gateway,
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

    fn apply_firewall(&self, allowed: Allowed) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::ApplyFirewall { allowed })
                .await
        })
    }

    fn configure_wireguard(
        &self,
        private_key: [u8; 32],
        port: u16,
        address: Ipv4Addr,
        peers: Vec<WgPeer>,
    ) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::ConfigureWireGuard {
                private_key: WgPrivateKey(private_key),
                port,
                address,
                peers,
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

    fn set_peer_route(&self, subnet: [u8; 3], path: PeerPath) -> BoxFuture<'_, anyhow::Result<()>> {
        Box::pin(async move {
            self.ask_done(&HelperRequest::SetPeerRoute { subnet, path })
                .await
        })
    }
}
