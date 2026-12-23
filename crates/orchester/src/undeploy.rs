use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use types::{ObjectKey, SpacePath};

use crate::ops;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct UndeployArgs {
    #[arg(help = "The name of the deployment to remove: its root space")]
    pub name: SpacePath,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &UndeployArgs, config: &AppConfig) -> anyhow::Result<()> {
    let root = &args.name;
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Deployment(root.clone()),
        |seq, live| {
            ops::ensure_live(root, live)?;
            Ok(Operation::Undeploy {
                root: root.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(root, status, "undeploy")?;
    println!("Undeployed {root}");
    Ok(())
}
