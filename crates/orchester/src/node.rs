mod upkeep;

use anyhow::Context;
use clap::{Args, Subcommand};
use daemon::cluster_id::ClusterId;
use daemon::control;
use daemon::removal::{AnyRemoval, RemovalClaims, RemovalClaimsV2};
use orchester_config::AppConfig;
use state::Operation;
use std::io::Read;
use std::path::{Path, PathBuf};
use types::{NodeState, ObjectKey};

use crate::iroh_client;
use crate::known_nodes::KnownNodes;
use crate::node_api::NodeApi;
use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::{self, RootKeyArgs, SigningKey};
use crate::token;

#[derive(Subcommand, Debug)]
pub enum NodeCommand {
    /// remove a node from the cluster, signed with the root key in the SSH agent or a delegated key with the `remove-node` right. It loses its connections right away and cannot join again with its current node id.
    Remove {
        #[command(flatten)]
        remove_args: RemoveArgs,
    },
    /// list the machines that started from a node image and wait for approval.
    Pending {
        #[command(flatten)]
        target: TargetArgs,
        /// Signs the session with --iroh.
        #[command(flatten)]
        root_key: RootKeyArgs,
    },
    /// make a waiting machine a member, signed with the root key or a delegated key with the `join` right.
    Approve {
        #[arg(
            value_name = "NAME|NODE_ID",
            help = "The machine's name, or the first 8 or more characters of its node id"
        )]
        node: String,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootKeyArgs,
    },
    /// move the containers off a node, and keep new ones away from it.
    Drain {
        #[arg(value_name = "NODE_ID", help = "The id of the node to drain")]
        node_id: iroh::PublicKey,
        #[arg(long, help = "Let the node take containers again")]
        cancel: bool,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootKeyArgs,
    },
    /// wake a sleeping node: the members on its subnet send it a Wake-on-LAN packet.
    Wake {
        #[arg(value_name = "NODE_ID", help = "The id of the node to wake")]
        node_id: iroh::PublicKey,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootKeyArgs,
    },
    /// put a node to sleep now, if its power policy lets it; signed with the root key or a key with the `nodes` right.
    Sleep {
        #[arg(value_name = "NODE_ID", help = "The id of the node to put to sleep")]
        node_id: iroh::PublicKey,
        #[arg(
            long,
            help = "Sleep even while containers hold the node (never during its own work)"
        )]
        force: bool,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootKeyArgs,
        // How a request signed on the admin's machine reaches the node over SSH.
        #[arg(long, hide = true, requires = "local")]
        statement_file: Option<PathBuf>,
    },
    /// show the last lines of a node's own journal, for one that nobody can log in to; needs the `nodes` right.
    Journal {
        #[command(flatten)]
        args: upkeep::JournalArgs,
    },
    /// remove a node that runs orchester-os from the cluster and make it destroy its data and power off.
    Reset {
        #[command(flatten)]
        args: upkeep::ResetArgs,
    },
    /// keep new containers away from a node, without moving the ones it runs.
    Cordon {
        #[arg(value_name = "NODE_ID", help = "The id of the node to cordon")]
        node_id: iroh::PublicKey,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootKeyArgs,
    },
}

#[derive(Args, Debug)]
pub struct RemoveArgs {
    #[arg(value_name = "NODE_ID", help = "The id of the node to remove")]
    pub node_id: iroh::PublicKey,
    #[command(flatten)]
    pub target: TargetArgs,
    // How a removal signed on the admin's machine reaches the node over SSH.
    #[arg(long, hide = true, requires = "local")]
    pub removal_file: Option<PathBuf>,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
    #[arg(
        long,
        help = "After the removal, start a new generation of the secrets key that the removed node cannot read"
    )]
    pub rotate_secrets_key: bool,
}

pub async fn handle(command: &NodeCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        NodeCommand::Remove { remove_args } => remove(remove_args, config).await,
        NodeCommand::Journal { args } => upkeep::journal(args, config).await,
        NodeCommand::Reset { args } => {
            if upkeep::announce_reset(args, config).await? {
                remove(&args.remove, config).await?;
                println!("The node destroys its data and powers itself off");
            }
            Ok(())
        }
        NodeCommand::Pending { target, root_key } => {
            crate::approve::pending(target, root_key, config).await
        }
        NodeCommand::Approve {
            node,
            target,
            root_key,
        } => crate::approve::approve(node, target, root_key, config).await,
        NodeCommand::Drain {
            node_id,
            cancel,
            target,
            root_key,
        } => {
            let state = if *cancel {
                NodeState::Active
            } else {
                NodeState::Draining
            };
            set_state(*node_id, state, target, root_key, config).await
        }
        NodeCommand::Cordon {
            node_id,
            target,
            root_key,
        } => set_state(*node_id, NodeState::Cordoned, target, root_key, config).await,
        NodeCommand::Wake {
            node_id,
            target,
            root_key,
        } => wake(*node_id, target, root_key, config).await,
        NodeCommand::Sleep {
            node_id,
            force,
            target,
            root_key,
            statement_file,
        } => {
            sleep(
                *node_id,
                *force,
                target,
                root_key,
                statement_file.as_deref(),
                config,
            )
            .await
        }
    }
}

