use clap::Args;
use orchester_config::AppConfig;
use state::OpHash;
use types::DeploymentInfo;

use crate::connection::Connection;
use crate::node_api::NodeApi;
use crate::output;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct DeploymentsArgs {
    #[arg(long, help = output::JSON_HELP)]
    pub json: bool,
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &DeploymentsArgs, config: &AppConfig) -> anyhow::Result<()> {
    let connection = Connection::open(&args.target, &args.root_key, config).await?;
    let deployments = connection.deployments().await;
    connection.close().await;
    let deployments = deployments?;
    if args.json {
        let rows: Vec<_> = deployments
            .iter()
            .map(|deployment| {
                let containers = deployment.containers.iter();
                serde_json::json!({
                    "root": deployment.root,
                    "version": OpHash(deployment.version).to_string(),
                    "restarts": deployment.restarts,
                    "containers": containers.map(|c| c.path().to_string()).collect::<Vec<_>>(),
                })
            })
            .collect();
        return output::json(&rows);
    }
    print!("{}", render(&deployments));
    Ok(())
}

/// The deployments as a table, sorted by root.
fn render(deployments: &[DeploymentInfo]) -> String {
    let mut rows: Vec<&DeploymentInfo> = deployments.iter().collect();
    rows.sort_by(|a, b| a.root.cmp(&b.root));

    let mut table = format!(
        "{:<32}  {:<8}  {:>10}  RESTARTS\n",
        "ROOT", "VERSION", "CONTAINERS"
    );
    for deployment in rows {
        let version = OpHash(deployment.version).to_string();
        table.push_str(&format!(
            "{:<32}  {:<8}  {:>10}  {}\n",
            deployment.root,
            &version[..8],
            deployment.containers.len(),
            deployment.restarts
        ));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deployment(root: &str, version: u8, restarts: u32) -> DeploymentInfo {
        DeploymentInfo {
            root: root.parse().unwrap(),
            version: [version; 32],
            containers: Vec::new(),
            restarts,
        }
    }

    #[test]
    fn render_lists_deployments_sorted_by_root() {
        let table = render(&[deployment("zeta", 0xab, 2), deployment("alpha", 0x01, 0)]);
        let lines: Vec<&str> = table.lines().collect();

        assert_eq!(lines.len(), 3);
        let header: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(header, ["ROOT", "VERSION", "CONTAINERS", "RESTARTS"]);
        assert_eq!(
            lines[1].split_whitespace().collect::<Vec<_>>(),
            ["alpha", "01010101", "0", "0"]
        );
        assert_eq!(
            lines[2].split_whitespace().collect::<Vec<_>>(),
            ["zeta", "abababab", "0", "2"]
        );
    }

    #[test]
    fn render_without_deployments_is_only_the_header() {
        assert_eq!(render(&[]).lines().count(), 1);
    }
}
