use clap::{Args, Subcommand};
use daemon::cluster_id::ClusterId;
use daemon::join::{AnyJoinToken, JoinClaims, MAX_TOKEN_VALIDITY};
use daemon::signed::Statement;
use orchester_config::AppConfig;
use std::time::Duration;

use crate::join::Peer;
use crate::known_nodes::{self, KnownNodes};
use crate::root_key::{self, RootKeyArgs};

#[derive(Subcommand, Debug)]
pub enum TokenCommand {
    /// sign a token that lets one node join the cluster, with the root key in the SSH agent or a delegated key with the `join` right.
    Generate {
        #[arg(
            long,
            value_name = "NODE_ID",
            help = "The node the token is for; `orchester id` on the new machine prints its id"
        )]
        node: iroh::PublicKey,
        #[command(flatten)]
        token: TokenArgs,
        #[command(flatten)]
        root_key: RootKeyArgs,
    },
}

/// How a join token is made.
#[derive(Args, Debug)]
#[command(next_help_heading = "Join token")]
pub struct TokenArgs {
    #[arg(
        long,
        default_value = "1h",
        value_parser = parse_validity,
        help = "How long the join token stays valid, e.g. 30m, 2h or 1d, at most 7d"
    )]
    pub expires: Duration,
}

pub(crate) fn parse_validity(text: &str) -> Result<Duration, String> {
    let validity = humantime::parse_duration(text).map_err(|e| e.to_string())?;
    if validity > MAX_TOKEN_VALIDITY {
        return Err("a join token may be valid for at most 7 days".to_owned());
    }
    Ok(validity)
}

pub fn handle(command: &TokenCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        TokenCommand::Generate {
            node,
            token,
            root_key,
        } => generate(*node, token, root_key, config),
    }
}

fn generate(
    node: iroh::PublicKey,
    token_args: &TokenArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let (known, cluster_id) = known_cluster(config)?;
    let token = sign(token_args, root_key, config, cluster_id, node)?.encode()?;

    let peers = known
        .nodes
        .iter()
        .map(Peer::try_from)
        .collect::<anyhow::Result<Vec<_>>>()?;
    let peer_args: String = peers.iter().map(|peer| format!(" --peer {peer}")).collect();
    // A file keeps the token out of shell history and process listings.
    eprintln!(
        "Save the token to a file on the new node and run there:\n\n  orchester join --token-file <file>{peer_args}\n"
    );

    // Only the token on stdout, for scripts.
    println!("{token}");
    Ok(())
}

/// The nodes and the id of the cluster in the cluster file. Fails if no
/// node of a cluster was added to it yet.
pub fn known_cluster(config: &AppConfig) -> anyhow::Result<(KnownNodes, ClusterId)> {
    let (path, known) = known_nodes::load_in_use(config)?;
    let cluster_id = known.cluster_id()?.ok_or_else(|| {
        anyhow::anyhow!(
            "No cluster is known in {}. Run `orchester discover` for a node of the cluster first.",
            path.display()
        )
    })?;
    Ok((known, cluster_id))
}

/// Signs a new join token for one node of the given cluster with the root key
/// in the SSH agent, or with `--token` as a delegated key (D4.8); a
/// delegated key's join token carries the root key from its token file.
pub fn sign(
    token: &TokenArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
    cluster_id: ClusterId,
    node: iroh::PublicKey,
) -> anyhow::Result<AnyJoinToken> {
    let signer = root_key.resolve(config)?;
    let claims = JoinClaims::new(cluster_id, node, token.expires);
    match root_key::sign_statement(&signer, &claims)? {
        Statement::Root(token) => Ok(AnyJoinToken::Root(token)),
        Statement::Endorsed(token) => {
            let path = root_key
                .token
                .as_deref()
                .expect("an endorsed statement comes from --token");
            Ok(AnyJoinToken::Endorsed {
                root_key: root_key::read_token_root(path)?,
                token,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::parse_validity;
    use std::time::Duration;

    #[test]
    fn parse_validity_accepts_up_to_seven_days() {
        assert_eq!(parse_validity("30m"), Ok(Duration::from_secs(30 * 60)));
        assert!(parse_validity("7d").is_ok());
        assert!(parse_validity("8d").is_err());
    }
}
