//! The programs the helper runs as root. It never looks one up by name in
//! `PATH`: a program is where `helper.toml`, which only root can write, says
//! it is, or in one of the system's own directories.

use crate::HelperConfig;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const DIRS: &[&str] = &["/usr/sbin", "/sbin", "/usr/bin", "/bin"];

static IP: OnceLock<PathBuf> = OnceLock::new();
static NFT: OnceLock<PathBuf> = OnceLock::new();
static JOURNALCTL: OnceLock<PathBuf> = OnceLock::new();
static MKFS_EXT4: OnceLock<PathBuf> = OnceLock::new();
static RESIZE2FS: OnceLock<PathBuf> = OnceLock::new();

/// Uses the paths in `config` from now on. Called once, at the start.
pub fn configure(config: &HelperConfig) {
    for (cell, path) in [
        (&IP, &config.ip),
        (&NFT, &config.nft),
        (&JOURNALCTL, &config.journalctl),
        (&MKFS_EXT4, &config.mkfs_ext4),
        (&RESIZE2FS, &config.resize2fs),
    ] {
        if let Some(path) = path {
            let _ = cell.set(path.clone());
        }
    }
}

/// iproute2's `ip`.
pub(crate) fn ip() -> anyhow::Result<PathBuf> {
    find(IP.get(), "ip").ok_or_else(|| anyhow::anyhow!("iproute2's `ip` is not installed"))
}

/// nftables' `nft`.
pub(crate) fn nft() -> anyhow::Result<PathBuf> {
    find(NFT.get(), "nft").ok_or_else(|| anyhow::anyhow!("nftables' `nft` is not installed"))
}

/// systemd's `journalctl`.
pub(crate) fn journalctl() -> anyhow::Result<PathBuf> {
    find(JOURNALCTL.get(), "journalctl")
        .ok_or_else(|| anyhow::anyhow!("systemd's `journalctl` is not installed"))
}

/// e2fsprogs' `mkfs.ext4`.
pub(crate) fn mkfs_ext4() -> anyhow::Result<PathBuf> {
    find(MKFS_EXT4.get(), "mkfs.ext4")
        .ok_or_else(|| anyhow::anyhow!("e2fsprogs' `mkfs.ext4` is not installed"))
}

/// e2fsprogs' `resize2fs`.
pub(crate) fn resize2fs() -> anyhow::Result<PathBuf> {
    find(RESIZE2FS.get(), "resize2fs")
        .ok_or_else(|| anyhow::anyhow!("e2fsprogs' `resize2fs` is not installed"))
}

/// `configured`, or `name` in the first of the system's directories that
/// has it.
pub(crate) fn find(configured: Option<&PathBuf>, name: &str) -> Option<PathBuf> {
    configured.cloned().or_else(|| {
        DIRS.iter()
            .map(|dir| Path::new(dir).join(name))
            .find(|path| path.exists())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_path_wins_over_the_systems_directories() {
        let given = PathBuf::from("/nix/store/x/bin/sh");
        assert_eq!(find(Some(&given), "sh"), Some(given));
        let found = find(None, "sh").unwrap();
        assert!(
            DIRS.iter()
                .any(|dir| found.parent() == Some(Path::new(dir)))
        );
        assert_eq!(find(None, "no-such-program"), None);
    }
}
