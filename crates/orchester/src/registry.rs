//! `orchester registry login|list|logout`: what the nodes log in to private
//! registries with. The credentials are secrets of a space or the cluster
//! that no container can read.

use anyhow::Context;
use clap::{Args, Subcommand};
use orchester_config::AppConfig;
use std::io::IsTerminal;
use types::{
    ControlRequest, ControlResponse, RegistryCredentials, SecretEntry, SecretPath, SpacePath,
};
use zeroize::Zeroizing;

use crate::connection::{Connection, unexpected};
use crate::secrets::{self, SecretsArgs};

#[derive(Subcommand, Debug)]
pub enum RegistryCommand {
    /// let the nodes pull private images from a registry.
    Login {
        #[arg(help = "The registry, e.g. ghcr.io; docker.io for Docker Hub")]
        registry: String,
        #[arg(short, long, help = "The user name; asked for if left out")]
        username: Option<String>,
        #[arg(
            long,
            help = "Read the password or token from stdin, e.g. in a pipeline"
        )]
        password_stdin: bool,
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        common: SecretsArgs,
    },
    /// list the registries the nodes log in to.
    List {
        #[command(flatten)]
        common: SecretsArgs,
    },
    /// forget the credentials for a registry.
    Logout {
        #[arg(help = "The registry, e.g. ghcr.io")]
        registry: String,
        #[command(flatten)]
        scope: ScopeArgs,
        #[command(flatten)]
        common: SecretsArgs,
    },
}

#[derive(Args, Debug)]
pub struct ScopeArgs {
    #[arg(
        long,
        help = "Only for the containers in this space and the spaces below it"
    )]
    pub space: Option<SpacePath>,
}

pub async fn handle(command: &RegistryCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        RegistryCommand::Login {
            registry,
            username,
            password_stdin,
            scope,
            common,
        } => {
            let registry = types::canonical(registry);
            let path = secret_path(registry, scope)?;
            let username = match username {
                Some(username) => username.clone(),
                None => ask_username(registry)?,
            };
            if !password_stdin && !std::io::stdin().is_terminal() {
                anyhow::bail!("Pass the password on stdin with --password-stdin");
            }
            let password = secrets::read_value(&format!("Password or token for {registry}"))?;
            anyhow::ensure!(!password.is_empty(), "The password is empty");
            let credentials = RegistryCredentials {
                registry: registry.to_owned(),
                username,
                password: password.as_str().to_owned(),
            };
            let value = Zeroizing::new(serde_json::to_string(&credentials)?);
            secrets::store(&path, &value, common, config).await?;
            println!(
                "The nodes log in to {registry} as {}{}",
                credentials.username,
                scope_text(scope.space.as_ref())
            );
            Ok(())
        }
        RegistryCommand::List { common } => {
            let connection = Connection::open(&common.target, &common.root_key, config).await?;
            let answer = connection
                .ask(&ControlRequest::Secrets { scope: None })
                .await;
            connection.close().await;
            match answer? {
                ControlResponse::Secrets { secrets } => print!("{}", render(&secrets)),
                response => return unexpected(response),
            }
            Ok(())
        }
        RegistryCommand::Logout {
            registry,
            scope,
            common,
        } => {
            let registry = types::canonical(registry);
            let path = secret_path(registry, scope)?;
            let missing = format!(
                "There are no credentials for {registry}{}. `orchester registry list` shows them",
                scope_text(scope.space.as_ref())
            );
            secrets::forget(&path, &missing, common, config).await?;
            println!(
                "Forgot the credentials for {registry}{}",
                scope_text(scope.space.as_ref())
            );
            Ok(())
        }
    }
}

fn secret_path(registry: &str, scope: &ScopeArgs) -> anyhow::Result<SecretPath> {
    Ok(SecretPath {
        scope: scope.space.clone(),
        name: types::registry_secret_name(registry).map_err(anyhow::Error::msg)?,
    })
}

fn scope_text(space: Option<&SpacePath>) -> String {
    space.map_or_else(String::new, |space| format!(" for images in {space}"))
}

fn ask_username(registry: &str) -> anyhow::Result<String> {
    if !std::io::stdin().is_terminal() {
        anyhow::bail!("Pass the user name with --username");
    }
    inquire::Text::new(&format!("User name for {registry}:"))
        .prompt()
        .context("Could not read the user name")
}

fn render(secrets: &[SecretEntry]) -> String {
    let mut rows: Vec<(String, String)> = secrets
        .iter()
        .filter_map(|secret| {
            let registry = types::registry_of_secret(&secret.path.name)?;
            let space = secret.path.scope.as_ref();
            let space = space.map_or_else(|| "(all)".to_owned(), ToString::to_string);
            Some((registry, space))
        })
        .collect();
    rows.sort();
    let width = rows.iter().map(|(registry, _)| registry.len());
    let width = width.max().unwrap_or(0).max("REGISTRY".len());
    let mut table = format!("{:<width$}  SPACE\n", "REGISTRY");
    for (registry, space) in rows {
        table.push_str(&format!("{registry:<width$}  {space}\n"));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_names_registries_and_leaves_out_other_secrets() {
        let entry = |path: &str| SecretEntry {
            path: path.parse().unwrap(),
            generation: 1,
            version: [0; 32],
        };

        let table = render(&[
            entry("my-app/__registry_registry___5000"),
            entry("db_password"),
            entry("__registry_ghcr_io"),
        ]);

        assert_eq!(
            table,
            "REGISTRY       SPACE\n\
             ghcr.io        (all)\n\
             registry:5000  my-app\n"
        );
    }
}
