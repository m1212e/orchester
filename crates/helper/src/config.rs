//! `/etc/orchester/helper.toml`: whom the helper serves.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where `orchester helper install` writes the config.
pub const CONFIG_PATH: &str = "/etc/orchester/helper.toml";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperConfig {
    /// The user the daemon runs as.
    pub user: String,
    /// That user's uid: the only peer the helper answers.
    pub uid: u32,
    /// The cluster's root public key (OpenSSH format), when the installer
    /// knew it. Nothing reads it yet.
    #[serde(default)]
    pub root_key: String,
    /// Where iproute2's `ip`, nftables' `nft` and systemd's `journalctl`
    /// are, on systems that keep them elsewhere than in `/usr/sbin` and the like (D19.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nft: Option<PathBuf>,
    /// The same for e2fsprogs, which replicated volumes need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mkfs_ext4: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resize2fs: Option<PathBuf>,
    /// The directories of this machine that containers may mount
    /// (`host_path`), each with everything below it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_paths: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub journalctl: Option<PathBuf>,
}

impl HelperConfig {
    /// The config for a user of this machine, looked up by name.
    pub fn for_user(user: &str, root_key: String) -> anyhow::Result<Self> {
        let found = nix::unistd::User::from_name(user)?
            .with_context(|| format!("There is no user {user} on this machine"))?;
        Ok(Self {
            user: user.to_string(),
            uid: found.uid.as_raw(),
            root_key,
            ip: None,
            nft: None,
            mkfs_ext4: None,
            resize2fs: None,
            host_paths: Vec::new(),
            journalctl: None,
        })
    }

    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("Invalid {}", path.display()))
    }

    pub fn render(&self) -> anyhow::Result<String> {
        Ok(toml::to_string(self)?)
    }
}

/// The name of the user this process runs as, if the system knows it.
pub fn current_user_name() -> Option<String> {
    nix::unistd::User::from_uid(nix::unistd::geteuid())
        .ok()
        .flatten()
        .map(|user| user.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_survives_a_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.toml");
        let config = HelperConfig {
            user: "felix".into(),
            uid: 1000,
            root_key: "ssh-ed25519 AAAA".into(),
            ip: Some("/nix/store/x/bin/ip".into()),
            nft: None,
            mkfs_ext4: None,
            resize2fs: None,
            host_paths: vec!["/srv".into()],
            journalctl: None,
        };
        std::fs::write(&path, config.render().unwrap()).unwrap();
        assert_eq!(HelperConfig::load(&path).unwrap(), config);
    }

    #[test]
    fn the_ip_path_is_optional() {
        let without: HelperConfig = toml::from_str("user = \"felix\"\nuid = 1000\n").unwrap();
        assert_eq!(without.ip, None);

        let with: HelperConfig =
            toml::from_str("user = \"felix\"\nuid = 1000\nip = \"/opt/ip\"\n").unwrap();
        assert_eq!(with.ip.as_deref(), Some(Path::new("/opt/ip")));
    }
}
