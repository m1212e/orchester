use clap::Args;

#[derive(Args, Debug)]
pub struct LogsArgs {
    #[arg(help = "The container whose logs to show")]
    pub container: String,
}

pub fn handle(_args: &LogsArgs) -> anyhow::Result<()> {
    crate::not_implemented("logs")
}