async fn remove(remove_args: &RemoveArgs, config: &AppConfig) -> anyhow::Result<()> {
    if remove_args.target.local {
        remove_local(remove_args, config).await?;
    } else if remove_args.target.iroh {
        remove_over_iroh(remove_args, config).await?;
    } else {
        remove_remote(remove_args, config)?;
    }
    // The plumbing an admin's machine runs over SSH leaves the
    // secrets key to the admin's machine.
    if remove_args.removal_file.is_some() {
        return Ok(());
    }
    let signer = remove_args.root_key.resolve(config)?;
    crate::secrets::after_removal(
        &remove_args.node_id,
        remove_args.rotate_secrets_key,
        &remove_args.target,
        config,
        &signer,
    )
    .await
}

/// Asks a node to wake `node_id` (D14.5).
async fn wake(
    node_id: iroh::PublicKey,
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    if target.local {
        crate::node_api::ControlSocket(config.control_socket_path())
            .wake_node(*node_id.as_bytes())
            .await?;
    } else {
        let (_, known) = crate::known_nodes::load_in_use(config)?;
        let except = node_id.to_string();
        if target.iroh {
            let signer = root_key.resolve(config)?;
            let client = iroh_client::connect_any(config, &known, Some(&except), &signer).await?;
            let woken = client.wake_node(*node_id.as_bytes()).await;
            client.close().await;
            woken?;
        } else {
            on_any_node(target, &known, Some(&except), |remote| {
                remote.wake_node(&node_id)
            })?;
        }
    }
    println!("Sent a wake to node {node_id}");
    Ok(())
}

/// Signs a sleep request for `node_id` and hands it to a node, which
/// passes it on (D14.5).
async fn sleep(
    node_id: iroh::PublicKey,
    force: bool,
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    statement_file: Option<&Path>,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let sign = |cluster_id| -> anyhow::Result<Vec<u8>> {
        let signer = root_key.resolve(config)?;
        let claims = daemon::signed::SleepClaims {
            cluster_id,
            node: *node_id.as_bytes(),
            force,
            expires_at: now_secs() + 60,
        };
        Ok(postcard::to_stdvec(&root_key::sign_statement(
            &signer, &claims,
        )?)?)
    };
    if target.local {
        let socket = config.control_socket_path();
        let statement = match statement_file {
            Some(path) => crate::op::decode_hex(&read_removal(path)?, "sleep request")?,
            None => {
                let cluster_id = control::node_info(&socket)
                    .await
                    .context("Could not reach the daemon on this machine")?
                    .cluster_id
                    .ok_or_else(|| anyhow::anyhow!("This node is not part of a cluster."))?;
                sign(cluster_id)?
            }
        };
        crate::node_api::ControlSocket(socket)
            .sleep_node(statement)
            .await?;
        if statement_file.is_some() {
            return Ok(());
        }
    } else {
        let (known, cluster_id) = token::known_cluster(config)?;
        let statement = sign(cluster_id)?;
        if target.iroh {
            let signer = root_key.resolve(config)?;
            let client = iroh_client::connect_any(config, &known, None, &signer).await?;
            let sent = client.sleep_node(statement).await;
            client.close().await;
            sent?;
        } else {
            let encoded = crate::op::encode_hex(&statement);
            on_any_node(target, &known, None, |remote| {
                remote.sleep_node(&node_id, &encoded)
            })?;
        }
    }
    println!("Asked node {node_id} to sleep; it sleeps if its power policy lets it");
    Ok(())
}

pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Cordons or drains a node, or lets it take containers again (D8.8).
async fn set_state(
    node_id: iroh::PublicKey,
    state: NodeState,
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let node = *node_id.as_bytes();
    let (_, status) = crate::ops::submit(
        target,
        config,
        root_key,
        ObjectKey::NodeState(node),
        |seq, _| Ok(Operation::SetNodeState { node, state, seq }),
    )
    .await?;
    crate::ops::expect_applied(&node_id, status, "change of the node's state")?;
    match state {
        NodeState::Active => println!("Node {node_id} takes containers again"),
        NodeState::Cordoned => println!("Cordoned node {node_id}"),
        NodeState::Draining => println!("Draining node {node_id}"),
    }
    Ok(())
}

/// Removes the node through the daemon on this machine.
async fn remove_local(args: &RemoveArgs, config: &AppConfig) -> anyhow::Result<()> {
    let socket_path = config.control_socket_path();
    let removal = match &args.removal_file {
        Some(path) => AnyRemoval::decode(&read_removal(path)?)?,
        None => {
            let info = control::node_info(&socket_path)
                .await
                .context("Could not reach the daemon on this machine")?;
            let cluster_id = info
                .cluster_id
                .ok_or_else(|| anyhow::anyhow!("This node is not part of a cluster."))?;
            sign_removal(&args.root_key, config, cluster_id, args.node_id)?
        }
    };

    let removed = control::remove_node_any(&socket_path, &removal)
        .await
        .context("Could not remove the node through the daemon on this machine")?;
    if removed != args.node_id {
        anyhow::bail!(
            "The removal was for node {removed}, not for node {}",
            args.node_id
        );
    }
    println!("Removed node {removed} from the cluster");
    Ok(())
}

