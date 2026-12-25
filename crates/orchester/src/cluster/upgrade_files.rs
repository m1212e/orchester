//! What `cluster upgrade` brings to the nodes: the binaries of a release,
//! and the helper service, which the daemons may not replace themselves as
//! it runs as root.

use anyhow::Context;
use daemon::releases::Source;
use orchester_config::AppConfig;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

use super::{BinaryArg, UpgradeArgs};
use crate::install::SCRIPT;
use crate::known_nodes;
use crate::remote::{RELEASES_VARIABLE, Remote};

const RELEASES: &str = "https://github.com/m1212e/orchester/releases/download";
const CHECKSUMS: &str = "SHA256SUMS";
/// What the nodes of a release run on.
const TARGETS: [&str; 2] = ["x86_64-unknown-linux-musl", "aarch64-unknown-linux-musl"];
const MAX_CHECKSUMS_BYTES: u64 = 64 * 1024;
const MAX_BINARY_BYTES: u64 = 1024 * 1024 * 1024;

/// Downloads the binaries of a release into `directory` and checks them.
pub async fn download(version: &str, directory: &Path) -> anyhow::Result<Vec<BinaryArg>> {
    let base = std::env::var(RELEASES_VARIABLE).unwrap_or_else(|_| RELEASES.to_owned());
    let source = Source::new(&format!("{}/v{version}", base.trim_end_matches('/')))?;
    let mut checksums = Vec::new();
    source
        .fetch(CHECKSUMS, MAX_CHECKSUMS_BYTES, &mut checksums)
        .await
        .with_context(|| {
            format!("Cannot download orchester {version}. Pass its binaries with --binary.")
        })?;
    let checksums = String::from_utf8(checksums).context("The checksums are not text")?;

    let mut binaries = Vec::new();
    for target in TARGETS {
        let name = format!("orchester-{target}");
        let wanted = checksum(&checksums, &name)
            .with_context(|| format!("Release {version} has no {name}"))?;
        eprintln!("Downloading {name} {version}");
        let path = directory.join(&name);
        let mut file = std::fs::File::create(&path)?;
        source.fetch(&name, MAX_BINARY_BYTES, &mut file).await?;
        let got = sha256(&path)?;
        anyhow::ensure!(
            got == wanted,
            "The download of {name} is damaged: its checksum is not the one of the release"
        );
        binaries.push(BinaryArg {
            target: target.to_owned(),
            path,
        });
    }
    Ok(binaries)
}

/// The checksum of the file `name` in the output of `sha256sum`.
fn checksum<'a>(checksums: &'a str, name: &str) -> Option<&'a str> {
    checksums
        .lines()
        .filter_map(|line| line.split_once("  "))
        .find_map(|(checksum, file)| (file == name).then_some(checksum))
}

fn sha256(path: &Path) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(data_encoding::HEXLOWER.encode(&hasher.finalize()))
}

/// Replaces the helper on every node that is reached over SSH, one after
/// the other. Running containers are not touched by that.
pub fn replace_helpers(
    version: &str,
    args: &UpgradeArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    if args.target.local {
        eprintln!(
            "The helper services stay as they are: run `sudo orchester helper install --user <user>` on each node once it is upgraded."
        );
        return Ok(());
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    let mut failed = Vec::new();
    for node in &known.nodes {
        let Some(target) = &node.ssh else {
            eprintln!(
                "The helper of {} stays as it is: no SSH access is known",
                node.host
            );
            continue;
        };
        eprintln!("Replacing the helper on {target}");
        if let Err(e) = replace_helper(version, args, target) {
            eprintln!("{e:#}");
            failed.push(target.as_str());
        }
    }
    anyhow::ensure!(
        failed.is_empty(),
        "Not upgraded, as the helper could not be replaced on {}. Run this again when that works, or go on with --skip-helpers and replace it there later.",
        failed.join(", ")
    );
    Ok(())
}

fn replace_helper(version: &str, args: &UpgradeArgs, target: &str) -> anyhow::Result<()> {
    let remote = Remote::new(target, &args.target.remote)?;
    let binary = if args.binaries.is_empty() {
        None
    } else {
        let processor = remote.processor()?;
        Some(
            binary_for(&args.binaries, &processor)
                .with_context(|| format!("No --binary is for {target}, an {processor} machine"))?,
        )
    };
    remote.install(SCRIPT, "--helper", binary.as_deref(), version)
}

fn binary_for(binaries: &[BinaryArg], processor: &str) -> Option<PathBuf> {
    binaries
        .iter()
        .find(|binary| binary.target.split('-').next() == Some(processor))
        .map(|binary| binary.path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checksum_belongs_to_the_file_with_exactly_that_name() {
        let checksums = "aa  orchester-x86_64-unknown-linux-musl.txt\nbb  orchester-x86_64-unknown-linux-musl\n";
        assert_eq!(
            checksum(checksums, "orchester-x86_64-unknown-linux-musl"),
            Some("bb")
        );
        assert_eq!(checksum(checksums, "orchester"), None);
    }

    #[test]
    fn a_helper_is_replaced_with_the_binary_for_its_processor() {
        let binaries: Vec<BinaryArg> = [
            "aarch64-unknown-linux-musl=/arm",
            "x86_64-unknown-linux-gnu=/x86",
        ]
        .iter()
        .map(|text| text.parse().unwrap())
        .collect();
        assert_eq!(binary_for(&binaries, "x86_64"), Some("/x86".into()));
        assert_eq!(binary_for(&binaries, "riscv64"), None);
    }
}
