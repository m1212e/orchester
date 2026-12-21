use clap::Args;
use daemon::control;
use orchester_config::AppConfig;
use state::OpHash;
use types::DeploymentInfo;

use crate::known_nodes;
use crate::remote::{TargetArgs, on_any_node};

#[derive(Args, Debug)]
pub struct DeploymentsArgs {
    #[command(flatten)]
    pub target: TargetArgs,
}

pub async fn handle(args: &DeploymentsArgs, config: &AppConfig) -> anyhow::Result<()> {
    if args.target.local {
        let deployments = control::deployments(&config.control_socket_path()).await?;
        print!("{}", render(&deployments));
        return Ok(());
    }

    let (_, known) = known_nodes::load_in_use(config)?;
    let table = on_any_node(&args.target, &known, None, |remote| remote.deployments())?;
    print!("{table}");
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
