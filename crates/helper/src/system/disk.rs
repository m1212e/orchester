//! The partitions of a disk, and the ESP.

use anyhow::Context;
use nix::mount::MsFlags;
use std::fs::File;
use std::path::{Path, PathBuf};

pub const SYS: &str = "/sys/class/block";

/// The labels of a node's partitions (§27, Layout).
pub const ESP: &str = "esp";
pub const SEED: &str = "seed";
pub const STORE: &str = "store";
pub const STATE: &str = "state";

/// The device of the disk's partition with this label.
pub fn partition(disk: &str, label: &str) -> anyhow::Result<Option<PathBuf>> {
    Ok(find(disk, label)?.map(|(name, _)| Path::new("/dev").join(name)))
}

pub fn partition_number(disk: &str, label: &str) -> anyhow::Result<Option<u32>> {
    Ok(find(disk, label)?.map(|(_, number)| number))
}

/// The name and number of a partition. Its label is read from the partition
/// table: the kernel does not know those of partitions that `systemd-repart`
/// just added.
fn find(disk: &str, label: &str) -> anyhow::Result<Option<(String, u32)>> {
    match number_of(File::open(Path::new("/dev").join(disk))?, label) {
        Some(number) => Ok(Some((numbered(disk, number)?, number))),
        None => Ok(None),
    }
}

/// The number of the partition with this label. A disk without a partition
/// table that can be read has none.
fn number_of(disk: File, label: &str) -> Option<u32> {
    let table = gpt::GptConfig::new()
        .writable(false)
        .open_from_device(disk)
        .ok()?;
    let mut partitions = table.partitions().iter();
    partitions
        .find(|(_, partition)| partition.name == label)
        .map(|(number, _)| *number)
}

/// The name of a disk's partition with this number.
pub(super) fn numbered(disk: &str, number: u32) -> anyhow::Result<String> {
    partitions(disk)?
        .into_iter()
        .find(|(_, other)| *other == number)
        .map(|(name, _)| name)
        .with_context(|| format!("The kernel does not know partition {number} of {disk}"))
}

fn partitions(disk: &str) -> anyhow::Result<Vec<(String, u32)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(Path::new(SYS).join(disk))? {
        let entry = entry?;
        let Ok(number) = std::fs::read_to_string(entry.path().join("partition")) else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        found.push((name, number.trim().parse()?));
    }
    Ok(found)
}

/// The disk a partition is on.
pub fn disk_of(partition: &str) -> anyhow::Result<String> {
    // `/sys/class/block/sda1` leads to `…/block/sda/sda1`.
    let path = Path::new(SYS).join(partition);
    let sys = path
        .canonicalize()
        .with_context(|| format!("There is no partition {partition}"))?;
    anyhow::ensure!(
        sys.join("partition").exists(),
        "{partition} is not a partition"
    );
    let disk = sys.parent().and_then(Path::file_name);
    let disk = disk.context("The partition is on no disk")?;
    Ok(disk.to_string_lossy().into_owned())
}

/// The devices right below a mapped one, such as the two partitions of a
/// verity device.
pub(super) fn below(mapped: &Path) -> anyhow::Result<Vec<String>> {
    let device = mapped
        .canonicalize()
        .with_context(|| format!("There is no {}", mapped.display()))?;
    let name = device.file_name().context("The device has no name")?;
    let mut names = Vec::new();
    for entry in std::fs::read_dir(Path::new(SYS).join(name).join("slaves"))? {
        names.push(entry?.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

const MOUNT_POINT: &str = "/run/orchester-os/esp";

/// The ESP of the running system, mounted as long as it is needed.
pub(super) struct MountedEsp(());

impl MountedEsp {
    pub(super) fn new(disk: &str) -> anyhow::Result<Self> {
        let device = partition(disk, ESP)?.context("The disk has no ESP")?;
        std::fs::create_dir_all(MOUNT_POINT)?;
        let flags = MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
        nix::mount::mount(
            Some(&device),
            MOUNT_POINT,
            Some("vfat"),
            flags,
            Some("umask=0077"),
        )
        .context("Could not mount the ESP")?;
        Ok(Self(()))
    }

    pub(super) fn path(&self) -> &Path {
        Path::new(MOUNT_POINT)
    }

    /// Unmounts it, which also writes everything to the disk.
    pub(super) fn close(self) -> anyhow::Result<()> {
        std::mem::forget(self);
        nix::mount::umount(MOUNT_POINT).context("Could not unmount the ESP")
    }
}

/// After an error, so that the next try can mount it again.
impl Drop for MountedEsp {
    fn drop(&mut self) {
        let _ = nix::mount::umount(MOUNT_POINT);
    }
}
