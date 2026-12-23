//! `orchester os`: what the services of the node image run (§27). Not for
//! people, so the command is hidden.

mod health;
mod release;
mod setup;

use clap::Subcommand;
use db::Db;
use orchester_config::AppConfig;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Subcommand, Debug)]
pub enum OsCommand {
    /// set up the disk of this machine and open its `/var` (D19.6).
    Setup,
    /// wait until the daemon, the helper, containerd and the cluster answer (D19.7).
    Healthy {
        #[arg(
            long,
            value_name = "TIME",
            default_value = "10m",
            value_parser = humantime::parse_duration,
            help = "How long everything has to come up"
        )]
        within: Duration,
    },
    /// install a release of the system on this machine and restart (D19.7).
    Update {
        #[command(flatten)]
        args: release::UpdateArgs,
    },
    /// write the signed manifest of a release (D19.7).
    SignRelease {
        #[command(flatten)]
        args: release::SignArgs,
    },
    /// wait for an admin's approval and join the cluster of a seed (D19.5).
    Enroll {
        #[arg(long, value_name = "FILE", help = "The seed; deleted after joining")]
        seed: PathBuf,
    },
}

pub async fn handle(command: &OsCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        OsCommand::Setup => setup::run(),
        OsCommand::Healthy { within } => health::wait(config, *within).await,
        OsCommand::Update { args } => release::update(args).await,
        OsCommand::SignRelease { args } => release::sign(args),
        OsCommand::Enroll { seed } => {
            let db = Db::open(config)?;
            daemon::enroll::enroll(&db, config, seed).await?;
            crate::init::finish_setup(db, config)
        }
    }
}
