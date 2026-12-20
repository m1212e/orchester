use clap::Args;

#[derive(Args, Debug)]
pub struct RedeployArgs {
    #[arg(help = "The name of the space or container to deploy again")]
    pub name: String,
}

pub fn handle(_args: &RedeployArgs) -> anyhow::Result<()> {
    crate::not_implemented("redeploy")
}
