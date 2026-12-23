//! The stick or disk an image is written to.

use anyhow::Context;
use std::collections::BTreeSet;
use std::fmt;
use std::fs::File;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

/// A whole disk that nothing on this machine uses.
#[derive(Debug)]
pub(super) struct Device {
    path: PathBuf,
    model: String,
    size: u64,
}

impl Device {
    /// Looks at the disk at `path`. Refuses a partition and a disk in use.
    pub(super) fn find(path: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(
            cfg!(target_os = "linux"),
            "Writing to a device works on Linux only. Use --out and write the file with another tool"
        );
        let real = path
            .canonicalize()
            .with_context(|| format!("There is no device {}", path.display()))?;
        anyhow::ensure!(
            real.metadata()?.file_type().is_block_device(),
            "{} is not a disk. Use --out to write a file",
            path.display()
        );
        let name = real
            .file_name()
            .and_then(|name| name.to_str())
            .context("The device has no name")?;
        let used = Used::now()?;
        let sys = Path::new("/sys/class/block").join(name);
        check_unused(&sys, &used)?;
        let text =
            |file: &str| std::fs::read_to_string(sys.join(file)).map(|text| text.trim().to_owned());
        Ok(Self {
            size: text("size")?.parse::<u64>()? * 512,
            model: text("device/model").unwrap_or_default(),
            path: real,
        })
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn check_size(&self, needed: u64) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.size >= needed,
            "{self} is too small for the image ({} MB)",
            needed / 1_000_000
        );
        Ok(())
    }

    /// Opens the disk for this process alone: the kernel refuses `O_EXCL`
    /// for a disk that is mounted, and mounts while it is open.
    pub(super) fn open(&self) -> anyhow::Result<File> {
        File::options()
            .read(true)
            .write(true)
            .custom_flags(nix::fcntl::OFlag::O_EXCL.bits())
            .open(&self.path)
            .with_context(|| format!("Failed to open {} (it needs root)", self.path.display()))
    }
}

impl fmt::Display for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let model = match self.model.as_str() {
            "" => "unknown model",
            model => model,
        };
        let gigabytes = self.size as f64 / 1e9;
        write!(f, "{} ({model}, {gigabytes:.1} GB)", self.path.display())
    }
}

/// The block devices this machine has mounted or swaps to, as `major:minor`.
struct Used(BTreeSet<String>);

impl Used {
    fn now() -> anyhow::Result<Self> {
        let mut used = mounted(&std::fs::read_to_string("/proc/self/mountinfo")?);
        let swaps = std::fs::read_to_string("/proc/swaps").unwrap_or_default();
        for path in swaps.lines().skip(1).filter_map(|l| l.split(' ').next()) {
            let name = Path::new(path).file_name().unwrap_or_default();
            if let Ok(number) =
                std::fs::read_to_string(Path::new("/sys/class/block").join(name).join("dev"))
            {
                used.insert(number.trim().to_owned());
            }
        }
        Ok(Self(used))
    }
}

/// The devices in the third column of `/proc/self/mountinfo`.
fn mounted(mountinfo: &str) -> BTreeSet<String> {
    mountinfo
        .lines()
        .filter_map(|line| line.split(' ').nth(2))
        .map(str::to_owned)
        .collect()
}

/// Refuses the disk at `sys` (`/sys/class/block/<name>`) if it is a
/// partition, or if it or one of its partitions is in use: mounted, swapped
/// to, or below another device such as an encrypted or a RAID one.
fn check_unused(sys: &Path, used: &Used) -> anyhow::Result<()> {
    let name = sys.file_name().unwrap_or_default().to_string_lossy();
    anyhow::ensure!(
        !sys.join("partition").exists(),
        "{name} is a partition; name the whole disk"
    );
    let mut parts = vec![sys.to_owned()];
    for entry in std::fs::read_dir(sys)? {
        let path = entry?.path();
        if path.join("partition").exists() {
            parts.push(path);
        }
    }
    for part in parts {
        let number = std::fs::read_to_string(part.join("dev"))?;
        let below_another = std::fs::read_dir(part.join("holders"))
            .is_ok_and(|mut holders| holders.next().is_some());
        anyhow::ensure!(
            !below_another && !used.0.contains(number.trim()),
            "{} is in use on this machine",
            part.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A disk `sdx` with one partition, as in `/sys/class/block`.
    fn disk() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let sys = dir.path().join("sdx");
        let part = sys.join("sdx1");
        for (path, number) in [(&sys, "8:16\n"), (&part, "8:17\n")] {
            std::fs::create_dir_all(path.join("holders")).unwrap();
            std::fs::write(path.join("dev"), number).unwrap();
        }
        std::fs::write(part.join("partition"), "1\n").unwrap();
        (dir, sys)
    }

    fn used(mountinfo: &str) -> Used {
        Used(mounted(mountinfo))
    }

    #[test]
    fn refuses_a_disk_in_use() {
        let (_dir, sys) = disk();
        let root = "29 1 253:0 / / rw,relatime shared:1 - ext4 /dev/vda rw";
        check_unused(&sys, &used(root)).unwrap();

        let stick = "40 29 8:17 / /media/stick rw - vfat /dev/sdx1 rw";
        let error = check_unused(&sys, &used(stick)).unwrap_err();
        assert_eq!(error.to_string(), "sdx1 is in use on this machine");

        // An encrypted partition is in use although it is not mounted.
        std::fs::create_dir(sys.join("sdx1/holders/dm-0")).unwrap();
        assert!(check_unused(&sys, &used(root)).is_err());
    }

    #[test]
    fn refuses_a_partition() {
        let (_dir, sys) = disk();
        let error = check_unused(&sys.join("sdx1"), &used("")).unwrap_err();
        assert!(error.to_string().contains("name the whole disk"));
    }
}
