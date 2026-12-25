//! `orchester cluster upgrade` (D12.2): publishes a new orchester binary
//! for the nodes to upgrade to, shows how far the upgrade is, and rolls it
//! back. `orchester cluster apply` and `show` (D14.3): the cluster's own
//! config from `cluster.rhai`.

mod backup;
pub(crate) mod os_updates;
mod upgrade_files;

use anyhow::Context;
use clap::{Args, Subcommand};
use orchester_config::AppConfig;
use state::Operation;
use std::io::Read;
use types::{ObjectKey, UpgradeBinary, UpgradeEntry, VersionEntry};

use crate::iroh_client;
use crate::known_nodes;
use crate::node_api::{ControlSocket, NodeApi};
use crate::ops;
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;
pub(crate) use os_updates::os_text;

#[derive(Subcommand, Debug)]
pub enum ClusterCommand {
    /// upgrade the orchester binary on all nodes, one at a time.
    Upgrade(UpgradeArgs),
    /// update orchester-os on the nodes that run it, one at a time.
    OsUpdates(os_updates::OsUpdatesArgs),
    /// apply a cluster.rhai: the power policy of each node.
    Apply(ApplyArgs),
    /// show the applied cluster config.
    Show(ShowArgs),
    /// write what is deployed, with its secrets, to an encrypted file.
    Backup(backup::BackupArgs),
    /// deploy again what a backup holds, to this or another cluster.
    Restore(backup::RestoreArgs),
}

#[derive(Args, Debug)]
pub struct ApplyArgs {
    #[arg(help = "The cluster file, e.g. ./cluster.rhai")]
    pub file: std::path::PathBuf,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

#[derive(Args, Debug)]
pub struct ShowArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

#[derive(Args, Debug)]
pub struct UpgradeArgs {
    #[command(flatten)]
    pub action: UpgradeAction,
    #[arg(
        long = "binary",
        value_name = "TARGET=PATH",
        requires = "version",
        help = "Use this binary for one target, e.g. x86_64-unknown-linux-musl=./orchester, instead of downloading the release; once per target"
    )]
    pub binaries: Vec<BinaryArg>,
    #[arg(
        long,
        conflicts_with_all = ["status", "rollback"],
        help = "Leave the helper service of the nodes as it is, which needs root over SSH to be replaced"
    )]
    pub skip_helpers: bool,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

#[derive(Args, Debug)]
#[group(required = true, multiple = false)]
pub struct UpgradeAction {
    #[arg(long, help = "The version to upgrade to")]
    pub version: Option<String>,
    #[arg(long, help = "Show how far the upgrade is")]
    pub status: bool,
    #[arg(long, help = "Go back to the previous version")]
    pub rollback: bool,
}

pub async fn handle(command: &ClusterCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        ClusterCommand::OsUpdates(args) => os_updates::handle(args, config).await,
        ClusterCommand::Apply(args) => apply(args, config).await,
        ClusterCommand::Show(args) => show(args, config).await,
        ClusterCommand::Backup(args) => backup::write(args, config).await,
        ClusterCommand::Restore(args) => backup::restore(args, config).await,
        ClusterCommand::Upgrade(args) => {
            if args.action.status {
                status(args, config).await
            } else if args.action.rollback {
                rollback(args, config).await
            } else {
                let version = args.action.version.as_deref().expect("one action is given");
                publish(version, args, config).await
            }
        }
    }
}

