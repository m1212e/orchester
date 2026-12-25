//! `orchester volumes list|backup|restore|remove`: the data containers keep on nodes. It
//! outlives them: an undeploy leaves it where it is.

mod archive;

use clap::{Args, Subcommand};
use orchester_config::AppConfig;
use std::io::IsTerminal;
use std::path::PathBuf;
use types::{ContainerPath, ControlRequest, ControlResponse, SpacePath, VolumeCopy, VolumeEntry};

use crate::connection::{Connection, unexpected};
use crate::output;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

#[derive(Subcommand, Debug)]
pub enum VolumesCommand {
    /// list the volumes that hold data, and the nodes they are on.
    List {
        #[arg(help = "Only the volumes in this space and the spaces below it")]
        space: Option<SpacePath>,
        #[arg(long, help = output::JSON_HELP)]
        json: bool,
        #[command(flatten)]
        common: VolumesArgs,
    },
    /// write what is in a volume to a tar archive.
    Backup {
        #[command(flatten)]
        volume: VolumeArgs,
        /// The archive to write [default: stdout]
        #[arg(short, long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Let the container go on meanwhile. Files that change then may not fit together
        #[arg(long)]
        live: bool,
        #[command(flatten)]
        common: VolumesArgs,
    },
    /// replace what is in a volume by a tar archive, and restart its container.
    Restore {
        #[command(flatten)]
        volume: VolumeArgs,
        /// The archive to read [default: stdin]
        #[arg(short, long, value_name = "FILE")]
        input: Option<PathBuf>,
        #[arg(long, help = "Do not ask first")]
        yes: bool,
        #[command(flatten)]
        common: VolumesArgs,
    },
    /// delete the data of a volume that no deployment uses, for good.
    Remove {
        #[arg(help = "The container the volume belonged to, as <space>/<name>")]
        container: ContainerPath,
        #[arg(help = "The name of the volume")]
        volume: String,
        #[arg(long, default_value_t = 0, help = "The replica whose volume to delete")]
        replica: u32,
        #[arg(
            long,
            value_name = "NAME|ID",
            help = "The node whose data to delete, if several hold this volume"
        )]
        node: Option<String>,
        #[arg(long, help = "Do not ask first")]
        yes: bool,
        #[command(flatten)]
        common: VolumesArgs,
    },
}

/// A volume of one replica.
#[derive(Args, Debug)]
pub struct VolumeArgs {
    /// The container the volume belongs to, as <space>/<name>
    pub container: ContainerPath,
    /// The name of the volume
    #[arg(value_name = "VOLUME")]
    pub name: String,
    /// The replica whose volume it is
    #[arg(long, default_value_t = 0)]
    pub replica: u32,
    /// The node with the data, if several hold this volume
    #[arg(long, value_name = "NAME|ID")]
    pub node: Option<String>,
}

#[derive(Args, Debug)]
pub struct VolumesArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(command: &VolumesCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        VolumesCommand::List {
            space,
            json,
            common,
        } => {
            let volumes = volumes(space.clone(), common, config).await?;
            if *json {
                return output::json(&volumes.iter().map(row).collect::<Vec<_>>());
            }
            print!("{}", render(&volumes));
            Ok(())
        }
        VolumesCommand::Backup {
            volume,
            output,
            live,
            common,
        } => archive::backup(volume, output.as_deref(), !live, common, config).await,
        VolumesCommand::Restore {
            volume,
            input,
            yes,
            common,
        } => archive::restore(volume, input.as_deref(), *yes, common, config).await,
        VolumesCommand::Remove {
            container,
            volume,
            replica,
            node,
            yes,
            common,
        } => {
            let entries = volumes(Some(container.space.clone()), common, config).await?;
            let holding: Vec<&VolumeEntry> = entries
                .iter()
                .filter(|e| e.container == *container && e.replica == *replica && e.name == *volume)
                .collect();
            let entry = pick(&holding, node.as_deref())?;
            let node = node_column(entry);
            let place = match entry.copy {
                Some(_) => "with all its copies".to_owned(),
                None if holding.iter().any(|other| other.copy.is_some()) => {
                    format!("only what was left on node {node} from before it was replicated")
                }
                None => format!("on node {node}"),
            };
            let what = format!("volume {volume} of {container}, replica {replica}, {place}");
            if !yes {
                confirm(&format!("Delete the {what}? Its data is lost."))?;
            }
            let connection =
                Connection::open_node(&entry.node, &common.target, &common.root_key, config)
                    .await?;
            let request = ControlRequest::RemoveVolume {
                container: container.clone(),
                replica: *replica,
                name: volume.clone(),
            };
            let removed = connection.ask(&request).await;
            connection.close().await;
            match removed? {
                ControlResponse::VolumeRemoved => println!("Deleted {what}"),
                response => return unexpected(response),
            }
            Ok(())
        }
    }
}

async fn volumes(
    space: Option<SpacePath>,
    common: &VolumesArgs,
    config: &AppConfig,
) -> anyhow::Result<Vec<VolumeEntry>> {
    let connection = Connection::open(&common.target, &common.root_key, config).await?;
    let answer = connection.ask(&ControlRequest::Volumes { space }).await;
    connection.close().await;
    match answer? {
        ControlResponse::Volumes { volumes } => Ok(volumes),
        response => unexpected(response),
    }
}

