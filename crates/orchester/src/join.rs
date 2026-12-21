use anyhow::Context;
use clap::Args;
use daemon::join::{AnyJoinToken, join_cluster};
use db::Db;
use iroh::{EndpointAddr, TransportAddr};
use orchester_config::AppConfig;
use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::init;
use crate::known_nodes::{self, KnownNode};
use crate::remote::{Remote, RemoteArgs};
use crate::root_key::RootKeyArgs;
use crate::token::{self, TokenArgs};

#[derive(Args, Debug)]
pub struct JoinArgs {
    #[arg(
        required_unless_present = "token_file",
        help = "Join another machine to the cluster, as [user@]host, reached over SSH. Without it, this machine joins"
    )]
    pub target: Option<String>,
    // Not a flag value or an environment variable: those end up in shell
    // history and process listings.
    #[arg(
        long,
        conflicts_with = "target",
        help = "A file holding the join token from `orchester token generate` (- reads it from stdin)"
    )]
    pub token_file: Option<PathBuf>,
    #[arg(
        long = "peer",
        value_name = "NODE_ID@HOST:PORT",
        help = "A node of the cluster to join through, as the joining machine reaches it; repeat to try several. Joining over SSH defaults to the nodes in the cluster file"
    )]
    pub peers: Vec<Peer>,
    #[command(flatten)]
    pub token: TokenArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
    #[command(flatten)]
    pub remote: RemoteArgs,
}

pub async fn handle(args: &JoinArgs, config: &AppConfig) -> anyhow::Result<()> {
    match (&args.target, &args.token_file) {
        (Some(target), _) => join_remote(args, target, config),
        (None, Some(path)) => {
            if args.root_key.token.is_some() {
                anyhow::bail!(
                    "--token signs a join token for another machine; this machine joins with --token-file"
                );
            }
            let token =
                AnyJoinToken::decode(&read_token(path)?).context("The join token is not valid")?;
            join_local(&token, &args.peers, config).await
        }
        (None, None) => unreachable!("clap requires a target or a token file"),
    }
}

fn read_token(path: &Path) -> anyhow::Result<String> {
    if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))
}

/// Joins this machine to the cluster through the first peer that accepts
/// the token.
async fn join_local(
    token: &AnyJoinToken,
    peers: &[Peer],
    config: &AppConfig,
) -> anyhow::Result<()> {
    if peers.is_empty() {
        anyhow::bail!("Pass a node of the cluster to join through with --peer NODE_ID@HOST:PORT.");
    }

    let db = Db::open(config)?;
    let mut addrs = Vec::new();
    for peer in peers {
        match peer.endpoint_addr().await {
            Ok(addr) => addrs.push(addr),
            Err(e) => eprintln!("Could not join through {peer}: {e:#}"),
        }
    }
    join_cluster(&db, config, token, &addrs).await?;

    init::finish_setup(db, config)
}

/// Joins another machine over SSH, with a token signed here and the peers
/// from the cluster file.
fn join_remote(args: &JoinArgs, target: &str, config: &AppConfig) -> anyhow::Result<()> {
    let remote = Remote::new(target, &args.remote)?;
    let (known, cluster_id) = token::known_cluster(config)?;

    let peers = if args.peers.is_empty() {
        known
            .nodes
            .iter()
            .map(Peer::try_from)
            .collect::<anyhow::Result<Vec<_>>>()?
    } else {
        args.peers.clone()
    };
    if peers.is_empty() {
        anyhow::bail!("No nodes are known in the cluster file. Pass one with --peer.");
    }

    // The token is bound to the new node, so it is worthless to anyone who
    // gets hold of it on the way.
    let node = remote.node_info()?;
    if node.cluster_id.is_some() {
        anyhow::bail!("{target} is already part of a cluster.");
    }

    let token = token::sign(
        &args.token,
        &args.root_key,
        config,
        cluster_id,
        node.node_id,
    )?;
    let info = remote.join(&token.encode()?, &peers)?;
    known_nodes::remember(config, &remote, &info)
}

/// A node of the cluster, as `NODE_ID@HOST:PORT`.
#[derive(Debug, Clone, PartialEq)]
pub struct Peer {
    node_id: iroh::PublicKey,
    host: String,
    port: u16,
}

impl Peer {
    async fn endpoint_addr(&self) -> anyhow::Result<EndpointAddr> {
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

impl TryFrom<&KnownNode> for Peer {
    type Error = anyhow::Error;

    fn try_from(node: &KnownNode) -> anyhow::Result<Self> {
        Ok(Self {
            node_id: node
                .node_id
                .parse()
                .map_err(|e| anyhow::anyhow!("Invalid node id `{}`: {e}", node.node_id))?,
            host: node.host.clone(),
            port: node.iroh_port,
        })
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
