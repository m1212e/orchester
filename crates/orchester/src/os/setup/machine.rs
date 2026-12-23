//! What the seed says about the machine itself. `/etc` and `/run` are new on
//! every start, so it is kept on `state` and set again each time.

use anyhow::Context;
use daemon::enroll::{Seed, StaticNetwork};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;

/// On `state`, which becomes `/var`.
const KEPT: &str = "lib/orchester-os";
const FILE: &str = "machine.toml";
/// Where the daemon's user finds the seed (`orchester-enroll.service`).
const DAEMON: &str = "lib/orchester";

const NETWORKS: &str = "/run/systemd/network";

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct Machine {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network: Option<StaticNetwork>,
}

/// Takes over the seed: for the daemon, which joins with it, and what the
/// machine needs of it later on. `var` is the root of `state`.
pub(super) fn keep(var: &Path, seed: &Seed) -> anyhow::Result<()> {
    let config = helper::HelperConfig::load(Path::new(helper::config::CONFIG_PATH))?;
    keep_for(var, seed, config.uid)
}

fn keep_for(var: &Path, seed: &Seed, daemon_uid: u32) -> anyhow::Result<()> {
    let machine = Machine {
        name: seed.name.clone(),
        network: seed.network.clone(),
    };
    let kept = var.join(KEPT);
    create_dir(&kept, 0o755)?;
    write(&kept.join(FILE), &toml::to_string(&machine)?, 0o644)?;

    let daemon = var.join(DAEMON);
    create_dir(&daemon, 0o700)?;
    let path = daemon.join("seed.toml");
    write(&path, &seed.render()?, 0o600)?;
    for path in [&daemon, &path] {
        // The user's own group has the same number.
        std::os::unix::fs::chown(path, Some(daemon_uid), Some(daemon_uid))?;
    }
    File::open(&daemon)?.sync_all()?;
    File::open(&kept)?.sync_all()?;
    Ok(())
}

fn create_dir(path: &Path, mode: u32) -> anyhow::Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(path.parent().unwrap_or(path))?;
    if !path.exists() {
        std::fs::DirBuilder::new().mode(mode).create(path)?;
    }
    Ok(())
}

fn write(path: &Path, text: &str, mode: u32) -> anyhow::Result<()> {
    let mut file = File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("Could not write {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    Ok(())
}

/// Sets the host name and the static address. A machine whose image had no
/// seed keeps the defaults.
pub(super) fn apply(var: &Path) -> anyhow::Result<()> {
    let path = var.join(KEPT).join(FILE);
    if !path.exists() {
        return Ok(());
    }
    let machine: Machine = toml::from_str(&std::fs::read_to_string(&path)?)
        .with_context(|| format!("{} is not valid", path.display()))?;
    std::fs::write("/proc/sys/kernel/hostname", &machine.name)
        .context("Could not set the host name")?;
    if let Some(network) = &machine.network {
        std::fs::create_dir_all(NETWORKS)?;
        // Before the image's own, which asks with DHCP.
        let path = Path::new(NETWORKS).join("05-static.network");
        std::fs::write(path, render(network))?;
    }
    Ok(())
}

fn render(network: &StaticNetwork) -> String {
    let mut text = format!(
        "[Match]\nType=ether\nKind=!*\n\n[Network]\nAddress={}\nGateway={}\nIPv6AcceptRA=yes\n",
        network.address, network.gateway
    );
    for server in &network.dns {
        text += &format!("DNS={server}\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn network() -> StaticNetwork {
        StaticNetwork {
            address: "192.0.2.10/24".parse().unwrap(),
            gateway: "192.0.2.1".parse().unwrap(),
            dns: vec!["192.0.2.2".parse().unwrap()],
        }
    }

    #[test]
    fn a_static_address_becomes_a_network_file() {
        assert_eq!(
            render(&network()),
            "[Match]\nType=ether\nKind=!*\n\n[Network]\nAddress=192.0.2.10/24\n\
             Gateway=192.0.2.1\nIPv6AcceptRA=yes\nDNS=192.0.2.2\n"
        );
    }

    #[test]
    fn only_the_daemon_can_read_the_seed() {
        let var = tempfile::tempdir().unwrap();
        let own = var.path().metadata().unwrap().uid();
        let seed = Seed {
            cluster_id: "ab".into(),
            root_key: "ssh-ed25519 AAAA".into(),
            name: "web1".into(),
            peers: Vec::new(),
            enrol_secret: "secret".into(),
            statement: String::new(),
            disk: None,
            require_tpm: false,
            require_secure_boot: false,
            network: Some(network()),
        };
        // Twice: a start that was interrupted does it again.
        for _ in 0..2 {
            keep_for(var.path(), &seed, own).unwrap();
        }

        let path = var.path().join("lib/orchester/seed.toml");
        assert_eq!(Seed::load(&path).unwrap(), seed);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let kept = std::fs::read_to_string(var.path().join("lib/orchester-os/machine.toml"));
        let kept = kept.unwrap();
        assert!(!kept.contains("secret"));
        let machine: Machine = toml::from_str(&kept).unwrap();
        assert_eq!(machine.name, "web1");
        assert_eq!(machine.network, Some(network()));
    }
}