/// The one entry meant: by the node's name or the start of its id if
/// several nodes hold the volume. The copies of a replicated volume are one,
/// and what was left from before it was replicated goes first.
fn pick<'a>(holding: &[&'a VolumeEntry], node: Option<&str>) -> anyhow::Result<&'a VolumeEntry> {
    if node.is_none()
        && let Some(first) = holding.first()
        && holding.iter().all(|entry| entry.copy.is_some())
    {
        return Ok(first);
    }
    let has_leftover = holding.iter().any(|entry| entry.copy.is_none());
    let matching: Vec<&VolumeEntry> = holding
        .iter()
        .copied()
        .filter(|entry| {
            (entry.copy.is_none() || !has_leftover)
                && node.is_none_or(|node| {
                    entry.node_name.as_deref() == Some(node) || id_of(entry).starts_with(node)
                })
        })
        .collect();
    match matching.as_slice() {
        [entry] => Ok(entry),
        [] => anyhow::bail!("No node holds this volume. See `orchester volumes list`."),
        several => {
            let nodes: Vec<String> = several.iter().map(|entry| node_column(entry)).collect();
            anyhow::bail!(
                "Several nodes hold this volume: {}. Pass one with --node.",
                nodes.join(", ")
            )
        }
    }
}

/// Asks before something that cannot be taken back.
fn confirm(question: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "No terminal to ask on. Pass --yes to go on without a question"
    );
    let sure = inquire::Confirm::new(question)
        .with_default(false)
        .prompt()?;
    anyhow::ensure!(sure, "Nothing was changed");
    Ok(())
}

fn id_of(entry: &VolumeEntry) -> String {
    output::hex(&entry.node)
}

/// A volume in the output of `--json`.
fn row(entry: &VolumeEntry) -> serde_json::Value {
    serde_json::json!({
        "container": entry.container.to_string(),
        "replica": entry.replica,
        "name": entry.name,
        "node": entry.node_name,
        "node_id": id_of(entry),
        "copy": copy_column(entry.copy),
        "used": entry.in_use,
    })
}

fn node_column(entry: &VolumeEntry) -> String {
    entry
        .node_name
        .clone()
        .unwrap_or_else(|| id_of(entry)[..10].to_owned())
}

fn copy_column(copy: Option<VolumeCopy>) -> String {
    match copy {
        None => "only one".to_owned(),
        Some(VolumeCopy::Serving) => "in use".to_owned(),
        Some(VolumeCopy::InSync) => "in sync".to_owned(),
        Some(VolumeCopy::Behind { percent: None }) => "behind".to_owned(),
        Some(VolumeCopy::Behind {
            percent: Some(percent),
        }) => format!("behind, {percent}%"),
    }
}

fn render(volumes: &[VolumeEntry]) -> String {
    let mut table = format!(
        "{:<32}  {:>7}  {:<16}  {:<16}  {:<13}  USED\n",
        "CONTAINER", "REPLICA", "VOLUME", "NODE", "COPY"
    );
    for entry in volumes {
        table.push_str(&format!(
            "{:<32}  {:>7}  {:<16}  {:<16}  {:<13}  {}\n",
            entry.container.to_string(),
            entry.replica,
            entry.name,
            node_column(entry),
            copy_column(entry.copy),
            if entry.in_use { "yes" } else { "no" }
        ));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(node: u8, name: Option<&str>) -> VolumeEntry {
        VolumeEntry {
            container: "my-app/db".parse().unwrap(),
            replica: 0,
            name: "data".to_owned(),
            node: [node; 32],
            node_name: name.map(str::to_owned),
            in_use: false,
            copy: None,
        }
    }

    #[test]
    fn a_volume_on_several_nodes_needs_the_node_named() {
        let (one, two) = (entry(1, Some("node1")), entry(2, None));
        let both = [&one, &two];

        assert_eq!(pick(&both[..1], None).unwrap(), &one);
        assert_eq!(pick(&both, Some("node1")).unwrap(), &one);
        assert_eq!(pick(&both, Some("0202")).unwrap(), &two);
        let error = pick(&both, None).unwrap_err().to_string();
        assert!(error.contains("node1, 0202020202"), "{error}");
        assert!(pick(&both, Some("node3")).is_err());

        // Copies of one replicated volume go together.
        let copy = |entry: &VolumeEntry| VolumeEntry {
            copy: Some(VolumeCopy::InSync),
            ..entry.clone()
        };
        let (one, two) = (copy(&one), copy(&two));
        assert_eq!(pick(&[&one, &two], None).unwrap(), &one);

        // What was left from before it was replicated goes first.
        let leftover = entry(1, Some("node1"));
        let all = [&one, &leftover, &two];
        assert_eq!(pick(&all, None).unwrap(), &leftover);
        assert_eq!(pick(&all, Some("node1")).unwrap(), &leftover);
    }

    #[test]
    fn the_table_shows_whether_a_volume_is_used() {
        let used = VolumeEntry {
            in_use: true,
            ..entry(1, Some("node1"))
        };
        let table = render(&[used, entry(2, None)]);
        let last: Vec<&str> = table
            .lines()
            .map(|line| line.split_whitespace().last().unwrap())
            .collect();
        assert_eq!(last, ["USED", "yes", "no"]);
    }
}
