//! `orchester secrets set|list|delete` (D10.3): values are encrypted on the
//! admin's machine to the cluster secrets key and never printed, logged or
//! put in an error.

use anyhow::Context;
use clap::{Args, Subcommand};
use orchester_config::AppConfig;
use state::Operation;
use std::io::{IsTerminal, Read};
use types::{ObjectKey, SecretEntry, SecretPath, SpacePath};
use zeroize::Zeroizing;

use crate::iroh_client;
use crate::known_nodes;
use crate::node_api::{ControlSocket, NodeApi};
use crate::ops;
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::{RootKeyArgs, SigningKey};

#[derive(Subcommand, Debug)]
pub enum SecretsCommand {
    /// set a secret, read from stdin.
    Set {
        #[arg(help = "The path of the secret, e.g. my-app/db_password")]
        path: SecretPath,
        #[command(flatten)]
        common: SecretsArgs,
    },
    /// list the secrets, without their values.
    List {
        #[arg(help = "Only list the secrets in this space")]
        scope: Option<SpacePath>,
        #[command(flatten)]
        common: SecretsArgs,
    },
    /// delete a secret.
    Delete {
        #[arg(help = "The path of the secret")]
        path: SecretPath,
        #[command(flatten)]
        common: SecretsArgs,
    },
}

#[derive(Args, Debug)]
pub struct SecretsArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(command: &SecretsCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        SecretsCommand::Set { path, common } => {
            if types::is_registry_secret(&path.name) {
                anyhow::bail!("Use `orchester registry login` for the credentials of a registry");
            }
            let value = read_value(&format!("Value of {path}"))?;
            store(path, &value, common, config).await?;
            println!("Set secret {path}");
            Ok(())
        }
        SecretsCommand::List { scope, common } => list(scope.as_ref(), common, config).await,
        SecretsCommand::Delete { path, common } => {
            forget(path, &format!("No secret named {path}"), common, config).await?;
            println!("Deleted secret {path}");
            Ok(())
        }
    }
}

/// The newest generation of the cluster secrets key, as a node reports it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct KeyState {
    /// 0 while the cluster has no secrets key.
    pub(crate) generation: u32,
    pub(crate) recipient: Option<String>,
}

impl KeyState {
    /// `<generation> <recipient>`, or `0 -` without a key: what
    /// `op secrets-key --local` prints.
    pub(crate) fn format(&self) -> String {
        format!(
            "{} {}",
            self.generation,
            self.recipient.as_deref().unwrap_or("-")
        )
    }

    pub(crate) fn parse(text: &str) -> anyhow::Result<Self> {
        let line = text.trim();
        let parsed = line.split_once(' ').and_then(|(generation, recipient)| {
            Some(Self {
                generation: generation.parse().ok()?,
                recipient: (recipient != "-").then(|| recipient.to_owned()),
            })
        });
        parsed.with_context(|| format!("Not a secrets key: `{line}`"))
    }
}

/// The value of a secret, which `what` names: without echo from a terminal, else stdin with
/// one trailing newline stripped.
pub(crate) fn read_value(what: &str) -> anyhow::Result<Zeroizing<String>> {
    let value = if std::io::stdin().is_terminal() {
        Zeroizing::new(
            inquire::Password::new(&format!("{what}:"))
                .without_confirmation()
                .prompt()
                .context("Could not read the value")?,
        )
    } else {
        let mut text = Zeroizing::new(String::new());
        std::io::stdin()
            .read_to_string(&mut text)
            .context("Could not read the value from stdin")?;
        strip_newline(text)
    };
    if value.len() > state::MAX_SECRET_VALUE {
        anyhow::bail!(
            "{what}: it is larger than {} KiB",
            state::MAX_SECRET_VALUE / 1024
        );
    }
    Ok(value)
}

/// Without one trailing `\n` (or `\r\n`).
fn strip_newline(mut text: Zeroizing<String>) -> Zeroizing<String> {
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    text
}

/// The `SetSecret` of `value`, encrypted to the newest generation `key`.
pub(crate) fn secret_operation(
    path: &SecretPath,
    value: &[u8],
    key: &KeyState,
    seq: u64,
) -> anyhow::Result<Operation> {
    let recipient = key
        .recipient
        .as_deref()
        .context("The cluster has no secrets key")?;
    Ok(Operation::SetSecret {
        path: path.clone(),
        generation: key.generation,
        ciphertext: state::secrets::encrypt(recipient, value)?,
        seq,
    })
}

