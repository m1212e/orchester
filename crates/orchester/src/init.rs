use clap::Args;
use db::Db;
use inquire::Select;
use ssh_key::{AuthorizedKeys, PublicKey};
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct InitArgs {
    #[arg(
        name = "pubkey",
        long,
        help = "The file with the public key of the admin key to init this cluster with"
    )]
    pub(crate) pubkey: Option<PathBuf>,
}

pub async fn handle(init_args: &InitArgs, db: &Db) -> anyhow::Result<()> {
    let pubkey = match &init_args.pubkey {
        Some(path) => PublicKey::from_openssh(&std::fs::read_to_string(path)?).map_err(|e| {
            anyhow::anyhow!("Failed to read public key from {}: {}. Make sure it is a valid pub key file!", path.display(), e)
        })?,
        None => {
            let authorized_keys_path = dirs::home_dir()
                .ok_or_else(|| anyhow::anyhow!("Could not determine home directory"))?
                .join(".ssh")
                .join("authorized_keys");

            let entries = AuthorizedKeys::read_file(&authorized_keys_path).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to read authorized keys from {}: {}. Add a path to a public key file using the --pubkey flag instead.",
                    authorized_keys_path.display(),
                    e
                )
            })?;

            if entries.is_empty() {
                anyhow::bail!(
                    "No keys found in {}. Please add a path to a public key file using the --pubkey flag instead.",
                    authorized_keys_path.display()
                );
            }

            let options: Vec<(PublicKey, String)> = entries
                .into_iter()
                .map(|entry| {
                    let key = entry.public_key().clone();
                    let comment = key.comment().to_string();
                    let algo = key.algorithm();
                    (
                        key,
                        if comment.is_empty() {
                            algo.to_string()
                        } else {
                            format!("{} ({})", algo, comment)
                        },
                    )
                })
                .collect();

            let selection_prompt = Select::new(
                "Select the SSH key to initialize the cluster:",
                options.iter().map(|(_, desc)| desc.clone()).collect(),
            );

            match selection_prompt.prompt() {
                Ok(choice) => {
                    options
                        .into_iter()
                        .find(|(_, desc)| desc.as_str() == choice)
                        .expect("Find of same vec should never fail")
                        .0
                }
                Err(_) => anyhow::bail!("Selection cancelled by user."),
            }
        }
    };

    let algo = pubkey.key_data().algorithm();
    db.ssh_pubkey().set(pubkey)?;

    tracing::info!(%algo, "initialized cluster admin key");

    if cfg!(debug_assertions) {
        tracing::info!(
            "skipping systemd user service registration in a debug build; \
             start the daemon manually with `orchester daemon`"
        );
    } else if let Err(e) = crate::service::register_daemon_user_service() {
        tracing::warn!(
            error = %e,
            "failed to register the orchester daemon as a systemd user service; \
             you can start it manually with `orchester daemon`"
        );
    }

    Ok(())
}
