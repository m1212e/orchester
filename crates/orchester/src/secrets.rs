use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum SecretsCommand {
    /// set a secret, read from stdin.
    Set {
        #[arg(help = "The path of the secret, e.g. my-app/db_password")]
        path: String,
    },
    /// list the secrets, without their values.
    List {
        #[arg(help = "Only list the secrets in this space")]
        scope: Option<String>,
    },
    /// delete a secret.
    Delete {
        #[arg(help = "The path of the secret")]
        path: String,
    },
}

pub fn handle(command: &SecretsCommand) -> anyhow::Result<()> {
    crate::not_implemented(match command {
        SecretsCommand::Set { .. } => "secrets set",
        SecretsCommand::List { .. } => "secrets list",
        SecretsCommand::Delete { .. } => "secrets delete",
    })
}
