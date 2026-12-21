use clap::Args;
use orchester_config::AppConfig;

use crate::known_nodes;
use crate::remote::{Remote, RemoteArgs};

#[derive(Args, Debug)]
pub struct DiscoverArgs {
    #[arg(help = "The machine running the node, as [user@]host; it is reached over SSH")]
    pub target: String,
    #[command(flatten)]
    pub remote: RemoteArgs,
}

pub fn handle(args: &DiscoverArgs, config: &AppConfig) -> anyhow::Result<()> {
    let remote = Remote::new(&args.target, &args.remote)?;
    let info = remote.node_info()?;
    known_nodes::remember(config, &remote, &info)
}
