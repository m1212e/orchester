//! `orchester keys`: delegated keys and their Biscuit tokens (§7, D4).

use anyhow::Context;
use clap::{Args, Subcommand};
use orchester_config::AppConfig;
use ssh_key::PublicKey;
use state::Operation;
use state::auth::{RIGHTS, datalog_date, key_text};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use types::{KeyEntry, ObjectKey, SpacePath, is_valid_segment};

use crate::init;
use crate::known_nodes;
use crate::op::Revocation;
use crate::ops;
use crate::remote::{TargetArgs, on_any_node};
use crate::root_key::{AgentSigner, RootPubkeyArgs, SigningKey};

#[derive(Subcommand, Debug)]
pub enum KeysCommand {
    /// let a key manage the cluster, within the scope it is given: mints its delegation token with the root key and records the key.
    Add {
        #[command(flatten)]
        add_args: Box<AddArgs>,
    },
    /// list the keys that can manage the cluster.
    List {
        #[command(flatten)]
        target: TargetArgs,
    },
    /// stop a key from managing the cluster: the operations it signed that apply now stay valid, every other one it signed or signs is refused.
    Revoke {
        #[arg(help = "The name of the key")]
        name: String,
        #[command(flatten)]
        target: TargetArgs,
        #[command(flatten)]
        root_key: RootPubkeyArgs,
    },
}

#[derive(Args, Debug)]
pub struct AddArgs {
    #[arg(help = "The name of the key: 1 to 63 characters a-z, 0-9 and `-`")]
    pub name: String,
    #[arg(
        long,
        help = "The public key file of the key to add [default: the key in the SSH agent that is not the root key]"
    )]
    pub pubkey: Option<PathBuf>,
    #[arg(
        long,
        value_delimiter = ',',
        value_parser = parse_right,
        help = "The rights the key gets, comma separated: deploy, host-access, secrets, pin, nodes, join, remove-node, cluster-config, upgrade (required)"
    )]
    pub allow: Vec<String>,
    #[arg(
        long,
        help = "A space prefix the key may act in, e.g. my-app; repeat for several; '*' for the whole cluster (required)"
    )]
    pub space: Vec<String>,
    #[arg(
        long,
        value_parser = humantime::parse_duration,
        help = "How long the token stays valid, e.g. 90d [default: until the key is revoked]"
    )]
    pub expires: Option<Duration>,
    #[arg(long, help = "Where to write the token [default: ./<name>.biscuit]")]
    pub out: Option<PathBuf>,
    #[command(flatten)]
    pub target: TargetArgs,
    #[arg(
        long,
        help = "The public key file of the root key, to pick it from the keys in the SSH agent [default: the key in the agent that is not --pubkey]",
        help_heading = "Root key"
    )]
    pub root_pubkey: Option<PathBuf>,
}

fn parse_right(text: &str) -> Result<String, String> {
    if RIGHTS.contains(&text) {
        Ok(text.to_owned())
    } else {
        Err(format!("unknown right; one of {}", RIGHTS.join(", ")))
    }
}

pub async fn handle(command: &KeysCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        KeysCommand::Add { add_args } => add(add_args, config).await,
        KeysCommand::List { target } => list(target, config).await,
        KeysCommand::Revoke {
            name,
            target,
            root_key,
        } => revoke(name, target, root_key, config).await,
    }
}

/// Where a key may act.
#[derive(Debug, Clone, PartialEq)]
pub enum Spaces {
    /// `--space '*'`: the whole cluster, space-less operations included.
    All,
    Prefixes(Vec<SpacePath>),
}

impl Spaces {
    fn parse(values: &[String]) -> anyhow::Result<Self> {
        if values.is_empty() {
            anyhow::bail!("Pass --space: the space prefixes the key may act in, or '*'");
        }
        if values.iter().any(|value| value == "*") {
            if values.len() > 1 {
                anyhow::bail!("--space '*' covers every space; pass it alone");
            }
            return Ok(Self::All);
        }
        let prefixes = values
            .iter()
            .map(|value| value.parse())
            .collect::<Result<Vec<SpacePath>, _>>()?;
        Ok(Self::Prefixes(prefixes))
    }

