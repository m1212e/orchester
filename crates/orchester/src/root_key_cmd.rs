//! `orchester root-key rotate`: moves the cluster to a new root key
//! (orchester.md §6, D4.7).

use anyhow::Context;
use clap::Subcommand;
use daemon::control;
use daemon::rotation::{RootRotation, RootRotationClaims};
use orchester_config::AppConfig;
use ssh_key::{HashAlg, PublicKey};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::init;
use crate::op::RootState;
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::{self, RootPubkeyArgs, Signer};
use crate::token;

#[derive(Subcommand, Debug)]
pub enum RootKeyCommand {
    /// replace the root key: both keys must be in the SSH agent. The nodes stay members; operations the old key signed stay valid; delegation tokens must be reissued.
    Rotate {
        #[arg(long, help = "The public key file of the new root key")]
        new_pubkey: PathBuf,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootPubkeyArgs,
    },
    /// store a signed root rotation on this node.
    #[command(hide = true)]
    Store {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        #[arg(long, help = "The encoded rotation, or - for stdin")]
        rotation_file: PathBuf,
    },
}

pub async fn handle(command: &RootKeyCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        RootKeyCommand::Rotate {
            new_pubkey,
            target,
            root_key,
        } => rotate(new_pubkey, target, root_key, config).await,
        RootKeyCommand::Store { rotation_file, .. } => {
            let rotation = RootRotation::decode(&read(rotation_file)?)?;
            let sequence = control::rotate_root(&config.control_socket_path(), &rotation).await?;
            println!("{sequence}");
            Ok(())
        }
    }
}

fn read(path: &Path) -> anyhow::Result<String> {
    if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))
}

async fn rotate(
    new_pubkey: &Path,
    target: &TargetArgs,
    root_key: &RootPubkeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let new_key = PublicKey::from(
        init::ensure_ed25519(init::read_pubkey(new_pubkey)?)?
            .key_data()
            .clone(),
    );
    let agent = init::agent_keys()?;
    if !agent.iter().any(|key| key.key_data() == new_key.key_data()) {
        anyhow::bail!("The new root key is not in the SSH agent. Add it with `ssh-add`.");
    }
    let old_key = match &root_key.pubkey {
        Some(path) => PublicKey::from(init::read_pubkey(path)?.key_data().clone()),
        None => {
            let others: Vec<&PublicKey> = agent
                .iter()
                .filter(|key| key.key_data() != new_key.key_data())
                .collect();
            match others.as_slice() {
                [old] => PublicKey::from((*old).key_data().clone()),
                [] => anyhow::bail!("The current root key is not in the SSH agent"),
                _ => anyhow::bail!("Pass --pubkey: the agent holds several keys"),
            }
        }
    };
    if old_key.key_data() == new_key.key_data() {
        anyhow::bail!("The new root key is the current one");
    }
    eprintln!("Using root key {}", init::describe_key(&old_key));

    let sign = |cluster_id, members: Vec<[u8; 32]>, state: RootState| {
        let claims = RootRotationClaims {
            cluster_id,
            sequence: state.sequence + 1,
            new_key: new_key.to_openssh()?,
            members,
            keep: state.keep.iter().map(|hash| hash.0).collect(),
        };
        anyhow::Ok(RootRotation {
            by_old: root_key::sign_as(
                &Signer::Agent {
                    pubkey: old_key.clone(),
                },
                &claims,
            )?,
            by_new: root_key::sign_as(
                &Signer::Agent {
                    pubkey: new_key.clone(),
                },
                &claims,
            )?,
        })
    };

    if target.local {
        let socket = config.control_socket_path();
        let info = control::node_info(&socket).await?;
        let cluster_id = info
            .cluster_id
            .context("This node is not part of a cluster.")?;
        let members = control::nodes(&socket)
            .await?
            .into_iter()
            .map(|node| node.node_id)
            .collect();
        let state = RootState {
            sequence: control::root_sequence(&socket).await?,
            keep: control::root_signed_operations(&socket).await?,
        };
        control::rotate_root(&socket, &sign(cluster_id, members, state)?).await?;
    } else {
        let (known, cluster_id) = token::known_cluster(config)?;
        // The node that answers first gets the rotation.
        let (node, members, state) = on_any_node(target, &known, None, |remote| {
            let members = members_of(&remote.nodes()?)?;
            Ok((remote.target().to_owned(), members, remote.root_state()?))
        })?;
        let rotation = sign(cluster_id, members, state)?;
        Remote::new(&node, &target.remote)?
            .store_rotation(&rotation.encode()?)
            .with_context(|| format!("Could not store the rotation on {node}"))?;
    }

    println!(
        "The root key is now {}. Reissue delegation tokens with keys add.",
        new_key.fingerprint(HashAlg::Sha256)
    );
    Ok(())
}

/// The node ids in the first column of an `orchester nodes` table.
fn members_of(table: &str) -> anyhow::Result<Vec<[u8; 32]>> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .map(|id| {
            id.parse::<iroh::PublicKey>()
                .map(|id| *id.as_bytes())
                .with_context(|| format!("Not a node id: `{id}`"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn members_are_read_from_the_nodes_table() {
        let a = iroh::SecretKey::from_bytes(&[1; 32]).public();
        let b = iroh::SecretKey::from_bytes(&[2; 32]).public();
        let table =
            format!("NODE ID  ADDRESSES  CAPABILITIES\n{a}  10.0.0.1:11204  -\n{b}  -  -\n");

        assert_eq!(
            members_of(&table).unwrap(),
            vec![*a.as_bytes(), *b.as_bytes()]
        );
        assert!(members_of("NODE ID\nnot-an-id\n").is_err());
    }
}
