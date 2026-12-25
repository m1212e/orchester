//! `orchester cluster backup` and `restore`: everything an admin signed for
//! the cluster, in a file that `age` can open, too. The data in volumes is
//! not in it (`orchester volumes backup`), and neither are the nodes and the
//! delegated keys, which belong to one cluster.

use anyhow::Context;
use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use std::fs::Permissions;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use types::{BACKUP_FORMAT, ClusterBackup, ObjectKey};
use zeroize::Zeroizing;

use crate::connection::Connection;
use crate::node_api::NodeApi;
use crate::ops;
use crate::remote::TargetArgs;
use crate::root_key::{RootKeyArgs, SigningKey};
use crate::secrets;

const PASSPHRASE: &str = "ORCHESTER_BACKUP_PASSPHRASE";

#[derive(Args, Debug)]
pub struct BackupArgs {
    /// The file to write, or `-` for stdout
    pub file: PathBuf,
    /// Encrypt to this age recipient (age1…) or SSH public key instead of asking for a passphrase
    #[arg(long, value_name = "KEY")]
    pub recipient: Option<String>,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

#[derive(Args, Debug)]
pub struct RestoreArgs {
    /// The backup, or `-` for stdin; one that `age` decrypted works, too
    pub file: PathBuf,
    /// The file with the age identity or SSH private key that opens the backup, instead of a passphrase
    #[arg(long, value_name = "FILE")]
    pub key: Option<PathBuf>,
    /// Replace deployments, pins and secrets that the cluster already has
    #[arg(long)]
    pub overwrite: bool,
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub(super) async fn write(args: &BackupArgs, config: &AppConfig) -> anyhow::Result<()> {
    anyhow::ensure!(
        !args.target.iroh,
        "A backup holds every secret in the clear until it is encrypted here, so a node only hands it to its own machine. Use --via or --local."
    );
    let node = Connection::open(&args.target, &args.root_key, config).await?;
    let backup = node.backup().await;
    node.close().await;
    let json = Zeroizing::new(backup?.0);
    let backup: ClusterBackup = serde_json::from_str(&json)?;

    let sealed = match &args.recipient {
        Some(recipient) => state::secrets::seal_to(recipient, json.as_bytes())?,
        None => state::secrets::seal_with_passphrase(&new_passphrase()?, json.as_bytes())?,
    };
    if args.file == Path::new("-") {
        std::io::stdout().write_all(&sealed)?;
    } else {
        save(&args.file, &sealed)
            .with_context(|| format!("Cannot write {}", args.file.display()))?;
    }
    eprintln!("Wrote a backup of {}", contents(&backup));
    Ok(())
}

/// Replaces `file` at once, so that a write that fails leaves the last
/// backup as it was.
fn save(file: &Path, sealed: &[u8]) -> anyhow::Result<()> {
    let mut name = file.as_os_str().to_owned();
    name.push(".new");
    let new = PathBuf::from(name);
    let mut out = std::fs::File::create(&new)?;
    out.set_permissions(Permissions::from_mode(0o600))?;
    out.write_all(sealed)?;
    out.sync_all()?;
    std::fs::rename(&new, file)?;
    Ok(())
}

fn contents(backup: &ClusterBackup) -> String {
    format!(
        "{} deployments, {} secrets and {} pins",
        backup.deployments.len(),
        backup.secrets.len(),
        backup.pins.len()
    )
}

fn new_passphrase() -> anyhow::Result<Zeroizing<String>> {
    passphrase("Passphrase for the backup", true)
}

fn passphrase(what: &str, is_new: bool) -> anyhow::Result<Zeroizing<String>> {
    if let Ok(passphrase) = std::env::var(PASSPHRASE) {
        anyhow::ensure!(!passphrase.is_empty(), "{PASSPHRASE} is empty");
        return Ok(Zeroizing::new(passphrase));
    }
    anyhow::ensure!(
        std::io::stdin().is_terminal(),
        "No terminal to ask for the passphrase on. Set {PASSPHRASE}, or use a key."
    );
    let question = format!("{what}:");
    let mut prompt = inquire::Password::new(&question);
    if !is_new {
        prompt = prompt.without_confirmation();
    }
    let answer = Zeroizing::new(prompt.prompt().context("Could not read the passphrase")?);
    anyhow::ensure!(!answer.is_empty(), "The passphrase is empty");
    Ok(answer)
}

fn read(args: &RestoreArgs) -> anyhow::Result<ClusterBackup> {
    let from_stdin = args.file == Path::new("-");
    let mut bytes = Zeroizing::new(Vec::new());
    if from_stdin {
        std::io::stdin().read_to_end(&mut bytes)?;
    } else {
        *bytes = std::fs::read(&args.file)
            .with_context(|| format!("Cannot read {}", args.file.display()))?;
    }
    if bytes.starts_with(b"{") {
        return parse(&bytes);
    }
    let opened = match &args.key {
        Some(file) => {
            let key = std::fs::read_to_string(file)
                .map(Zeroizing::new)
                .with_context(|| format!("Cannot read {}", file.display()))?;
            state::secrets::open_with_key(&key, &bytes)?
        }
        None => {
            let passphrase = passphrase("Passphrase of the backup", false)?;
            state::secrets::open_with_passphrase(&passphrase, &bytes)?
        }
    };
    parse(&opened)
}

fn parse(json: &[u8]) -> anyhow::Result<ClusterBackup> {
    #[derive(serde::Deserialize)]
    struct Format {
        format: u32,
    }
    let Format { format } =
        serde_json::from_slice(json).context("This is not a backup of a cluster")?;
    anyhow::ensure!(
        format <= BACKUP_FORMAT,
        "A newer version of orchester wrote this backup. Restore it with that version."
    );
    serde_json::from_slice(json).context("The backup is damaged")
}

/// Signs and submits everything in the backup. What is there already stays
/// as it is, so after a failure the same command goes on.
pub(super) async fn restore(args: &RestoreArgs, config: &AppConfig) -> anyhow::Result<()> {
    let backup = read(args)?;
    let signer = args.root_key.resolve(config)?;
    let node = Connection::open_as(&args.target, Some(&signer), config).await?;
    let restored = Restore {
        node: &node,
        signer: &signer,
        overwrite: args.overwrite,
        kept: 0,
    }
    .run(&backup)
    .await;
    node.close().await;
    let kept = restored?;

    println!("Restored {}", contents(&backup));
    if kept > 0 {
        println!("Kept {kept} of them as the cluster already had them; --overwrite replaces them");
    }
    println!(
        "Nodes, delegated keys and the data in volumes are not in a backup of the cluster. `orchester ps` shows how the containers are."
    );
    Ok(())
}

struct Restore<'a> {
    node: &'a Connection,
    signer: &'a SigningKey,
    overwrite: bool,
    /// How many objects the cluster had already.
    kept: usize,
}

impl Restore<'_> {
    /// Deployments come last: what they need is there by then.
    async fn run(mut self, backup: &ClusterBackup) -> anyhow::Result<usize> {
        for secret in &backup.secrets {
            if self.is_kept(ObjectKey::Secret(secret.path.clone())).await? {
                continue;
            }
            secrets::store_on(self.node, self.signer, &secret.path, &secret.value).await?;
        }
        if let Some(cluster) = &backup.config
            && !self.is_kept(ObjectKey::ClusterConfig).await?
        {
            self.submit(ObjectKey::ClusterConfig, &"The cluster config", |seq| {
                Operation::ApplyClusterConfig {
                    config: cluster.clone(),
                    seq,
                }
            })
            .await?;
        }
        for pin in &backup.pins {
            let object = ObjectKey::Pin(pin.container.clone());
            if self.is_kept(object.clone()).await? {
                continue;
            }
            self.submit(object, &pin.container, |seq| Operation::SetPin {
                container: pin.container.clone(),
                pin: pin.pin.clone(),
                seq,
            })
            .await?;
        }
        for deployment in &backup.deployments {
            let object = ObjectKey::Deployment(deployment.root.clone());
            if self.is_kept(object.clone()).await? {
                continue;
            }
            self.submit(object, &deployment.root, |seq| Operation::Deploy {
                root: deployment.root.clone(),
                containers: deployment.containers.clone(),
                seq,
            })
            .await?;
        }
        Ok(self.kept)
    }

    /// Whether the cluster has the object, and is to keep it.
    async fn is_kept(&mut self, object: ObjectKey) -> anyhow::Result<bool> {
        let (_, live) = self.node.object_version(object).await?;
        let kept = live && !self.overwrite;
        self.kept += usize::from(kept);
        Ok(kept)
    }

    async fn submit(
        &self,
        object: ObjectKey,
        name: &dyn std::fmt::Display,
        operation: impl Fn(u64) -> Operation,
    ) -> anyhow::Result<()> {
        let (_, status) =
            ops::submit_on(self.node, self.signer, object, |seq, _| Ok(operation(seq))).await?;
        ops::expect_applied(name, status, "restore")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_of_a_newer_format_is_refused() {
        let newer = br#"{ "format": 2, "deployments": "something else" }"#;
        let error = parse(newer).unwrap_err().to_string();
        assert!(error.contains("newer version"), "{error}");
        let error = parse(b"{}").unwrap_err().to_string();
        assert!(error.contains("not a backup"), "{error}");
    }

    #[test]
    fn a_backup_replaces_the_last_one_and_only_its_owner_reads_it() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("backup.age");
        std::fs::write(&file, "old").unwrap();

        save(&file, b"new").unwrap();

        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