    /// As `RegisterKey` records it: empty for all spaces.
    fn recorded(&self) -> Vec<SpacePath> {
        match self {
            Self::All => vec![],
            Self::Prefixes(prefixes) => prefixes.clone(),
        }
    }
}

/// The Datalog source of a delegation token's root block (D4 "Root block of
/// a delegation token"). `expires` is in seconds since the Unix epoch.
pub fn root_block(
    key: &PublicKey,
    rights: &[String],
    spaces: &Spaces,
    expires: Option<u64>,
) -> String {
    let mut source = format!("holder(\"{}\");\n", key_text(key));
    for right in rights {
        source.push_str(&format!("right(\"{right}\");\n"));
    }
    match spaces {
        Spaces::All => source.push_str("all_spaces(true);\n"),
        Spaces::Prefixes(prefixes) => {
            for prefix in prefixes {
                source.push_str(&format!("space_prefix(\"{prefix}\");\n"));
            }
        }
    }
    if let Some(expires) = expires {
        source.push_str(&format!(
            "check if time($t), $t <= {};\n",
            datalog_date(expires)
        ));
    }
    source
}

async fn add(args: &AddArgs, config: &AppConfig) -> anyhow::Result<()> {
    if !is_valid_segment(&args.name) {
        anyhow::bail!(
            "`{}` is not a valid key name: 1 to 63 characters a-z, 0-9 and `-`, not starting or ending with `-`",
            args.name
        );
    }
    if args.allow.is_empty() {
        anyhow::bail!("Pass --allow: the rights the key gets, e.g. --allow deploy");
    }
    let spaces = Spaces::parse(&args.space)?;
    let (root, key) = pick_keys(args)?;
    let signer = AgentSigner::new(&root)?;

    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let expires_at = args
        .expires
        .map(|validity| (now + validity).as_millis() as u64);
    let source = root_block(&key, &args.allow, &spaces, expires_at.map(|ms| ms / 1000));
    let token = biscuit_auth::Biscuit::builder()
        .code(&source)
        .and_then(|builder| builder.build(&signer))
        .map_err(|e| anyhow::anyhow!("Could not sign the delegation token: {e}"))?;
    let revocation_id = token
        .revocation_identifiers()
        .into_iter()
        .next()
        .context("The token has no revocation id")?;
    let out = args
        .out
        .clone()
        .unwrap_or_else(|| PathBuf::from(format!("{}.biscuit", args.name)));
    // The root key goes with the token: a node joined with a token of this
    // key learns the root key from it (D4.8).
    let contents = crate::root_key::token_file(&token.to_base64()?, &root)?;
    // Under another name until the key is registered: `out` may hold the
    // token of the key that has this name now.
    let mut unregistered = out.clone().into_os_string();
    unregistered.push(".new");
    write_private(Path::new(&unregistered), contents.as_bytes())?;

    let root_signer = SigningKey::agent(root);
    let name = args.name.clone();
    let taken = std::cell::Cell::new(false);
    let submitted = ops::submit_as(
        &args.target,
        config,
        &root_signer,
        ObjectKey::Key(name.clone()),
        |seq, live| {
            // Replacing the entry would leave the old token valid, with no
            // name left to revoke it by.
            taken.set(live);
            anyhow::ensure!(
                !live,
                "There is already a key named {name}. Revoke it first with `orchester keys revoke {name}`, or pick another name."
            );
            Ok(Operation::RegisterKey {
                name: name.clone(),
                key: key_text(&key),
                rights: args.allow.clone(),
                spaces: spaces.recorded(),
                expires_at,
                revocation_id: revocation_id.clone(),
                seq,
            })
        },
    )
    .await;
    if taken.get() {
        // Nothing was registered; the token is of no use.
        let _ = std::fs::remove_file(&unregistered);
    } else {
        std::fs::rename(&unregistered, &out)
            .with_context(|| format!("Failed to write {}", out.display()))?;
    }
    let (_, status) = submitted?;
    ops::expect_applied(&format!("key {name}"), status, "key")?;
    println!("Added key {name}; its token is in {}", out.display());
    Ok(())
}

