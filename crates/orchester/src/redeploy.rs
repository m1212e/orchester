use clap::Args;
use daemon::control;
use orchester_config::AppConfig;
use state::Operation;
use types::{ObjectKey, SpacePath};

use crate::known_nodes;
use crate::ops;
use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct RedeployArgs {
    #[arg(help = "The name of the deployment to restart: its root space")]
    pub name: SpacePath,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &RedeployArgs, config: &AppConfig) -> anyhow::Result<()> {
    let root = &args.name;
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Deployment(root.clone()),
        |seq, live| {
            ops::ensure_live(root, live)?;
            Ok(Operation::Redeploy {
                root: root.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(root, status, "redeploy")?;

    match restarts(args, config, root).await {
        Some(restarts) => println!("Redeployed {root} (restart {restarts})"),
        None => println!("Redeployed {root}"),
    }
    Ok(())
}

/// The deployment's restart count, as the node that applied the redeploy
/// lists it (the first node that answers, like `ops::submit` picks it).
async fn restarts(args: &RedeployArgs, config: &AppConfig, root: &SpacePath) -> Option<u32> {
    if args.target.local {
        let deployments = control::deployments(&config.control_socket_path())
            .await
            .ok()?;
        return deployments
            .iter()
            .find(|deployment| deployment.root == *root)
            .map(|deployment| deployment.restarts);
    }
    let (_, known) = known_nodes::load_in_use(config).ok()?;
    let table = on_any_node(&args.target, &known, None, |remote| remote.deployments()).ok()?;
    restarts_in(&table, root)
}

/// The RESTARTS column of `root` in a `deployments` table.
fn restarts_in(table: &str, root: &SpacePath) -> Option<u32> {
    table.lines().skip(1).find_map(|line| {
        let columns: Vec<&str> = line.split_whitespace().collect();
        match columns.as_slice() {
            [name, _, _, restarts] if *name == root.as_str() => restarts.parse().ok(),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_restarts_of_a_deployment_from_the_table() {
        let table = "ROOT  VERSION  CONTAINERS  RESTARTS\n\
                     my-app  01020304  2  3\n\
                     my-app-2  05060708  1  7\n";

        assert_eq!(restarts_in(table, &"my-app".parse().unwrap()), Some(3));
        assert_eq!(restarts_in(table, &"my-app-2".parse().unwrap()), Some(7));
        assert_eq!(restarts_in(table, &"other".parse().unwrap()), None);
    }
}
