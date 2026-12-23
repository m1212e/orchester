//! How a node of the cluster is named on the command line and in a seed.

use anyhow::Context;
use iroh::{EndpointAddr, TransportAddr};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A node of the cluster, as `NODE_ID@HOST:PORT`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Peer {
    pub node_id: iroh::PublicKey,
    pub host: String,
    pub port: u16,
}

impl Peer {
    /// Its current addresses, with a host name looked up.
    pub async fn endpoint_addr(&self) -> anyhow::Result<EndpointAddr> {
        let addrs = tokio::net::lookup_host((self.host.as_str(), self.port))
            .await
            .with_context(|| format!("Failed to resolve {}", self.host))?;
        Ok(EndpointAddr::from_parts(
            self.node_id,
            addrs.map(TransportAddr::Ip),
        ))
    }
}

impl FromStr for Peer {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let invalid = || anyhow::anyhow!("Expected NODE_ID@HOST:PORT, got `{text}`");

        let (node_id, address) = text.split_once('@').ok_or_else(invalid)?;
        let (host, port) = address.rsplit_once(':').ok_or_else(invalid)?;
        let host = host.trim_start_matches('[').trim_end_matches(']');

        // The peer ends up in a remote shell command, so only allow what a
        // host name or IP address can contain.
        if host.is_empty()
            || !host
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
        {
            return Err(invalid());
        }

        Ok(Self {
            node_id: node_id
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid node id in `{text}`: {e}"))?,
            host: host.to_owned(),
            port: port.parse().map_err(|_| invalid())?,
        })
    }
}

impl fmt::Display for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "{}@[{}]:{}", self.node_id, self.host, self.port)
        } else {
            write!(f, "{}@{}:{}", self.node_id, self.host, self.port)
        }
    }
}

impl TryFrom<String> for Peer {
    type Error = anyhow::Error;

    fn try_from(text: String) -> anyhow::Result<Self> {
        text.parse()
    }
}

impl From<Peer> for String {
    fn from(peer: Peer) -> Self {
        peer.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::Peer;
    use iroh::SecretKey;

    fn node_id() -> String {
        SecretKey::from_bytes(&[7; 32]).public().to_string()
    }

    #[test]
    fn parses_and_displays_a_host_name() {
        let text = format!("{}@server1:11204", node_id());

        let peer: Peer = text.parse().unwrap();

        assert_eq!(peer.host, "server1");
        assert_eq!(peer.port, 11204);
        assert_eq!(peer.to_string(), text);
    }

    #[test]
    fn parses_and_displays_an_ipv6_address() {
        let text = format!("{}@[::1]:11204", node_id());

        let peer: Peer = text.parse().unwrap();

        assert_eq!(peer.host, "::1");
        assert_eq!(peer.to_string(), text);
    }

    #[test]
    fn rejects_a_missing_port() {
        assert!(format!("{}@server1", node_id()).parse::<Peer>().is_err());
    }

    #[test]
    fn rejects_an_invalid_node_id() {
        assert!("abc@server1:11204".parse::<Peer>().is_err());
    }

    #[test]
    fn rejects_shell_characters_in_the_host() {
        assert!(
            format!("{}@a;rm -rf:11204", node_id())
                .parse::<Peer>()
                .is_err()
        );
    }
}