/// The root key and the key to add, from the flags and the agent.
fn pick_keys(args: &AddArgs) -> anyhow::Result<(PublicKey, PublicKey)> {
    let read = |path: &Path| -> anyhow::Result<PublicKey> {
        Ok(PublicKey::from(init::read_pubkey(path)?.key_data().clone()))
    };
    let key = args.pubkey.as_deref().map(read).transpose()?;
    let root = args.root_pubkey.as_deref().map(read).transpose()?;
    let others = |except: &PublicKey| -> anyhow::Result<Vec<PublicKey>> {
        Ok(init::agent_keys()?
            .into_iter()
            .map(|agent_key| PublicKey::from(agent_key.key_data().clone()))
            .filter(|agent_key| agent_key.key_data() != except.key_data())
            .collect())
    };
    let (root, key) = match (root, key) {
        (Some(root), Some(key)) => (root, key),
        (None, Some(key)) => match others(&key)?.as_slice() {
            [root] => (root.clone(), key),
            [] => anyhow::bail!("The root key is not in the SSH agent"),
            _ => anyhow::bail!("Pass --root-pubkey: the agent holds several keys"),
        },
        (Some(root), None) => match others(&root)?.as_slice() {
            [key] => (root, key.clone()),
            [] => anyhow::bail!("Pass --pubkey: the agent holds no key besides the root key"),
            _ => anyhow::bail!("Pass --pubkey: the agent holds several keys"),
        },
        (None, None) => anyhow::bail!("Pass --pubkey: the agent holds several keys"),
    };
    if root.key_data() == key.key_data() {
        anyhow::bail!("The key to add is the root key");
    }
    eprintln!("Using root key {}", init::describe_key(&root));
    Ok((root, key))
}

