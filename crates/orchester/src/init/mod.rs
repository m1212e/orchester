pub(crate) mod service;

use clap::Args;
use db::Db;
use inquire::{InquireError, Select};
use orchester_config::AppConfig;
use ssh_key::{Algorithm, AuthorizedKeys, HashAlg, PublicKey};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::install::{self, InstallArgs};
use crate::known_nodes;
use crate::node_user;
use crate::remote::{Remote, RemoteArgs};
use daemon::cluster_id::ClusterId;
use daemon::node_identity;
use daemon::node_info::NodeInfo;

#[derive(Args, Debug)]
pub struct InitArgs {
    #[arg(
        help = "Initialize the cluster on another machine, as [user@]host, reached over SSH. Without it, this machine is initialized"
    )]
    pub(crate) target: Option<String>,
    #[arg(
        name = "pubkey",
        long,
        // `node_user` passes it on again.
        overrides_with = "pubkey",
        help = "The file with the public key to use as the root key of this cluster (- reads it from stdin)"
    )]
    pub(crate) pubkey: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) remote: RemoteArgs,
    #[command(flatten)]
    pub(crate) install: InstallArgs,
}

pub async fn handle(init_args: &InitArgs, config: &AppConfig) -> anyhow::Result<()> {
    match &init_args.target {
        Some(target) => init_remote(init_args, target, config),
        None => init_local(init_args, config),
    }
}

/// Initializes the cluster on this machine.
fn init_local(init_args: &InitArgs, config: &AppConfig) -> anyhow::Result<()> {
    let pubkey = match &init_args.pubkey {
        Some(path) => ensure_ed25519(read_pubkey(path)?)?,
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

            let keys = entries
                .into_iter()
                .map(|entry| entry.public_key().clone())
                .collect();
            pick_key(only_ed25519(keys, "authorized_keys")?)?
        }
    };

    if let Some(user) = node_user::instead_of_root()? {
        return user.set_up(&["--pubkey", "-"], &pubkey.to_openssh()?);
    }

    let db = Db::open(config)?;

    let algo = pubkey.key_data().algorithm();
    let node_id = node_identity::load_or_create(&db)?.public();
    let cluster_id = ClusterId::founded_by(node_id);
    db.enter_cluster(&pubkey, cluster_id.as_bytes(), None)?;

    tracing::info!(%algo, %cluster_id, "initialized cluster");

    finish_setup(db, config)
}

/// Who starts the daemon and the helper on this machine.
#[derive(Debug, PartialEq, Eq)]
enum Services {
    /// Their services are part of the system (`managed`, §27).
    OfTheSystem,
    /// Root, who runs this as the node's user (`node_user`).
    ByRoot,
    /// Nobody: a debug build is started by hand.
    None,
    /// orchester registers both.
    Register,
}

fn services(config: &AppConfig, debug_build: bool, part_of_setup: bool) -> Services {
    if config.managed {
        Services::OfTheSystem
    } else if part_of_setup {
        Services::ByRoot
    } else if debug_build {
        Services::None
    } else {
        Services::Register
    }
}

/// The last steps of setting up a node, once it has its root key: creates
/// the node key, starts the daemon as a service and prints what another
/// machine needs to reach the node.
pub(crate) fn finish_setup(db: Db, config: &AppConfig) -> anyhow::Result<()> {
    // Created here, not on the first daemon start, so the node id can be
    // reported.
    let info = NodeInfo {
        node_id: node_identity::load_or_create(&db)?.public(),
        iroh_port: config.iroh_port,
        cluster_id: ClusterId::load(&db)?,
    };

    let root_key = db
        .root_key()
        .get()?
        .map(|key| key.to_openssh())
        .transpose()?
        .unwrap_or_default();

    // The service starts the daemon, which needs the database.
    drop(db);

    match services(
        config,
        cfg!(debug_assertions),
        node_user::is_part_of_setup(),
    ) {
        Services::OfTheSystem => tracing::info!("this system brings its own orchester services"),
        Services::ByRoot => {}
        Services::None => tracing::info!(
            "skipping systemd user service registration in a debug build; \
             start the daemon manually with `orchester daemon`"
        ),
        Services::Register => {
            if let Err(e) = service::register_daemon_user_service() {
                tracing::warn!(
                    error = %e,
                    "failed to register the orchester daemon as a systemd user service; \
                     you can start it manually with `orchester daemon`"
                );
            }
            crate::helper::install_for_this_user(root_key);
        }
    }

    // What another machine needs to reach this node; a remote init or join
    // reads it.
    print!("{}", info.render());

    Ok(())
}

