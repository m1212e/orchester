use anyhow::Context;
use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use std::path::{Path, PathBuf};
use types::{ObjectKey, SpacePath};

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
    let containers = evaluate(&args.path).context("Not deployed")?;
    let unsupported = unsupported(&containers);
    anyhow::ensure!(
        unsupported.is_empty(),
        "Not deployed: {}",
        unsupported.join("\n")
    );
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

    ops::expect_applied(&root, status, "deployment")?;
    let version = hash.to_string();
    println!("Deployed {root} (version {})", &version[..8]);
    Ok(())
}

/// The containers the compose files under `path` describe. What is wrong
/// with the files goes to stderr.
pub(crate) fn evaluate(path: &Path) -> anyhow::Result<Vec<types::Container>> {
    compose::evaluate(path).map_err(|errors| {
        for error in &errors {
            eprintln!("{error}");
        }
        anyhow::anyhow!("{} errors in {}", errors.len(), path.display())
    })
}

/// What the containers ask for that this version of orchester cannot do.
pub(crate) fn unsupported(containers: &[types::Container]) -> Vec<String> {
    containers
        .iter()
        .filter_map(|container| {
            let reason = container.spec.unsupported()?;
            Some(format!("{}: {reason}", container.path()))
        })
        .collect()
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