async fn revoke(
    name: &str,
    target: &TargetArgs,
    root_key: &RootPubkeyArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    if !is_valid_segment(name) {
        anyhow::bail!("No key named {name}");
    }
    let revocation = if target.local {
        Revocation::local(&config.control_socket_path(), name).await?
    } else {
        let (_, known) = known_nodes::load_in_use(config)?;
        on_any_node(target, &known, None, |remote| remote.revocation(name))?
    };
    if revocation.revoked {
        anyhow::bail!("Key {name} is revoked already");
    }
    let kept = revocation.keep.len();

    let (_, status) = ops::submit(
        target,
        config,
        &root_key.args(),
        ObjectKey::Key(name.to_owned()),
        // An expired key, or one of a retired root key, can be revoked too.
        |seq, _| {
            Ok(Operation::RevokeKey {
                name: name.to_owned(),
                revocation_ids: vec![revocation.revocation_id.clone()],
                keep: revocation.keep.iter().copied().collect(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(&format!("key {name}"), status, "revocation")?;
    println!("Revoked key {name}; {kept} operation(s) it signed stay valid");
    Ok(())
}

async fn list(target: &TargetArgs, config: &AppConfig) -> anyhow::Result<()> {
    if target.local {
        let keys = daemon::control::keys(&config.control_socket_path()).await?;
        print!("{}", render(&keys));
        return Ok(());
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    let table = on_any_node(target, &known, None, |remote| remote.keys())?;
    print!("{table}");
    Ok(())
}

/// The keys as a table, sorted by name.
fn render(keys: &[KeyEntry]) -> String {
    let mut rows: Vec<&KeyEntry> = keys.iter().collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name));

    let mut table = format!(
        "{:<24}  {:<24}  {:<24}  {:<20}  REVOKED\n",
        "NAME", "RIGHTS", "SPACES", "EXPIRES"
    );
    for key in rows {
        let spaces = if key.spaces.is_empty() {
            "*".to_owned()
        } else {
            key.spaces
                .iter()
                .map(SpacePath::as_str)
                .collect::<Vec<_>>()
                .join(",")
        };
        let expires = match key.expires_at {
            Some(ms) => humantime::format_rfc3339_seconds(UNIX_EPOCH + Duration::from_millis(ms))
                .to_string(),
            None => "never".to_owned(),
        };
        table.push_str(&format!(
            "{:<24}  {:<24}  {:<24}  {:<20}  {}\n",
            key.name,
            key.rights.join(","),
            spaces,
            expires,
            if key.revoked { "yes" } else { "no" }
        ));
    }
    table
}

/// Writes a file only its owner can read.
fn write_private(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("Failed to write {}", path.display()))?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    file.write_all(contents)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> PublicKey {
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGtysGvPqqFM+PcNA1C+DU/6qQhWX2NcGKdSTpIz2x5f ci@laptop"
            .parse()
            .unwrap()
    }

    #[test]
    fn the_root_block_grants_what_the_flags_say() {
        let key = key();
        let holder =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGtysGvPqqFM+PcNA1C+DU/6qQhWX2NcGKdSTpIz2x5f";

        let block = root_block(
            &key,
            &["deploy".to_owned(), "pin".to_owned()],
            &Spaces::Prefixes(vec!["my-app".parse().unwrap(), "web/api".parse().unwrap()]),
            Some(1_798_761_600),
        );
        assert_eq!(
            block,
            format!(
                "holder(\"{holder}\");\n\
                 right(\"deploy\");\n\
                 right(\"pin\");\n\
                 space_prefix(\"my-app\");\n\
                 space_prefix(\"web/api\");\n\
                 check if time($t), $t <= 2027-01-01T00:00:00Z;\n"
            )
        );

        let block = root_block(&key, &["join".to_owned()], &Spaces::All, None);
        assert_eq!(
            block,
            format!("holder(\"{holder}\");\nright(\"join\");\nall_spaces(true);\n")
        );
        // The source parses as a Biscuit block.
        biscuit_auth::Biscuit::builder().code(&block).unwrap();
    }

    fn entry(name: &str, spaces: &[&str], expires_at: Option<u64>, revoked: bool) -> KeyEntry {
        KeyEntry {
            name: name.to_owned(),
            key: key_text(&key()),
            rights: vec!["deploy".to_owned(), "pin".to_owned()],
            spaces: spaces.iter().map(|s| s.parse().unwrap()).collect(),
            expires_at,
            revoked,
            revocation_id: vec![1; 64],
        }
    }

    #[test]
    fn render_lists_keys_sorted_by_name() {
        let table = render(&[
            entry("zeta", &[], None, true),
            entry("ci", &["my-app", "web"], Some(1_798_761_600_000), false),
        ]);
        let lines: Vec<Vec<&str>> = table
            .lines()
            .map(|line| line.split_whitespace().collect())
            .collect();

        assert_eq!(
            lines,
            [
                vec!["NAME", "RIGHTS", "SPACES", "EXPIRES", "REVOKED"],
                vec![
                    "ci",
                    "deploy,pin",
                    "my-app,web",
                    "2027-01-01T00:00:00Z",
                    "no"
                ],
                vec!["zeta", "deploy,pin", "*", "never", "yes"],
            ]
        );
        assert_eq!(render(&[]).lines().count(), 1);
    }

    #[test]
    fn spaces_are_prefixes_or_everything() {
        let parse = |values: &[&str]| {
            Spaces::parse(&values.iter().map(|v| v.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(parse(&["*"]).unwrap(), Spaces::All);
        assert_eq!(
            parse(&["my-app"]).unwrap(),
            Spaces::Prefixes(vec!["my-app".parse().unwrap()])
        );
        assert!(parse(&[]).is_err());
        assert!(parse(&["*", "my-app"]).is_err());
        assert!(parse(&["My App"]).is_err());
        assert!(parse_right("deploy").is_ok());
        assert!(parse_right("root").is_err());
    }
}
