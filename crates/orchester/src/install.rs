//! Installs orchester on a machine that `init` or `join` sets up over SSH,
//! if it is missing there: with the script anyone can run by hand
//! (`scripts/install.sh`), and in the version of this command.

use clap::Args;
use std::path::PathBuf;

use crate::remote::Remote;

pub const SCRIPT: &str = include_str!("../../../scripts/install.sh");

#[derive(Args, Debug, Clone)]
#[command(next_help_heading = "Remote machine")]
pub struct InstallArgs {
    #[arg(
        long,
        help = "Fail if orchester is not on the machine, instead of installing it and containerd there"
    )]
    pub no_install: bool,
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with = "no_install",
        help = "Install this orchester binary on the machine instead of downloading the release, even if there is one already"
    )]
    pub install_binary: Option<PathBuf>,
}

/// Makes sure that the machine has orchester.
pub fn ensure(remote: &Remote, args: &InstallArgs) -> anyhow::Result<()> {
    if args.install_binary.is_none() && remote.has_orchester()? {
        return Ok(());
    }
    let target = remote.target();
    anyhow::ensure!(
        !args.no_install,
        "There is no orchester on {target}. Leave out --no-install to install it, or say where it is with --remote-bin."
    );
    eprintln!("Installing orchester {} on {target}", ::daemon::VERSION);
    remote.install(
        SCRIPT,
        "--node",
        args.install_binary.as_deref(),
        ::daemon::VERSION,
    )
}