/// Evaluates the cluster file, then signs and submits
/// `ApplyClusterConfig`.
async fn apply(args: &ApplyArgs, config: &AppConfig) -> anyhow::Result<()> {
    let cluster = compose::evaluate_cluster(&args.file).map_err(|errors| {
        let lines: Vec<String> = errors.iter().map(ToString::to_string).collect();
        anyhow::anyhow!("{}", lines.join("\n"))
    })?;
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::ClusterConfig,
        |seq, _| {
            Ok(Operation::ApplyClusterConfig {
                config: cluster.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(&"The cluster config", status, "cluster config")?;
    println!(
        "Applied the cluster config: {} node sections.",
        cluster.nodes.len()
    );
    Ok(())
}

async fn show(args: &ShowArgs, config: &AppConfig) -> anyhow::Result<()> {
    if args.target.local {
        let applied = ControlSocket(config.control_socket_path())
            .cluster_config()
            .await?;
        print!("{}", render_config(applied.as_ref()));
        return Ok(());
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    if args.target.iroh {
        let signer = args.root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let applied = client.cluster_config().await;
        client.close().await;
        print!("{}", render_config(applied?.as_ref()));
        return Ok(());
    }
    let text = on_any_node(&args.target, &known, None, Remote::cluster_show)?;
    print!("{text}");
    Ok(())
}

/// What `cluster show` prints: one line per node section, `{selector}
/// power {on|off}  idle {humantime}  {suspend|hibernate}`.
pub(crate) fn render_config(config: Option<&types::ClusterConfig>) -> String {
    let Some(config) = config else {
        return "No cluster config applied\n".to_owned();
    };
    let mut text = String::new();
    for section in &config.nodes {
        let power = &section.power;
        text.push_str(&format!(
            "{}  power {}  idle {}  {}\n",
            section.selector,
            if power.enabled { "on" } else { "off" },
            humantime::format_duration(std::time::Duration::from_secs(power.idle_timeout_secs)),
            match power.mode {
                types::PowerMode::Suspend => "suspend",
                types::PowerMode::Hibernate => "hibernate",
            }
        ));
    }
    text
}

/// Uploads each binary to a node, checks the hash it stored, then signs
/// and submits the `Upgrade`.
async fn publish(version: &str, args: &UpgradeArgs, config: &AppConfig) -> anyhow::Result<()> {
    semver::Version::parse(version)
        .with_context(|| format!("`{version}` is not a semantic version, e.g. 1.2.0"))?;
    if args.target.iroh {
        anyhow::bail!(
            "cluster upgrade needs SSH access to one node (--via or the cluster file); --iroh cannot upload binaries yet"
        );
    }
    let directory = tempfile::tempdir()?;
    let files = if args.binaries.is_empty() {
        upgrade_files::download(version, directory.path()).await?
    } else {
        args.binaries.clone()
    };
    if !args.skip_helpers {
        // First, as a new helper understands an old daemon, but not the
        // other way around.
        upgrade_files::replace_helpers(version, args, config)?;
    }
    let mut binaries = Vec::new();
    for binary in &files {
        let (hash, size) = hash_file(&binary.path)?;
        binaries.push(UpgradeBinary {
            target: binary.target.clone(),
            hash,
            size,
        });
    }
    let stored = if args.target.local {
        let mut stored = Vec::new();
        for binary in &files {
            stored.push(crate::blob::add_local(config, &binary.path).await?.0);
        }
        stored
    } else {
        let (_, known) = known_nodes::load_in_use(config)?;
        on_any_node(&args.target, &known, None, |remote: &Remote| {
            files
                .iter()
                .map(|binary| remote.add_blob(&binary.path))
                .collect::<anyhow::Result<Vec<_>>>()
        })?
    };
    for ((binary, wanted), got) in files.iter().zip(&binaries).zip(&stored) {
        if *got != wanted.hash {
            anyhow::bail!(
                "The node stored {} as {}, not as {}: the upload was damaged",
                binary.path.display(),
                state::OpHash(*got),
                state::OpHash(wanted.hash)
            );
        }
    }
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Upgrade,
        |seq, _| {
            Ok(Operation::Upgrade {
                version: version.to_owned(),
                binaries: binaries.clone(),
                rollback: false,
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(&format!("The upgrade to {version}"), status, "upgrade")?;
    let targets: Vec<&str> = binaries.iter().map(|b| b.target.as_str()).collect();
    println!(
        "Published version {version} for {}; the nodes upgrade one at a time.",
        targets.join(", ")
    );
    Ok(())
}

/// The blake3 hash and size of a file.
fn hash_file(path: &std::path::Path) -> anyhow::Result<([u8; 32], u64)> {
    let mut file =
        std::fs::File::open(path).with_context(|| format!("Cannot read {}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut size = 0u64;
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("Cannot read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((*hasher.finalize().as_bytes(), size))
}

/// The published upgrade, as a node reports it.
async fn published(args: &UpgradeArgs, config: &AppConfig) -> anyhow::Result<Option<UpgradeEntry>> {
    Ok(ask(args, config, false).await?.0)
}

/// The published upgrade and, with `reports`, the members' version
/// reports, from one node.
async fn ask(
    args: &UpgradeArgs,
    config: &AppConfig,
    reports: bool,
) -> anyhow::Result<(Option<UpgradeEntry>, Vec<VersionEntry>)> {
    if args.target.local {
        let socket = ControlSocket(config.control_socket_path());
        let upgrade = socket.upgrade().await?;
        let nodes = match reports {
            true => socket.upgrade_status().await?,
            false => Vec::new(),
        };
        return Ok((upgrade, nodes));
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    if args.target.iroh {
        let signer = args.root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let asked = async {
            let upgrade = client.upgrade().await?;
            let nodes = match reports {
                true => client.upgrade_status().await?,
                false => Vec::new(),
            };
            anyhow::Ok((upgrade, nodes))
        }
        .await;
        client.close().await;
        return asked;
    }
    on_any_node(&args.target, &known, None, |remote: &Remote| {
        let upgrade = remote.upgrade()?;
        let nodes = match reports {
            true => remote.upgrade_status()?,
            false => Vec::new(),
        };
        Ok((upgrade, nodes))
    })
}

async fn status(args: &UpgradeArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (upgrade, nodes) = ask(args, config, true).await?;
    print!("{}", render_status(upgrade.as_ref()));
    print!("{}", render_nodes(&nodes));
    Ok(())
}

/// What `cluster upgrade --status` prints about the published upgrade.
pub(crate) fn render_status(upgrade: Option<&UpgradeEntry>) -> String {
    match upgrade {
        None => "No upgrade published\n".to_owned(),
        Some(upgrade) => format!(
            "Target version {} ({} binaries){}\n",
            upgrade.version,
            upgrade.targets.len(),
            if upgrade.rollback { ", a rollback" } else { "" }
        ),
    }
}

/// The table of the members' version reports (D12.4): `NODE  VERSION
/// STATE`, the full node id in the first column.
pub(crate) fn render_nodes(nodes: &[VersionEntry]) -> String {
    let mut table = "NODE  VERSION  STATE\n".to_owned();
    for node in nodes {
        let id = iroh::PublicKey::from_bytes(&node.node_id)
            .map_or_else(|_| "?".to_owned(), |id| id.to_string());
        table.push_str(&format!("{id}  {}  {}\n", node.version, node.state));
    }
    table
}

/// The rollback from `current`: to the newest earlier upgrade older than
/// it, with its binaries; else to `own` (the version of this CLI) with
/// none, when it is older (the nodes go back to their `orchester.prev`).
pub(crate) fn rollback_target(
    current: &UpgradeEntry,
    own: &str,
) -> anyhow::Result<(String, Vec<UpgradeBinary>)> {
    let parse = |v: &str| semver::Version::parse(v).ok();
    let now = parse(&current.version)
        .with_context(|| format!("`{}` is not a semantic version", current.version))?;
    let earlier = current
        .earlier
        .iter()
        .filter_map(|p| Some((parse(&p.version)?, p)))
        .filter(|(v, _)| *v < now)
        .max_by(|(a, _), (b, _)| a.cmp(b));
    if let Some((_, previous)) = earlier {
        return Ok((previous.version.clone(), previous.binaries.clone()));
    }
    match parse(own) {
        Some(own_version) if own_version < now => Ok((own.to_owned(), Vec::new())),
        _ => anyhow::bail!(
            "Cannot tell which version to roll back to from {}: no earlier upgrade is kept, and this orchester ({own}) is not older",
            current.version
        ),
    }
}

async fn rollback(args: &UpgradeArgs, config: &AppConfig) -> anyhow::Result<()> {
    let current = published(args, config)
        .await?
        .context("No upgrade published; there is nothing to roll back")?;
    let (version, binaries) = rollback_target(&current, daemon::VERSION)?;
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Upgrade,
        |seq, _| {
            Ok(Operation::Upgrade {
                version: version.clone(),
                binaries: binaries.clone(),
                rollback: true,
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(&format!("The rollback to {version}"), status, "rollback")?;
    println!("Rolling back to version {version}; the nodes go back one at a time.");
    Ok(())
}

/// A binary to publish: `<target>=<path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryArg {
    pub target: String,
    pub path: std::path::PathBuf,
}

impl std::str::FromStr for BinaryArg {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (target, path) = text
            .split_once('=')
            .ok_or_else(|| format!("`{text}` is not <target>=<path>"))?;
        let target_ok = !target.is_empty()
            && target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
        if !target_ok {
            return Err(format!("`{target}` is not a target triple"));
        }
        if path.is_empty() {
            return Err(format!("`{text}` names no file"));
        }
        Ok(Self {
            target: target.to_owned(),
            path: path.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_prints_one_line_per_section() {
        use types::{ClusterConfig, NodeSection, NodeSelector, PowerMode, PowerPolicy};
        let config = ClusterConfig {
            nodes: vec![
                NodeSection {
                    selector: NodeSelector::Name("nas".into()),
                    power: PowerPolicy {
                        enabled: true,
                        idle_timeout_secs: 10,
                        mode: PowerMode::Hibernate,
                    },
                },
                NodeSection {
                    selector: NodeSelector::Id("abcdef12".into()),
                    power: PowerPolicy::default(),
                },
            ],
        };
        assert_eq!(
            render_config(Some(&config)),
            "nas  power on  idle 10s  hibernate\nabcdef12  power off  idle 30m  suspend\n"
        );
        assert_eq!(render_config(None), "No cluster config applied\n");
    }

    #[test]
    fn parses_binaries_as_target_and_path() {
        assert_eq!(
            "x86_64-unknown-linux-gnu=/tmp/orchester".parse(),
            Ok(BinaryArg {
                target: "x86_64-unknown-linux-gnu".to_owned(),
                path: "/tmp/orchester".into(),
            })
        );
        // The path may hold `=`; the target may not.
        assert_eq!(
            "aarch64-unknown-linux-gnu=./out/a=b".parse::<BinaryArg>(),
            Ok(BinaryArg {
                target: "aarch64-unknown-linux-gnu".to_owned(),
                path: "./out/a=b".into(),
            })
        );
        for bad in [
            "x86_64-unknown-linux-gnu",
            "=/tmp/orchester",
            "x86_64-unknown-linux-gnu=",
            "x86 64=/tmp/orchester",
        ] {
            assert!(bad.parse::<BinaryArg>().is_err(), "{bad} parsed");
        }
    }

    fn entry(version: &str, earlier: &[&str]) -> UpgradeEntry {
        UpgradeEntry {
            version: version.to_owned(),
            targets: vec!["x".to_owned()],
            rollback: false,
            earlier: earlier
                .iter()
                .map(|v| types::PublishedUpgrade {
                    version: (*v).to_owned(),
                    binaries: vec![UpgradeBinary {
                        target: "x".to_owned(),
                        hash: [1; 32],
                        size: 2,
                    }],
                })
                .collect(),
        }
    }

    #[test]
    fn a_rollback_goes_to_the_newest_older_upgrade_else_to_this_version() {
        let (version, binaries) =
            rollback_target(&entry("1.3.0", &["1.1.0", "1.2.0"]), "1.0.0").unwrap();
        assert_eq!((version.as_str(), binaries.len()), ("1.2.0", 1));
        let (version, binaries) = rollback_target(&entry("99.0.0", &[]), "0.1.0").unwrap();
        assert_eq!((version.as_str(), binaries.len()), ("0.1.0", 0));
        assert!(rollback_target(&entry("1.0.0", &[]), "1.0.0").is_err());
    }

    #[test]
    fn the_status_table_lists_each_node() {
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let nodes = [
            VersionEntry {
                node_id: *id.as_bytes(),
                version: "99.0.0".to_owned(),
                target: "x86_64-unknown-linux-gnu".to_owned(),
                state: types::UpgradeState::Running,
            },
            VersionEntry {
                node_id: *id.as_bytes(),
                version: "0.1.0".to_owned(),
                target: "x86_64-unknown-linux-gnu".to_owned(),
                state: types::UpgradeState::Failed {
                    reason: "no binary".to_owned(),
                },
            },
        ];
        assert_eq!(
            render_nodes(&nodes),
            format!(
                "NODE  VERSION  STATE\n{id}  99.0.0  running\n{id}  0.1.0  failed: no binary\n"
            )
        );
    }

    #[test]
    fn status_names_the_target() {
        assert_eq!(render_status(None), "No upgrade published\n");
        assert_eq!(
            render_status(Some(&entry("99.0.0", &[]))),
            "Target version 99.0.0 (1 binaries)\n"
        );
    }
}
