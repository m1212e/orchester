//! The disks of this machine, and the seed on them.

use anyhow::Context;
use daemon::enroll::Seed;
use std::fmt;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{efi, partitions};
use crate::image::seed;

const SYS: &str = "/sys/class/block";
const IDS: &str = "/dev/disk/by-id";

/// The disk whose boot loader was started.
#[derive(Debug, Clone)]
pub(super) struct StartedDisk {
    /// As in `/dev`, e.g. `sda`.
    pub(super) name: String,
    pub(super) removable: bool,
    /// It has a `state` partition.
    pub(super) has_state: bool,
}

/// Another disk of the machine.
#[derive(Debug, Clone)]
pub(super) struct Disk {
    pub(super) name: String,
    /// Its names in `/dev/disk/by-id`.
    pub(super) ids: Vec<String>,
    pub(super) size: u64,
    pub(super) block_size: u64,
    pub(super) removable: bool,
    /// Without a partition table, a file system or anything else known.
    pub(super) empty: bool,
    /// It holds orchester-os.
    pub(super) installed: bool,
    /// It holds the same seed as the started disk.
    pub(super) same_seed: bool,
}

/// What somebody needs to name the disk with `--disk`.
impl fmt::Display for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.ids.first().unwrap_or(&self.name);
        let gigabytes = self.size as f64 / 1e9;
        let state = if self.empty { "empty" } else { "holds data" };
        write!(f, "{name} ({gigabytes:.0} GB, {state})")
    }
}

pub(super) fn started() -> anyhow::Result<StartedDisk> {
    let esp = Path::new("/dev/disk/by-partuuid").join(efi::started_esp()?);
    let esp = esp
        .canonicalize()
        .with_context(|| format!("There is no partition {}", esp.display()))?;
    // `/sys/class/block/sda1` leads to `…/block/sda/sda1`.
    let sys = Path::new(SYS)
        .join(esp.file_name().context("The partition has no name")?)
        .canonicalize()?;
    let name = sys
        .parent()
        .and_then(Path::file_name)
        .context("The partition is on no disk")?
        .to_string_lossy()
        .into_owned();
    Ok(StartedDisk {
        removable: removable(&Path::new(SYS).join(&name))?,
        has_state: partition(&name, partitions::STATE)?.is_some(),
        name,
    })
}

pub(super) fn others(started: &str, seed: Option<&Seed>) -> anyhow::Result<Vec<Disk>> {
    let mut disks = Vec::new();
    for entry in std::fs::read_dir(SYS)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == started || !is_disk(&entry.path(), &name) {
            continue;
        }
        let number = |file: &str| -> anyhow::Result<u64> {
            Ok(std::fs::read_to_string(entry.path().join(file))?
                .trim()
                .parse()?)
        };
        let size = number("size")? * 512;
        if size == 0 {
            // A card reader without a card.
            continue;
        }
        let installed = partition(&name, partitions::SEED)?.is_some()
            && partition(&name, partitions::STORE)?.is_some();
        // A seed that cannot be read is not the same one.
        let same_seed =
            installed && seed.is_some() && seed_on(&name).ok().flatten().as_ref() == seed;
        disks.push(Disk {
            ids: ids(&name),
            size,
            block_size: number("queue/logical_block_size")?,
            removable: removable(&entry.path())?,
            empty: empty(&name)?,
            installed,
            same_seed,
            name,
        });
    }
    disks.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(disks)
}

/// Whether `/sys/class/block/<name>` is a whole disk: no partition, and none
/// that the kernel only made up (loop, RAM, device mapper).
fn is_disk(sys: &Path, name: &str) -> bool {
    let unusable = ["sr", "fd"].iter().any(|kind| name.starts_with(kind))
        || (name.starts_with("mmcblk") && (name.contains("boot") || name.contains("rpmb")));
    sys.join("device").exists() && !sys.join("partition").exists() && !unusable
}

/// Whether somebody plugged the disk in. Many USB disks do not call
/// themselves removable, so everything on USB counts.
fn removable(sys: &Path) -> anyhow::Result<bool> {
    let says_so = std::fs::read_to_string(sys.join("removable"))?.trim() == "1";
    let path = sys.canonicalize()?;
    let on_usb = path
        .components()
        .any(|part| part.as_os_str().to_string_lossy().starts_with("usb"));
    Ok(says_so || on_usb)
}

