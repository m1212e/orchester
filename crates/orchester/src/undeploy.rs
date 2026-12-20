use clap::Args;

#[derive(Args, Debug)]
pub struct UndeployArgs {
    #[arg(help = "The name of the space or container to remove")]
    pub name: String,
}

pub fn handle(_args: &UndeployArgs) -> anyhow::Result<()> {
    crate::not_implemented("undeploy")
}
