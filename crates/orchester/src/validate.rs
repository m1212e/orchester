use clap::Args;
use std::collections::BTreeSet;
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct ValidateArgs {
    #[arg(help = "The directory with the compose.rhai files to check")]
    pub path: PathBuf,
}

pub fn handle(args: &ValidateArgs) -> anyhow::Result<()> {
    let containers = crate::deploy::evaluate(&args.path)?;
    let spaces: BTreeSet<_> = containers.iter().map(|c| &c.space).collect();
    println!(
        "OK: {} containers in {} spaces",
        containers.len(),
        spaces.len()
    );
    Ok(())
}
