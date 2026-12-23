//! `/etc/orchester/helper.toml`: whom the helper serves.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::Path;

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
        };
        std::fs::write(&path, config.render().unwrap()).unwrap();
        assert_eq!(HelperConfig::load(&path).unwrap(), config);
    }
}
