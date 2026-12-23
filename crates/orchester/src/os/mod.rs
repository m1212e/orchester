//! `orchester os`: what the services of the node image run (§27). Not for
//! people, so the command is hidden.

mod setup;

use clap::Subcommand;
use db::Db;
use orchester_config::AppConfig;
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub enum OsCommand {
    /// set up the disk of this machine and open its `/var` (D19.6).
    Setup,
    /// wait for an admin's approval and join the cluster of a seed (D19.5).
    Enroll {
        #[arg(long, value_name = "FILE", help = "The seed; deleted after joining")]
        seed: PathBuf,
    },
}

pub async fn handle(command: &OsCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        OsCommand::Setup => setup::run(),
        OsCommand::Enroll { seed } => {
            let db = Db::open(config)?;
            daemon::enroll::enroll(&db, config, seed).await?;
            crate::init::finish_setup(db, config)
        }
    }
}
