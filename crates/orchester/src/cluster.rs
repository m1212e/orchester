use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub enum ClusterCommand {
    /// upgrade the orchester binary on all nodes, one at a time.
    Upgrade(UpgradeArgs),
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
pub struct UpgradeArgs {
    #[arg(long, help = "The version to upgrade to")]
    pub version: Option<String>,
    #[arg(long, help = "Show how far the upgrade is")]
    pub status: bool,
    #[arg(long, help = "Go back to the previous version")]
    pub rollback: bool,
}

pub fn handle(command: &ClusterCommand) -> anyhow::Result<()> {
    match command {
        ClusterCommand::Upgrade(_) => crate::not_implemented("cluster upgrade"),
    }
}
