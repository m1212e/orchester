use anyhow::Context;
use clap::Args;
use daemon::join::{AnyJoinToken, join_cluster};
pub use daemon::peer::Peer;
use db::Db;
use orchester_config::AppConfig;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::init;
use crate::install::{self, InstallArgs};
use crate::known_nodes::{self, KnownNode};
use crate::node_user;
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
        // `node_user` passes it on again.
        overrides_with = "token_file",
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
    #[command(flatten)]
    pub install: InstallArgs,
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
            let text = read_token(path)?;
            if let Some(user) = node_user::instead_of_root()? {
                return user.run_again(&["--token-file", "-"], &text);
            }
            let token = AnyJoinToken::decode(&text).context("The join token is not valid")?;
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

    install::ensure(&remote, &args.install)?;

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

impl TryFrom<&KnownNode> for Peer {
    type Error = anyhow::Error;

    fn try_from(node: &KnownNode) -> anyhow::Result<Self> {
        let node_id = node
            .node_id
            .parse()
            .map_err(|e| anyhow::anyhow!("Invalid node id `{}`: {e}", node.node_id))?;
        Ok(Self {
            node_id,
            host: node.host.clone(),
            port: node.iroh_port,
        })
    }
}
