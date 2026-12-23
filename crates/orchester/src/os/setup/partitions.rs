//! The partitions of a node (§27, Layout), made by `systemd-repart`.
//!
//! It matches definitions to partitions by type and in order, so slot A of
//! the image is the first of each store type.

use anyhow::Context;
use std::path::Path;
use std::process::Command;

use super::call;
use super::disks::{self, StartedDisk};
use super::state::Protection;

pub(super) const ESP: &str = "esp";
pub(super) const SEED: &str = "seed";
pub(super) const STORE: &str = "store";
pub(super) const STATE: &str = "state";

/// Where the definitions for this start are written.
const DEFINITIONS: &str = "/run/orchester-os/repart.d";

const MIB: u64 = 1024 * 1024;
const ESP_BYTES: u64 = 512 * MIB;
const SEED_BYTES: u64 = 16 * MIB;
/// One slot. The image leaves this much room behind its own (`image.nix`).
const STORE_BYTES: u64 = 1024 * MIB;
const VERITY_BYTES: u64 = 32 * MIB;
const MIN_STATE_BYTES: u64 = 512 * MIB;

/// All of the above and some room for the partition table and alignment.
pub(super) const MIN_DISK_BYTES: u64 =
    ESP_BYTES + SEED_BYTES + 2 * (STORE_BYTES + VERITY_BYTES) + MIN_STATE_BYTES + 16 * MIB;

/// One file for `systemd-repart`, its name without `.conf`.
struct Definition {
    name: &'static str,
    settings: Vec<(&'static str, String)>,
}

impl Definition {
    fn new(name: &'static str, kind: &str, size: Option<u64>) -> Self {
        let mut settings = vec![("Type", kind.to_owned())];
        if let Some(size) = size {
            settings.push(("SizeMinBytes", size.to_string()));
            settings.push(("SizeMaxBytes", size.to_string()));
        }
        Self { name, settings }
    }

    fn with(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.settings.push((key, value.into()));
        self
    }