fn read_removal(path: &Path) -> anyhow::Result<String> {
    if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))
}

/// Removes the node through another node of the cluster, reached over SSH,
/// and forgets it in the cluster file.
fn remove_remote(args: &RemoveArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (mut known, cluster_id) = token::known_cluster(config)?;
    let node_id = args.node_id.to_string();

    let removal = sign_removal(&args.root_key, config, cluster_id, args.node_id)?.encode()?;

    on_any_node(&args.target, &known, Some(&node_id), |remote| {
        remote.remove_node(&args.node_id, &removal)
    })
    .with_context(|| format!("Could not remove node {node_id}"))?;

    println!("Removed node {node_id} from the cluster");
    forget(&mut known, &node_id, config)
}

/// Removes the node through another node of the cluster, reached over iroh
/// (D0.2), and forgets it in the cluster file.
async fn remove_over_iroh(args: &RemoveArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (mut known, cluster_id) = token::known_cluster(config)?;
    let node_id = args.node_id.to_string();
    let signer = args.root_key.resolve(config)?;
    let removal = sign_removal_as(&signer, cluster_id, args.node_id)?;

    let client = iroh_client::connect_any(config, &known, Some(&node_id), &signer).await?;
    let removed = client.remove_node(&removal).await;
    client.close().await;
    let removed = removed.with_context(|| format!("Could not remove node {node_id}"))?;
    if removed != args.node_id {
        anyhow::bail!("The removal was for node {removed}, not for node {node_id}");
    }

    println!("Removed node {node_id} from the cluster");
    forget(&mut known, &node_id, config)
}

fn forget(known: &mut KnownNodes, node_id: &str, config: &AppConfig) -> anyhow::Result<()> {
    if known.remove(node_id) {
        let path = config.cluster_file_path();
        known.save(&path)?;
        println!("Removed it from {}", path.display());
    }
    Ok(())
}

/// Signs a removal with the root key, as `RemovalClaims`, or with `--token`
/// as a delegated key, as `RemovalClaimsV2` (D4.8).
fn sign_removal(
    args: &RootKeyArgs,
    config: &AppConfig,
    cluster_id: ClusterId,
    node_id: iroh::PublicKey,
) -> anyhow::Result<AnyRemoval> {
    sign_removal_as(&args.resolve(config)?, cluster_id, node_id)
}

fn sign_removal_as(
    signer: &SigningKey,
    cluster_id: ClusterId,
    node_id: iroh::PublicKey,
) -> anyhow::Result<AnyRemoval> {
    if signer.token.is_empty() {
        let claims = RemovalClaims::new(cluster_id, node_id);
        return Ok(AnyRemoval::Root(root_key::sign_as(
            &signer.signer,
            &claims,
        )?));
    }
    let claims = RemovalClaimsV2::new(cluster_id, node_id);
    match root_key::sign_statement(signer, &claims)? {
        daemon::signed::Statement::Endorsed(removal) => Ok(AnyRemoval::Endorsed(removal)),
        daemon::signed::Statement::Root(_) => unreachable!("signed with a token"),
    }
}

#[cfg(test)]
mod tests {
    use crate::approve::choose;
    use types::PendingEntry;

    fn waiting(id: u8, name: &str, conflict: bool) -> PendingEntry {
        PendingEntry {
            node_id: [id; 32],
            name: name.to_owned(),
            enrol_key: [id; 32],
            since: 0,
            expires_at: 60,
            conflict,
            statement: Vec::new(),
            proof: Vec::new(),
        }
    }

    #[test]
    fn approve_refuses_an_ambiguous_name() {
        let entries = [
            waiting(1, "web1", false),
            waiting(2, "web2", false),
            waiting(3, "web2", false),
        ];
        let error = |machine: &str| choose(&entries, machine).unwrap_err().to_string();

        assert_eq!(choose(&entries, "web1").unwrap(), &entries[0]);
        assert_eq!(choose(&entries, "03030303").unwrap(), &entries[2]);
        let ambiguous = error("web2");
        assert!(ambiguous.contains("Several machines"), "{ambiguous}");
        assert!(ambiguous.contains(&"02".repeat(32)) && ambiguous.contains(&"03".repeat(32)));
        assert!(error("web3").contains("No machine `web3` waits"));
        // Too short to name a node by.
        assert!(error("0303030").contains("No machine"));
    }

    #[test]
    fn approve_refuses_a_conflict() {
        let entries = [waiting(1, "web1", true), waiting(2, "web1", true)];
        for machine in ["web1", "01010101"] {
            let error = choose(&entries, machine).unwrap_err().to_string();
            assert!(error.contains("Two machines used the image"), "{error}");
        }
    }
}
