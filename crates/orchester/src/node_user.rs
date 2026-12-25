//! The user a node's daemon runs as, on a machine that root set up.
//! `scripts/install.sh` makes one, as nothing that the network reaches
//! should be root. Commands that root runs for this node, also over SSH, act
//! as that user, who owns the node's data and reaches its daemon.

use anyhow::Context;
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Written by `scripts/install.sh`.
const FILE: &str = "/etc/orchester/node-user";

#[derive(Debug)]
pub struct NodeUser {
    name: String,
    uid: u32,
    gid: u32,
    home: PathBuf,
}

/// The user to act as: `None` unless root runs this on such a machine.
pub fn instead_of_root() -> anyhow::Result<Option<NodeUser>> {
    if !::helper::running_as_root() {
        return Ok(None);
    }
    read(Path::new(FILE))
}

fn read(file: &Path) -> anyhow::Result<Option<NodeUser>> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("Cannot read {}", file.display())),
    };
    let name = text.trim();
    let user = nix::unistd::User::from_name(name)?
        .with_context(|| format!("There is no user `{name}`, which {} names", file.display()))?;
    Ok((!user.uid.is_root()).then(|| NodeUser {
        name: user.name,
        uid: user.uid.as_raw(),
        gid: user.gid.as_raw(),
        home: user.dir,
    }))
}

impl NodeUser {
    /// This command again, as the user.
    fn again(&self) -> anyhow::Result<Command> {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(std::env::args_os().skip(1))
            .uid(self.uid)
            .gid(self.gid)
            .current_dir(&self.home)
            .env("HOME", &self.home)
            .env("USER", &self.name)
            .env("LOGNAME", &self.name)
            // Where the user's systemd listens.
            .env("XDG_RUNTIME_DIR", format!("/run/user/{}", self.uid))
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME");
        Ok(command)
    }

    /// Becomes the user and starts over. Returns only an error.
    pub fn become_it(&self) -> anyhow::Error {
        match self.again() {
            Ok(mut command) => anyhow::Error::from(command.exec())
                .context(format!("Cannot run orchester as {}", self.name)),
            Err(e) => e,
        }
    }

    /// Runs this command again as the user, with `more` arguments and
    /// `input`: for what only root can read.
    pub fn run_again(&self, more: &[&str], input: &str) -> anyhow::Result<()> {
        let mut child = self
            .again()?
            .args(more)
            .stdin(Stdio::piped())
            .spawn()
            .with_context(|| format!("Cannot run orchester as {}", self.name))?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        stdin.write_all(input.as_bytes())?;
        drop(stdin);
        let status = child.wait()?;
        // It said itself what is wrong.
        if !status.success() {
            std::process::exit(status.code().unwrap_or(1));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_user_is_the_one_in_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("node-user");
        assert!(read(&file).unwrap().is_none());

        std::fs::write(&file, "nobody\n").unwrap();
        let user = read(&file).unwrap().unwrap();
        assert_eq!(user.name, "nobody");
        let command = user.again().unwrap();
        let home = command
            .get_envs()
            .find_map(|(key, value)| (key == "HOME").then(|| value.unwrap().to_owned()));
        assert_eq!(home, Some(user.home.clone().into_os_string()));

        std::fs::write(&file, "root\n").unwrap();
        assert!(read(&file).unwrap().is_none(), "root stays root");
        std::fs::write(&file, "no-such-user\n").unwrap();
        let error = read(&file).unwrap_err().to_string();
        assert!(error.contains("no user `no-such-user`"), "{error}");
    }
}