/// Initializes the cluster on another machine over SSH, with a root key
/// from this machine, and remembers how to reach the new node.
fn init_remote(init_args: &InitArgs, target: &str, config: &AppConfig) -> anyhow::Result<()> {
    let remote = Remote::new(target, &init_args.remote)?;
    let pubkey = root_key_from_agent(init_args.pubkey.as_deref())?;
    install::ensure(&remote, &init_args.install)?;

    let info = remote.init(&pubkey)?;
    known_nodes::remember(config, &remote, &info)?;
    eprintln!(
        "The cluster is ready. Add servers with `orchester join <server>`, deploy with `orchester deploy <directory>`, and watch it with `orchester status`."
    );
    Ok(())
}

/// The root key the admin works with: the one in the given public key file,
/// or one of the keys in the SSH agent.
pub(crate) fn root_key_from_agent(pubkey: Option<&Path>) -> anyhow::Result<PublicKey> {
    key_from_agent(pubkey, "root key")
}

/// A key to sign with, as [`root_key_from_agent`] picks it; `label` names
/// it in the message saying which key is used.
pub(crate) fn key_from_agent(pubkey: Option<&Path>, label: &str) -> anyhow::Result<PublicKey> {
    let key = match pubkey {
        Some(path) => ensure_ed25519(read_pubkey(path)?)?,
        None => {
            let mut keys = agent_keys()?;
            if keys.len() == 1 {
                keys.remove(0)
            } else {
                pick_key(keys)?
            }
        }
    };

    eprintln!("Using {label} {}", describe_key(&key));
    Ok(key)
}

pub(crate) fn read_pubkey(path: &Path) -> anyhow::Result<PublicKey> {
    let (content, source) = if path == Path::new("-") {
        let mut content = String::new();
        std::io::stdin().read_to_string(&mut content)?;
        (content, "stdin".to_owned())
    } else {
        (std::fs::read_to_string(path)?, path.display().to_string())
    };

    PublicKey::from_openssh(&content).map_err(|e| {
        anyhow::anyhow!(
            "Failed to read public key from {source}: {e}. Make sure it is a valid pub key file!"
        )
    })
}

/// The public keys held by this machine's SSH agent.
pub(crate) fn agent_keys() -> anyhow::Result<Vec<PublicKey>> {
    let output = Command::new("ssh-add")
        .arg("-L")
        .output()
        .map_err(|e| anyhow::anyhow!("Failed to run ssh-add: {e}"))?;

    let keys: Vec<PublicKey> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| PublicKey::from_openssh(line).ok())
        .collect();

    if keys.is_empty() {
        anyhow::bail!(
            "No keys found in the SSH agent. Add one with `ssh-add`, or add a path to a public key file using the --pubkey flag instead."
        );
    }

    only_ed25519(keys, "the SSH agent")
}

/// Whether a key can be the root key: Ed25519, like the node keys and the
/// iroh documents it signs for, kept in a file or on a FIDO hardware key.
fn is_ed25519(key: &PublicKey) -> bool {
    matches!(key.algorithm(), Algorithm::Ed25519 | Algorithm::SkEd25519)
}

/// The root key must be Ed25519 (`ssh-ed25519` or `sk-ssh-ed25519`).
pub(crate) fn ensure_ed25519(key: PublicKey) -> anyhow::Result<PublicKey> {
    if !is_ed25519(&key) {
        anyhow::bail!(
            "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key, but this is a {} key. Create one with `ssh-keygen -t ed25519`.",
            key.algorithm()
        );
    }
    Ok(key)
}

/// Keeps the Ed25519 keys (plain or FIDO), and fails if there are none.
fn only_ed25519(keys: Vec<PublicKey>, source: &str) -> anyhow::Result<Vec<PublicKey>> {
    let found = keys.len();
    let keys: Vec<PublicKey> = keys.into_iter().filter(is_ed25519).collect();
    if keys.is_empty() {
        anyhow::bail!(
            "Only Ed25519 keys (ssh-ed25519 or sk-ssh-ed25519) can be the root key, and none of the {found} keys in {source} is one. Create one with `ssh-keygen -t ed25519` and add it there."
        );
    }
    Ok(keys)
}