/// The names under which the disk can be named in a seed.
fn ids(name: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(IDS) else {
        return Vec::new();
    };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter(|entry| {
            std::fs::read_link(entry.path()).is_ok_and(|to| to.file_name() == Some(name.as_ref()))
        })
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    ids.sort();
    ids
}

/// Whether `blkid` finds nothing on the disk. A disk that cannot be read
/// counts as one with data: `blkid` does not tell the two apart.
fn empty(name: &str) -> anyhow::Result<bool> {
    let path = Path::new("/dev").join(name);
    let mut start = [0; 4096];
    let readable =
        File::open(&path).and_then(|mut disk| std::io::Read::read_exact(&mut disk, &mut start));
    if readable.is_err() {
        return Ok(false);
    }
    let output = Command::new("blkid")
        .arg("--probe")
        .arg(&path)
        .output()
        .context("Could not run blkid")?;
    // 2: nothing found; 8: several things that contradict each other.
    Ok(output.status.code() == Some(2) && output.stdout.is_empty())
}

/// The device of the disk's partition with this label.
pub(super) fn partition(disk: &str, label: &str) -> anyhow::Result<Option<PathBuf>> {
    Ok(find(disk, label)?.map(|(name, _)| Path::new("/dev").join(name)))
}

pub(super) fn partition_number(disk: &str, label: &str) -> anyhow::Result<Option<u32>> {
    Ok(find(disk, label)?.map(|(_, number)| number))
}

/// The name and number of a partition. Its label is read from the partition
/// table: the kernel does not know those of partitions that `systemd-repart`
/// just added.
fn find(disk: &str, label: &str) -> anyhow::Result<Option<(String, u32)>> {
    let Some(labelled) = number_of(File::open(Path::new("/dev").join(disk))?, label) else {
        return Ok(None);
    };
    for entry in std::fs::read_dir(Path::new(SYS).join(disk))? {
        let entry = entry?;
        let Ok(number) = std::fs::read_to_string(entry.path().join("partition")) else {
            continue;
        };
        if number.trim().parse() == Ok(labelled) {
            let name = entry.file_name().to_string_lossy().into_owned();
            return Ok(Some((name, labelled)));
        }
    }
    anyhow::bail!("The kernel does not know partition {labelled} of {disk}")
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

/// The seed on the disk's seed partition, if there is one.
pub(super) fn seed_on(disk: &str) -> anyhow::Result<Option<Seed>> {
    if partition(disk, partitions::SEED)?.is_none() {
        return Ok(None);
    }
    seed::read(&mut File::open(Path::new("/dev").join(disk))?)
}

/// Overwrites the disk's seed partition with zeros.
pub(super) fn wipe_seed(disk: &str) -> anyhow::Result<()> {
    let path = Path::new("/dev").join(disk);
    let mut disk = File::options()
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("Could not open {}", path.display()))?;
    seed::wipe(&mut disk)?;
    disk.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_on_usb_counts_as_removable() {
        let dir = tempfile::tempdir().unwrap();
        let disk = |path: &str, removable: &str| {
            let sys = dir.path().join(path);
            std::fs::create_dir_all(&sys).unwrap();
            std::fs::write(sys.join("removable"), removable).unwrap();
            sys
        };
        assert!(!removable(&disk("pci0/virtio1/block/vda", "0\n")).unwrap());
        assert!(removable(&disk("pci0/usb2/2-1/host6/block/sda", "0\n")).unwrap());
        assert!(removable(&disk("pci0/mmc0/block/mmcblk0", "1\n")).unwrap());
    }

    #[test]
    fn only_whole_disks_count() {
        let dir = tempfile::tempdir().unwrap();
        let sys = |name: &str, file: &str| {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.join(file)).unwrap();
            is_disk(&path, name)
        };
        assert!(sys("nvme0n1", "device"));
        assert!(!sys("loop0", "queue"));
        assert!(!sys("sda1", "partition"));
        assert!(!sys("sr0", "device"));
        assert!(!sys("mmcblk0boot0", "device"));
    }
}