/// A new generation of the secrets key, wrapped to every node in
/// `members`: the operation and the new recipient. The identity is
/// forgotten once this returns.
pub(crate) fn new_generation(
    generation: u32,
    members: &[[u8; 32]],
    seq: u64,
) -> anyhow::Result<(Operation, String)> {
    if members.is_empty() {
        anyhow::bail!("The cluster lists no members to give the secrets key to");
    }
    let identity = state::secrets::generate();
    let recipient = state::secrets::recipient_of(&identity);
    let wrapped = members
        .iter()
        .map(|member| Ok((*member, state::secrets::wrap(&identity, member)?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok((
        Operation::SetSecretsKey {
            generation,
            recipient: recipient.clone(),
            wrapped,
            seq,
        },
        recipient,
    ))
}

/// The node ids in the first column of `nodes` output.
pub(crate) fn node_ids_of(table: &str) -> Vec<[u8; 32]> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next())
        .filter_map(|id| id.parse::<iroh::PublicKey>().ok())
        .map(|id| *id.as_bytes())
        .collect()
}

/// What `secrets set` needs from a node: the newest secrets key and the
/// members' node ids.
async fn cluster_view(
    target: &TargetArgs,
    config: &AppConfig,
    signer: &SigningKey,
) -> anyhow::Result<(KeyState, Vec<[u8; 32]>)> {
    async fn from(node: &impl NodeApi) -> anyhow::Result<(KeyState, Vec<[u8; 32]>)> {
        let (generation, recipient) = node.secrets_key().await?;
        let members = node.nodes().await?.iter().map(|n| n.node_id).collect();
        Ok((
            KeyState {
                generation,
                recipient,
            },
            members,
        ))
    }
    if target.local {
        return from(&ControlSocket(config.control_socket_path())).await;
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    if target.iroh {
        let client = iroh_client::connect_any(config, &known, None, signer).await?;
        let view = from(&client).await;
        client.close().await;
        return view;
    }
    on_any_node(target, &known, None, |remote: &Remote| {
        Ok((remote.secrets_key()?, node_ids_of(&remote.nodes()?)))
    })
}

/// Signs and submits the first generation of the secrets key, wrapped to
/// the members, and returns it.
async fn first_generation(
    members: &[[u8; 32]],
    args: &SecretsArgs,
    config: &AppConfig,
    signer: &SigningKey,
) -> anyhow::Result<KeyState> {
    let recipient = std::sync::Mutex::new(None);
    let (_, status) = ops::submit_as(
        &args.target,
        config,
        signer,
        ObjectKey::SecretsKey,
        |seq, live| {
            if live {
                anyhow::bail!(
                    "Another secrets key was set at the same time. Run the command again."
                );
            }
            let (operation, new) = new_generation(1, members, seq)?;
            *recipient.lock().expect("recipient lock is not poisoned") = Some(new);
            Ok(operation)
        },
    )
    .await?;
    ops::expect_applied(&"The secrets key", status, "secrets key")?;
    Ok(KeyState {
        generation: 1,
        recipient: recipient
            .into_inner()
            .expect("recipient lock is not poisoned"),
    })
}

/// Encrypts `value` to the cluster and submits it as the secret `path`.
pub(crate) async fn store(
    path: &SecretPath,
    value: &Zeroizing<String>,
    args: &SecretsArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let signer = args.root_key.resolve(config)?;
    let (mut key, members) = cluster_view(&args.target, config, &signer).await?;
    if key.recipient.is_none() {
        key = first_generation(&members, args, config, &signer).await?;
    }
    let (_, status) = ops::submit_as(
        &args.target,
        config,
        &signer,
        ObjectKey::Secret(path.clone()),
        |seq, _| secret_operation(path, value.as_bytes(), &key, seq),
    )
    .await?;
    ops::expect_applied(path, status, "secret")?;
    Ok(())
}

/// Deletes the secret `path`, or fails with `missing` if there is none.
pub(crate) async fn forget(
    path: &SecretPath,
    missing: &str,
    args: &SecretsArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::Secret(path.clone()),
        |seq, live| {
            if !live {
                anyhow::bail!("{missing}");
            }
            Ok(Operation::DeleteSecret {
                path: path.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(path, status, "deletion")?;
    Ok(())
}

async fn list(
    scope: Option<&SpacePath>,
    args: &SecretsArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    if args.target.local {
        let secrets = ControlSocket(config.control_socket_path())
            .secrets(scope.cloned())
            .await?;
        print!("{}", render(&secrets));
        return Ok(());
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    if args.target.iroh {
        let signer = args.root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let secrets = client.secrets(scope.cloned()).await;
        client.close().await;
        print!("{}", render(&secrets?));
        return Ok(());
    }
    let table = on_any_node(&args.target, &known, None, |remote| {
        remote.secrets_list(scope)
    })?;
    print!("{table}");
    Ok(())
}

/// What `node remove` does about the secrets key (D10.4), once the node
/// `removed` is out: with `rotate`, signs the next generation wrapped to
/// the remaining members and names the secrets still encrypted to older
/// ones; without, says what the removed node can still read.
pub(crate) async fn after_removal(
    removed: &iroh::PublicKey,
    rotate: bool,
    target: &TargetArgs,
    config: &AppConfig,
    signer: &SigningKey,
) -> anyhow::Result<()> {
    let view = cluster_view(target, config, signer).await;
    if !rotate {
        // Only a hint: the removal itself is done.
        if view.is_ok_and(|(key, _)| key.recipient.is_some()) {
            println!(
                "The removed node keeps the secrets it could read. Pass --rotate-secrets-key to stop it reading new ones."
            );
        }
        return Ok(());
    }
    let (key, mut members) = view?;
    if key.recipient.is_none() {
        println!("The cluster has no secrets key yet; there is nothing to rotate.");
        return Ok(());
    }
    members.retain(|member| member != removed.as_bytes());
    let generation = key.generation + 1;
    let (_, status) = ops::submit_as(target, config, signer, ObjectKey::SecretsKey, |seq, _| {
        Ok(new_generation(generation, &members, seq)?.0)
    })
    .await?;
    ops::expect_applied(&"The secrets key", status, "new secrets key")?;
    println!("Started generation {generation} of the secrets key");
    let secrets = all_secrets(target, config, signer).await?;
    if let Some(text) = still_readable(&secrets, generation) {
        println!("{text}");
    }
    Ok(())
}

/// The sentence naming the secrets encrypted to a generation before
/// `newest`, if there are any.
pub(crate) fn still_readable(secrets: &[(SecretPath, u32)], newest: u32) -> Option<String> {
    let mut old: Vec<String> = secrets
        .iter()
        .filter(|(_, generation)| *generation < newest)
        .map(|(path, _)| path.to_string())
        .collect();
    old.sort();
    (!old.is_empty()).then(|| {
        format!(
            "These secrets are still readable by the removed node until you set them again: {}",
            old.join(", ")
        )
    })
}

/// Every secret with its generation.
async fn all_secrets(
    target: &TargetArgs,
    config: &AppConfig,
    signer: &SigningKey,
) -> anyhow::Result<Vec<(SecretPath, u32)>> {
    let entries = |secrets: Vec<SecretEntry>| {
        secrets
            .into_iter()
            .map(|secret| (secret.path, secret.generation))
            .collect()
    };
    if target.local {
        let socket = ControlSocket(config.control_socket_path());
        return Ok(entries(socket.secrets(None).await?));
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    if target.iroh {
        let client = iroh_client::connect_any(config, &known, None, signer).await?;
        let secrets = client.secrets(None).await;
        client.close().await;
        return Ok(entries(secrets?));
    }
    let table = on_any_node(target, &known, None, |remote| remote.secrets_list(None))?;
    parse_table(&table)
}

/// The rows of [`render`]'s table.
pub(crate) fn parse_table(table: &str) -> anyhow::Result<Vec<(SecretPath, u32)>> {
    table
        .lines()
        .skip(1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut columns = line.split_whitespace();
            let parsed = (|| {
                let path = columns.next()?.parse().ok()?;
                let generation = columns.next()?.parse().ok()?;
                Some((path, generation))
            })();
            parsed.with_context(|| format!("Not a row of `secrets list`: `{line}`"))
        })
        .collect()
}

/// `SECRET  GENERATION`, sorted by path.
pub(crate) fn render(secrets: &[SecretEntry]) -> String {
    // Those for registries have a list of their own.
    let mut rows: Vec<(String, u32)> = secrets
        .iter()
        .filter(|secret| !types::is_registry_secret(&secret.path.name))
        .map(|secret| (secret.path.to_string(), secret.generation))
        .collect();
    rows.sort();
    let width = rows
        .iter()
        .map(|(path, _)| path.len())
        .chain(["SECRET".len()])
        .max()
        .unwrap_or(0);
    let mut table = format!("{:<width$}  GENERATION\n", "SECRET");
    for (path, generation) in rows {
        table.push_str(&format!("{path:<width$}  {generation}\n"));
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_value_is_encrypted_to_the_newest_recipient() {
        let old = state::secrets::generate();
        let newest = state::secrets::generate();
        let key = KeyState {
            generation: 2,
            recipient: Some(state::secrets::recipient_of(&newest)),
        };
        let path: SecretPath = "my-app/db_password".parse().unwrap();

        let operation = secret_operation(&path, b"hunter2", &key, 3).unwrap();

        let Operation::SetSecret {
            path: written,
            generation,
            ciphertext,
            seq,
        } = operation
        else {
            panic!("not a SetSecret: {operation:?}");
        };
        assert_eq!((written, generation, seq), (path, 2, 3));
        assert!(!ciphertext.windows(7).any(|w| w == b"hunter2"));
        assert_eq!(
            &*state::secrets::decrypt(&newest, &ciphertext).unwrap(),
            b"hunter2"
        );
        assert!(state::secrets::decrypt(&old, &ciphertext).is_err());
    }

    #[test]
    fn a_new_generation_is_wrapped_to_every_member() {
        let members: Vec<iroh::SecretKey> = (0..2).map(|_| iroh::SecretKey::generate()).collect();
        let ids: Vec<[u8; 32]> = members.iter().map(|m| *m.public().as_bytes()).collect();

        let (operation, recipient) = new_generation(1, &ids, 1).unwrap();

        let Operation::SetSecretsKey {
            generation,
            recipient: signed,
            wrapped,
            ..
        } = operation
        else {
            panic!("not a SetSecretsKey");
        };
        assert_eq!((generation, &signed), (1, &recipient));
        assert_eq!(wrapped.len(), 2);
        for (member, (id, ciphertext)) in members.iter().zip(&wrapped) {
            assert_eq!(id, member.public().as_bytes());
            let node = state::secrets::node_identity(&member.to_bytes()).unwrap();
            assert!(state::secrets::unwrap(&node, ciphertext, &recipient).is_some());
        }
        assert!(new_generation(1, &[], 1).is_err());
    }

    #[test]
    fn the_secrets_of_older_generations_are_named() {
        let path = |text: &str| -> SecretPath { text.parse().unwrap() };
        let secrets = [(path("x"), 2), (path("my-app/b"), 1), (path("a"), 1)];

        assert_eq!(
            still_readable(&secrets, 2).as_deref(),
            Some(
                "These secrets are still readable by the removed node until you set them again: a, my-app/b"
            )
        );
        assert_eq!(still_readable(&secrets, 1), None);
    }

    #[test]
    fn key_state_and_table_round_trip() {
        let none = KeyState {
            generation: 0,
            recipient: None,
        };
        assert_eq!(KeyState::parse(&none.format()).unwrap(), none);
        let some = KeyState {
            generation: 3,
            recipient: Some("age1abc".to_owned()),
        };
        assert_eq!(
            KeyState::parse(&format!("{}\n", some.format())).unwrap(),
            some
        );

        let entry = |path: &str, generation| SecretEntry {
            path: path.parse().unwrap(),
            generation,
            version: [0; 32],
        };
        assert_eq!(
            render(&[entry("x", 2), entry("my-app/db_password", 1)]),
            "SECRET              GENERATION\nmy-app/db_password  1\nx                   2\n"
        );
        assert_eq!(
            parse_table(&render(&[entry("x", 2), entry("my-app/db_password", 1)])).unwrap(),
            vec![
                ("my-app/db_password".parse().unwrap(), 1),
                ("x".parse().unwrap(), 2)
            ]
        );
        assert_eq!(
            strip_newline(Zeroizing::new("hunter2\r\n".to_owned())).as_str(),
            "hunter2"
        );
        assert_eq!(
            strip_newline(Zeroizing::new("a\n\n".to_owned())).as_str(),
            "a\n"
        );
    }
}