/// Lets the user choose one of the given keys.
fn pick_key(keys: Vec<PublicKey>) -> anyhow::Result<PublicKey> {
    // inquire reports a closed stdin as a cancellation, so check
    // for a terminal up front to give an accurate error.
    if !std::io::stdin().is_terminal() {
        anyhow::bail!(
            "Cannot prompt for a key without a terminal. Add a path to a public key file using the --pubkey flag instead."
        );
    }

    let selection_prompt = Select::new(
        "Select the key to use as the root key of this cluster:",
        keys.iter().map(describe_key).collect(),
    );

    // Select by index: two keys can share the same description.
    match selection_prompt.raw_prompt() {
        Ok(choice) => Ok(keys
            .into_iter()
            .nth(choice.index)
            .expect("selected index is within the offered keys")),
        Err(InquireError::OperationCanceled | InquireError::OperationInterrupted) => {
            anyhow::bail!("Selection cancelled by user.")
        }
        Err(e) => Err(e.into()),
    }
}

/// One-line label for a key in the picker: algorithm, fingerprint and, if
/// present, the key's comment.
pub(crate) fn describe_key(key: &PublicKey) -> String {
    let algo = key.algorithm();
    let fingerprint = key.fingerprint(HashAlg::Sha256);
    match key.comment() {
        "" => format!("{algo} {fingerprint}"),
        comment => format!("{algo} {fingerprint} ({comment})"),
    }
}

#[cfg(test)]
mod tests {
    use super::{Services, describe_key, ensure_ed25519, only_ed25519, services};
    use orchester_config::AppConfig;
    use ssh_key::public::{Ed25519PublicKey, KeyData, RsaPublicKey, SkEd25519};
    use ssh_key::{Mpint, PublicKey};

    fn test_key(byte: u8, comment: &str) -> PublicKey {
        PublicKey::new(KeyData::Ed25519(Ed25519PublicKey([byte; 32])), comment)
    }

    #[test]
    fn a_managed_machine_registers_no_service() {
        let mut config = AppConfig::default();
        assert_eq!(services(&config, false, false), Services::Register);
        assert_eq!(services(&config, false, true), Services::ByRoot);

        config.managed = true;
        assert_eq!(services(&config, false, false), Services::OfTheSystem);
        assert_eq!(services(&config, true, false), Services::OfTheSystem);
    }

    #[test]
    fn describe_key_includes_fingerprint_and_comment() {
        let label = describe_key(&test_key(1, "alice@laptop"));

        assert!(label.starts_with("ssh-ed25519 SHA256:"));
        assert!(label.ends_with(" (alice@laptop)"));
    }

    #[test]
    fn describe_key_distinguishes_keys_with_the_same_comment() {
        assert_ne!(
            describe_key(&test_key(1, "")),
            describe_key(&test_key(2, ""))
        );
    }

    fn rsa_key() -> PublicKey {
        let number = Mpint::from_positive_bytes(&[3]).unwrap();
        PublicKey::new(
            KeyData::Rsa(RsaPublicKey {
                e: number.clone(),
                n: number,
            }),
            "",
        )
    }

    #[test]
    fn only_ed25519_keys_can_be_the_root_key() {
        assert!(ensure_ed25519(test_key(1, "")).is_ok());

        let error = ensure_ed25519(rsa_key()).unwrap_err();
        assert!(error.to_string().contains("Only Ed25519 keys"));
    }

    #[test]
    fn the_agent_keys_are_narrowed_to_ed25519() {
        let keys = only_ed25519(vec![rsa_key(), test_key(1, "a")], "x").unwrap();

        assert_eq!(keys, [test_key(1, "a")]);
        assert!(only_ed25519(vec![rsa_key()], "x").is_err());
    }

    fn sk_key(byte: u8) -> PublicKey {
        PublicKey::new(
            KeyData::SkEd25519(SkEd25519::new(Ed25519PublicKey([byte; 32]), "ssh:")),
            "",
        )
    }

    #[test]
    fn ensure_ed25519_accepts_an_sk_ed25519_key() {
        assert_eq!(ensure_ed25519(sk_key(1)).unwrap(), sk_key(1));
    }

    #[test]
    fn only_ed25519_keeps_sk_ed25519_keys() {
        let keys = only_ed25519(vec![rsa_key(), test_key(1, "a"), sk_key(2)], "x").unwrap();

        assert_eq!(keys, [test_key(1, "a"), sk_key(2)]);
    }
}
