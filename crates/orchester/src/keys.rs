use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand, Debug)]
pub enum KeysCommand {
    /// let a key manage the cluster, within the scope it is given.
    Add {
        #[arg(help = "The name of the key")]
        name: String,
        #[arg(
            long,
            help = "The public key file to add [default: a new key is generated]"
        )]
        pubkey: Option<PathBuf>,
    },
    /// list the keys that can manage the cluster.
    List,
    /// stop a key from managing the cluster.
    Revoke {
        #[arg(help = "The name of the key")]
        name: String,
    },
}

pub fn handle(command: &KeysCommand) -> anyhow::Result<()> {
    crate::not_implemented(match command {
        KeysCommand::Add { .. } => "keys add",
        KeysCommand::List => "keys list",
        KeysCommand::Revoke { .. } => "keys revoke",
    })
}
