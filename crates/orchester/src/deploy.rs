use clap::Args;
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct DeployArgs {
    #[arg(help = "The directory with the compose.rhai files to deploy")]
    pub path: PathBuf,
}

pub fn handle(_args: &DeployArgs) -> anyhow::Result<()> {
    crate::not_implemented("deploy")
}
