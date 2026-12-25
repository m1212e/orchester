use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use types::{ObjectKey, SpacePath};

use crate::connection::Connection;
use crate::node_api::NodeApi;
use crate::ops;
use crate::remote::TargetArgs;
use crate::rollout::{self, WaitArgs};
use crate::root_key::{RootKeyArgs, SigningKey};

#[derive(Args, Debug)]
pub struct RedeployArgs {
    #[arg(help = "The name of the deployment to restart: its root space")]
    pub name: SpacePath,
    #[command(flatten)]
    pub wait: WaitArgs,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &RedeployArgs, config: &AppConfig) -> anyhow::Result<()> {
    let signer = args.root_key.resolve(config)?;
    let connection = Connection::open_as(&args.target, Some(&signer), config).await?;
    let redeployed = redeploy(args, &connection, &signer).await;
    connection.close().await;
    redeployed
}

async fn redeploy(
    args: &RedeployArgs,
    node: &Connection,
    signer: &SigningKey,
) -> anyhow::Result<()> {
    let root = &args.name;
    let object = ObjectKey::Deployment(root.clone());
    let (_, status) = ops::submit_on(node, signer, object, |seq, live| {
        ops::ensure_live(root, live)?;
        Ok(Operation::Redeploy {
            root: root.clone(),
            seq,
        })
    })
    .await?;
    ops::expect_applied(root, status, "redeploy")?;

    match restarts(node, root).await {
        Some(restarts) => println!("Redeployed {root} (restart {restarts})"),
        None => println!("Redeployed {root}"),
    }
    if args.wait.detach {
        return Ok(());
    }
    rollout::follow(node, root, args.wait.timeout).await
}

/// The deployment's restart count, as the node lists it.
async fn restarts(node: &Connection, root: &SpacePath) -> Option<u32> {
    let deployments = node.deployments().await.ok()?;
    let deployment = deployments.iter().find(|d| d.root == *root)?;
    Some(deployment.restarts)
}