    fn render(&self) -> String {
        let mut text = "[Partition]\n".to_owned();
        for (key, value) in &self.settings {
            text += &format!("{key}={value}\n");
        }
        text
    }
}

fn slot(verity: &'static str, store: &'static str) -> [Definition; 2] {
    [
        Definition::new(verity, "usr-x86-64-verity", Some(VERITY_BYTES)),
        Definition::new(store, "usr-x86-64", Some(STORE_BYTES)),
    ]
}

/// The slot the first update is written to.
fn second_slot() -> [Definition; 2] {
    slot("30-store-verity-b", "40-store-b").map(|definition| definition.with("Label", "_empty"))
}

/// A disk that holds the image already: slot A grows, the rest is added.
fn on_the_started_disk(protection: Protection) -> Vec<Definition> {
    let mut all = vec![Definition::new("00-esp", ESP, None)];
    all.extend(slot("10-store-verity-a", "20-store-a"));
    all.extend(second_slot());
    all.push(
        Definition::new("70-state", "var", None)
            .with("Label", STATE)
            .with("Format", "ext4")
            .with("SizeMinBytes", MIN_STATE_BYTES.to_string())
            .with("Encrypt", protection.encrypt()),
    );
    all
}

/// Another disk, filled from the started one. Its `state` is made when it
/// starts for the first time.
fn on_a_new_disk(esp: &Path, seed: &Path, root_hash: &str) -> anyhow::Result<Vec<Definition>> {
    let [store_uuid, verity_uuid] = slot_uuids(root_hash)?;
    let [verity, store] = slot("10-store-verity-a", "20-store-a");
    let mut all = vec![
        Definition::new("00-esp", ESP, Some(ESP_BYTES))
            .with("Label", ESP)
            .with("CopyBlocks", esp.to_string_lossy()),
        Definition::new("05-seed", "linux-generic", Some(SEED_BYTES))
            .with("Label", SEED)
            .with("CopyBlocks", seed.to_string_lossy()),
        verity
            .with("Label", "store-verity")
            .with("CopyBlocks", "auto")
            .with("UUID", verity_uuid),
        store
            .with("Label", STORE)
            .with("CopyBlocks", "auto")
            .with("UUID", store_uuid),
    ];
    all.extend(second_slot());
    Ok(all)
}

/// The partition UUIDs by which the initrd finds a slot: the two halves of
/// the root hash, first the store's, then that of its hashes.
fn slot_uuids(root_hash: &str) -> anyhow::Result<[String; 2]> {
    anyhow::ensure!(
        root_hash.len() == 64 && root_hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "The root hash is not valid"
    );
    Ok([&root_hash[..32], &root_hash[32..]].map(|half| {
        let parts = [
            &half[..8],
            &half[8..12],
            &half[12..16],
            &half[16..20],
            &half[20..],
        ];
        parts.join("-")
    }))
}

/// Adds what the started disk still lacks: the second slot and `state`.
pub(super) fn complete(disk: &StartedDisk, protection: Protection) -> anyhow::Result<()> {
    let mut arguments = protection.repart_arguments()?;
    arguments.push(format!("/dev/{}", disk.name));
    repart(&on_the_started_disk(protection), &arguments)
}

/// Copies the started system and its seed to `target`.
pub(super) fn install(started: &StartedDisk, target: &str, overwrite: bool) -> anyhow::Result<()> {
    let source = |label| {
        disks::partition(&started.name, label)?
            .with_context(|| format!("The stick has no {label} partition"))
    };
    let command_line = std::fs::read_to_string("/proc/cmdline")?;
    let root_hash = command_line
        .split_whitespace()
        .find_map(|word| word.strip_prefix("usrhash="))
        .context("This system was not started from a verity partition")?;
    let definitions = on_a_new_disk(&source(ESP)?, &source(SEED)?, root_hash)?;
    // `require`: refuses a disk that has a partition table after all.
    let empty = if overwrite { "force" } else { "require" };
    repart(
        &definitions,
        &[
            format!("--empty={empty}"),
            // Else the new disk gets the UUIDs of the stick.
            "--seed=random".into(),
            format!("/dev/{target}"),
        ],
    )
}

/// Runs `systemd-repart`. It writes the partition table last, so a disk it
/// did not finish looks like before.
fn repart(definitions: &[Definition], arguments: &[String]) -> anyhow::Result<()> {
    let dir = Path::new(DEFINITIONS);
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    for definition in definitions {
        let path = dir.join(format!("{}.conf", definition.name));
        std::fs::write(path, definition.render())?;
    }
    call(
        Command::new("systemd-repart")
            .args(["--dry-run=no", "--definitions", DEFINITIONS])
            .args(arguments),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_slot_is_found_by_the_halves_of_the_root_hash() {
        let hash = "94503edcc419f42a5de5bc6d86e4081ab68ce28c183a5767b94ec71fff1f59d2";
        let [store, verity] = slot_uuids(hash).unwrap();
        assert_eq!(store, "94503edc-c419-f42a-5de5-bc6d86e4081a");
        assert_eq!(verity, "b68ce28c-183a-5767-b94e-c71fff1f59d2");
        assert!(slot_uuids("abc").is_err());

        let definitions = on_a_new_disk("/dev/sda1".as_ref(), "/dev/sda2".as_ref(), hash).unwrap();
        let store = definitions.iter().find(|d| d.name == "20-store-a").unwrap();
        assert_eq!(
            store.render(),
            "[Partition]\nType=usr-x86-64\nSizeMinBytes=1073741824\nSizeMaxBytes=1073741824\n\
             Label=store\nCopyBlocks=auto\nUUID=94503edc-c419-f42a-5de5-bc6d86e4081a\n"
        );
    }

    #[test]
    fn an_installation_leaves_state_to_the_first_start() {
        let hash = "0".repeat(64);
        let installed = on_a_new_disk("/dev/a".as_ref(), "/dev/b".as_ref(), &hash).unwrap();
        assert!(installed.iter().all(|d| d.name != "70-state"));
        let prepared = on_the_started_disk(Protection::Tpm { secure_boot: true });
        let state = prepared.iter().find(|d| d.name == "70-state").unwrap();
        assert!(state.render().contains("Encrypt=tpm2\n"));
    }
}
