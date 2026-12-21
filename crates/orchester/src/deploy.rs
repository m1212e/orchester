use anyhow::Context;
use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use std::path::{Path, PathBuf};
use types::{ObjectKey, OperationStatus, SpacePath};

use crate::ops;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct DeployArgs {
    #[arg(help = "The directory with the compose.rhai files to deploy")]
    pub path: PathBuf,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &DeployArgs, config: &AppConfig) -> anyhow::Result<()> {
    let containers = match compose::evaluate(&args.path) {
        Ok(containers) => containers,
        Err(errors) => {
            for error in &errors {
                eprintln!("{error}");
            }
            anyhow::bail!(
                "Not deployed: {} error(s) in the compose files",
                errors.len()
            )
        }
    };
    let root = root_of(&args.path)?;

    let (hash, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Deployment(root.clone()),
        |seq, _| {
            Ok(Operation::Deploy {
                root: root.clone(),
                containers: containers.clone(),
                seq,
            })
        },
    )
    .await?;

    match status {
        OperationStatus::Applied => {
            let version = hash.to_string();
            println!("Deployed {root} (version {})", &version[..8]);
            Ok(())
        }
        OperationStatus::Conflict { .. } => anyhow::bail!(
            "{root} was changed by someone else at the same time. Run the command again."
        ),
        OperationStatus::Invalid { reason } => {
            anyhow::bail!("The cluster refused the deployment: {reason}")
        }
        OperationStatus::Unknown => {
            anyhow::bail!("The node did not apply the operation within 30 s")
        }
    }
}

/// The root space: the directory's name, as `compose::evaluate` takes it.
fn root_of(path: &Path) -> anyhow::Result<SpacePath> {
    let path = path
        .canonicalize()
        .with_context(|| format!("Failed to read {}", path.display()))?;
    let name = path
        .file_name()
        .with_context(|| format!("{} has no name", path.display()))?;
    Ok(name.to_string_lossy().parse()?)
}
