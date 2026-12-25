use anyhow::Context;
use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use std::path::{Path, PathBuf};
use types::{Container, ObjectKey, SpacePath};

use crate::connection::Connection;
use crate::node_api::NodeApi;
use crate::ops;
use crate::remote::TargetArgs;
use crate::rollout::{self, WaitArgs};
use crate::root_key::{RootKeyArgs, SigningKey};

#[derive(Args, Debug)]
pub struct DeployArgs {
    #[arg(help = "The directory with the compose.rhai files to deploy")]
    pub path: PathBuf,
    /// Show what would change, and change nothing
    #[arg(long, conflicts_with_all = ["detach", "timeout"])]
    pub dry_run: bool,
    #[command(flatten)]
    pub wait: WaitArgs,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &DeployArgs, config: &AppConfig) -> anyhow::Result<()> {
    let containers = evaluate(&args.path).context("Not deployed")?;
    let root = root_of(&args.path)?;

    if args.dry_run {
        let connection = Connection::open(&args.target, &args.root_key, config).await?;
        let shown = announce(&connection, &root, &containers).await;
        connection.close().await;
        return shown;
    }
    let signer = args.root_key.resolve(config)?;
    let connection = Connection::open_as(&args.target, Some(&signer), config).await?;
    let deployed = deploy(args, &connection, &signer, &root, containers).await;
    connection.close().await;
    deployed
}

async fn deploy(
    args: &DeployArgs,
    node: &Connection,
    signer: &SigningKey,
    root: &SpacePath,
    containers: Vec<Container>,
) -> anyhow::Result<()> {
    announce(node, root, &containers).await?;
    let object = ObjectKey::Deployment(root.clone());
    let (hash, status) = ops::submit_on(node, signer, object, |seq, _| {
        Ok(Operation::Deploy {
            root: root.clone(),
            containers: containers.clone(),
            seq,
        })
    })
    .await?;

    ops::expect_applied(root, status, "deployment")?;
    let version = hash.to_string();
    println!("Deployed {root} (version {})", &version[..8]);
    if args.wait.detach {
        return Ok(());
    }
    rollout::follow(node, root, args.wait.timeout).await
}

/// Prints what a deployment of `containers` changes.
async fn announce(
    node: &Connection,
    root: &SpacePath,
    containers: &[Container],
) -> anyhow::Result<()> {
    let deployments = node.deployments().await?;
    let deployed = deployments
        .iter()
        .find(|deployment| deployment.root == *root)
        .map_or(&[][..], |deployment| &deployment.containers);
    let changes = rollout::changes(deployed, containers)?;
    if changes.is_empty() {
        println!("{root} is already deployed like this");
    }
    for change in changes {
        println!("{change}");
    }
    let nodes = node.node_status().await?.len();
    for warning in rollout::warnings(containers, nodes) {
        eprintln!("Warning: {warning}");
    }
    Ok(())
}

/// The containers the compose files under `path` describe. What is wrong
/// with the files goes to stderr.
pub(crate) fn evaluate(path: &Path) -> anyhow::Result<Vec<Container>> {
    compose::evaluate(path).map_err(|errors| {
        for error in &errors {
            eprintln!("{error}");
        }
        anyhow::anyhow!("{} errors in {}", errors.len(), path.display())
    })
}

/// The root space: the directory's name, as `compose::evaluate` takes it.
fn root_of(path: &Path) -> anyhow::Result<SpacePath> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let name = path
        .file_name()
        .with_context(|| format!("{} has no name", path.display()))?;
    Ok(name.to_string_lossy().parse()?)
}
