//! Hidden plumbing for SSH: how the admin's CLI hands a signed operation to
//! a node and asks what became of it. All `--local`, on the node's control
//! socket.

use anyhow::Context;
use clap::Subcommand;
use daemon::control;
use orchester_config::AppConfig;
use state::{OpHash, SignedOperation};
use std::io::Read;
use std::path::{Path, PathBuf};
use types::{ControlRequest, ObjectKey, OperationStatus};

#[derive(Subcommand, Debug)]
pub enum OpCommand {
    /// pass a control request, encoded on stdin, to the daemon and print
    /// its answer, encoded.
    Ask {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// store a signed operation in the cluster state and print its hash.
    Submit {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        #[arg(long, help = "The encoded operation, or - for stdin")]
        op_file: PathBuf,
    },
    /// print what became of an operation.
    Status {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        hash: OpHash,
    },
    /// print an object's version: `<seq> live` or `<seq> gone`.
    Version {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        #[arg(value_parser = parse_object, help = "The object, e.g. deployment:my-app")]
        object: ObjectKey,
    },
    /// print what a root rotation needs: `sequence <last>`, then the applied
    /// operations the root key signed, one hash per line.
    Root {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// print what a revocation of a key names: `revocation <hex id>`, then
    /// the applied operations signed with its token, one hash per line.
    Revocation {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        name: String,
    },
    /// print the newest generation of the secrets key: `<generation>
    /// <recipient>`, or `0 -` without one.
    SecretsKey {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// print the published upgrade, encoded (D12.2).
    Upgrade {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// print the machines that wait for approval, encoded (D19.4).
    PendingNodes {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// make the node a join token is for a member (D19.4).
    AdmitNode {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        #[arg(long, help = "The join token, or - for stdin")]
        token_file: PathBuf,
    },
    /// print the members with their liveness, encoded (D19.4).
    NodeStatus {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// print how orchester-os updates itself, encoded (D19.8).
    OsUpdates {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
    /// print the members' version reports, encoded (D12.4).
    UpgradeStatus {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
    },
}

pub async fn handle(command: &OpCommand, config: &AppConfig) -> anyhow::Result<()> {
    let socket = config.control_socket_path();
    match command {
        OpCommand::Ask { .. } => {
            let request: ControlRequest = decode_hex(&read(Path::new("-"))?, "request")?;
            println!(
                "{}",
                encode_hex(&control::request(&socket, &request).await?)
            );
        }
        OpCommand::Submit { op_file, .. } => {
            let operation = SignedOperation::decode(&read(op_file)?)?;
            println!("{}", control::submit_operation(&socket, &operation).await?);
        }
        OpCommand::Status { hash, .. } => {
            let status = control::operation_status(&socket, *hash).await?;
            println!("{}", format_status(&status));
        }
        OpCommand::Version { object, .. } => {
            let (seq, live) = control::object_version(&socket, object.clone()).await?;
            println!("{}", format_version(seq, live));
        }
        OpCommand::Root { .. } => {
            let root = RootState {
                sequence: control::root_sequence(&socket).await?,
                keep: control::root_signed_operations(&socket).await?,
            };
            print!("{}", root.format());
        }
        OpCommand::Revocation { name, .. } => {
            let revocation = Revocation::local(&socket, name).await?;
            print!("{}", revocation.format());
        }
        OpCommand::SecretsKey { .. } => {
            let (generation, recipient) = control::secrets_key(&socket).await?;
            let key = crate::secrets::KeyState {
                generation,
                recipient,
            };
            println!("{}", key.format());
        }
        OpCommand::Upgrade { .. } => {
            println!("{}", encode_upgrade(&control::upgrade(&socket).await?));
        }
        OpCommand::PendingNodes { .. } => {
            println!("{}", encode_hex(&control::pending_nodes(&socket).await?));
        }
        OpCommand::AdmitNode { token_file, .. } => {
            control::admit_node(&socket, read(token_file)?.trim().to_owned()).await?;
        }
        OpCommand::NodeStatus { .. } => {
            println!("{}", encode_hex(&control::node_status(&socket).await?));
        }
        OpCommand::OsUpdates { .. } => {
            println!("{}", encode_hex(&control::os_updates(&socket).await?));
        }
        OpCommand::UpgradeStatus { .. } => {
            println!("{}", encode_hex(&control::upgrade_status(&socket).await?));
        }
    }
    Ok(())
}

/// The published upgrade as `op upgrade --local` prints it: its postcard
/// bytes in hex.
pub(crate) fn encode_upgrade(upgrade: &Option<types::UpgradeEntry>) -> String {
    encode_hex(upgrade)
}

pub(crate) fn decode_upgrade(text: &str) -> anyhow::Result<Option<types::UpgradeEntry>> {
    decode_hex(text, "upgrade")
}

/// `value`'s postcard bytes in hex, as the hidden `op … --local` commands
/// print them for SSH.
pub(crate) fn encode_hex<T: serde::Serialize>(value: &T) -> String {
    postcard::to_stdvec(value)
        .expect("a control response encodes")
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The inverse of [`encode_hex`]; `what` names the value in the error.
pub(crate) fn decode_hex<T: serde::de::DeserializeOwned>(
    text: &str,
    what: &str,
) -> anyhow::Result<T> {
    let text = text.trim();
    let bad = || anyhow::anyhow!("Not an encoded {what}: `{text}`");
    if !text.len().is_multiple_of(2) || !text.is_ascii() {
        return Err(bad());
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).map_err(|_| bad()))
        .collect::<anyhow::Result<Vec<u8>>>()?;
    postcard::from_bytes(&bytes).map_err(|_| bad())
}

/// What `root-key rotate` needs from a node: the sequence of the last
/// rotation and the operations of the root key that stay valid.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RootState {
    pub(crate) sequence: u64,
    pub(crate) keep: Vec<OpHash>,
}

impl RootState {
    pub(crate) fn format(&self) -> String {
        let mut text = format!("sequence {}\n", self.sequence);
        for hash in &self.keep {
            text.push_str(&format!("{hash}\n"));
        }
        text
    }

    pub(crate) fn parse(text: &str) -> anyhow::Result<Self> {
        let mut lines = text.lines();
        let first = lines.next().unwrap_or_default();
        let sequence = first
            .strip_prefix("sequence ")
            .and_then(|n| n.trim().parse().ok())
            .with_context(|| format!("Not a root state: `{first}`"))?;
        let keep = lines
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.trim().parse())
            .collect::<anyhow::Result<Vec<OpHash>>>()?;
        Ok(Self { sequence, keep })
    }
}

/// What `keys revoke` needs from a node: the key's revocation id, whether it
/// is revoked already, and the operations its token signed that stay valid.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Revocation {
    pub(crate) revocation_id: Vec<u8>,
    pub(crate) revoked: bool,
    pub(crate) keep: Vec<OpHash>,
}

impl Revocation {
    pub(crate) async fn local(socket: &Path, name: &str) -> anyhow::Result<Self> {
        let keys = control::keys(socket).await?;
        let key = keys
            .iter()
            .find(|key| key.name == name)
            .with_context(|| format!("No key named {name}"))?;
        Ok(Self {
            revocation_id: key.revocation_id.clone(),
            revoked: key.revoked,
            keep: control::kept_operations(socket, name).await?,
        })
    }

    /// `revocation <hex> <live|revoked>`, then one hash per line.
    pub(crate) fn format(&self) -> String {
        let hex: String = self
            .revocation_id
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let state = if self.revoked { "revoked" } else { "live" };
        let mut text = format!("revocation {hex} {state}\n");
        for hash in &self.keep {
            text.push_str(&format!("{hash}\n"));
        }
        text
    }

    pub(crate) fn parse(text: &str) -> anyhow::Result<Self> {
        let mut lines = text.lines();
        let first = lines.next().unwrap_or_default();
        let parsed = (|| {
            let mut words = first.split(' ');
            let (Some("revocation"), Some(hex), Some(state), None) =
                (words.next(), words.next(), words.next(), words.next())
            else {
                return None;
            };
            let revoked = match state {
                "live" => false,
                "revoked" => true,
                _ => return None,
            };
            if hex.len() % 2 != 0 {
                return None;
            }
            let revocation_id = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
                .collect::<Option<Vec<u8>>>()?;
            Some((revocation_id, revoked))
        })();
        let (revocation_id, revoked) =
            parsed.with_context(|| format!("Not a revocation: `{first}`"))?;
        let keep = lines
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.trim().parse())
            .collect::<anyhow::Result<Vec<OpHash>>>()?;
        Ok(Self {
            revocation_id,
            revoked,
            keep,
        })
    }
}

fn read(path: &Path) -> anyhow::Result<String> {
    if path == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        return Ok(text);
    }
    std::fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))
}

/// One line: `applied`, `unknown`, `conflict <hex|none>` or
/// `invalid <reason>`.
pub(crate) fn format_status(status: &OperationStatus) -> String {
    match status {
        OperationStatus::Unknown => "unknown".to_owned(),
        OperationStatus::Applied => "applied".to_owned(),
        OperationStatus::Conflict { current } => match current {
            Some(hash) => format!("conflict {}", OpHash(*hash)),
            None => "conflict none".to_owned(),
        },
        OperationStatus::Invalid { reason } => format!("invalid {reason}"),
    }
}

#[cfg(test)]
pub(crate) fn parse_status(line: &str) -> anyhow::Result<OperationStatus> {
    let line = line.trim_end_matches(['\n', '\r']);
    let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
    Ok(match (word, rest) {
        ("unknown", "") => OperationStatus::Unknown,
        ("applied", "") => OperationStatus::Applied,
        ("conflict", "none") => OperationStatus::Conflict { current: None },
        ("conflict", hash) => OperationStatus::Conflict {
            current: Some(hash.parse::<OpHash>()?.0),
        },
        ("invalid", reason) => OperationStatus::Invalid {
            reason: reason.to_owned(),
        },
        _ => anyhow::bail!("Not an operation status: `{line}`"),
    })
}

/// An object as `<kind>:<name>`, e.g. `deployment:my-app`.
#[cfg(test)]
pub(crate) fn format_object(object: &ObjectKey) -> String {
    match object {
        ObjectKey::Deployment(root) => format!("deployment:{root}"),
        ObjectKey::Key(name) => format!("key:{name}"),
        ObjectKey::Pin(container) => format!("pin:{container}"),
        ObjectKey::NodeState(node) => match iroh::PublicKey::from_bytes(node) {
            Ok(node) => format!("node-state:{node}"),
            Err(_) => "node-state:invalid".to_owned(),
        },
        ObjectKey::SecretsKey => "secrets-key:".to_owned(),
        ObjectKey::Secret(path) => format!("secret:{path}"),
        ObjectKey::Upgrade => "upgrade:".to_owned(),
        ObjectKey::ClusterConfig => "cluster-config:".to_owned(),
        ObjectKey::OsUpdates => "os-updates:".to_owned(),
    }
}

pub(crate) fn parse_object(text: &str) -> anyhow::Result<ObjectKey> {
    match text.split_once(':') {
        Some(("deployment", root)) => Ok(ObjectKey::Deployment(root.parse()?)),
        Some(("key", name)) if types::is_valid_segment(name) => Ok(ObjectKey::Key(name.to_owned())),
        Some(("pin", container)) => Ok(ObjectKey::Pin(
            container.parse().map_err(|e: String| anyhow::anyhow!(e))?,
        )),
        Some(("node-state", node)) => {
            let node: iroh::PublicKey = node.parse()?;
            Ok(ObjectKey::NodeState(*node.as_bytes()))
        }
        Some(("secrets-key", "")) => Ok(ObjectKey::SecretsKey),
        Some(("secret", path)) => Ok(ObjectKey::Secret(path.parse()?)),
        Some(("upgrade", "")) => Ok(ObjectKey::Upgrade),
        Some(("cluster-config", "")) => Ok(ObjectKey::ClusterConfig),
        Some(("os-updates", "")) => Ok(ObjectKey::OsUpdates),
        _ => anyhow::bail!(
            "Not an object: `{text}`. Expected deployment:<root>, key:<name>, pin:<space>/<name>, node-state:<node id>, secrets-key:, secret:[<space>/]<name>, upgrade:, cluster-config: or os-updates:."
        ),
    }
}

fn format_version(seq: u64, live: bool) -> String {
    format!("{seq} {}", if live { "live" } else { "gone" })
}

#[cfg(test)]
pub(crate) fn parse_version(line: &str) -> anyhow::Result<(u64, bool)> {
    let line = line.trim();
    let parsed = line.split_once(' ').and_then(|(seq, state)| {
        let live = match state {
            "live" => true,
            "gone" => false,
            _ => return None,
        };
        Some((seq.parse().ok()?, live))
    });
    parsed.with_context(|| format!("Not an object version: `{line}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_lines_round_trip() {
        for status in [
            OperationStatus::Unknown,
            OperationStatus::Applied,
            OperationStatus::Conflict { current: None },
            OperationStatus::Conflict {
                current: Some([0xab; 32]),
            },
            OperationStatus::Invalid {
                reason: "container other/x is outside my-app".to_owned(),
            },
        ] {
            let line = format_status(&status);
            assert_eq!(
                parse_status(&format!("{line}\n")).unwrap(),
                status,
                "{line}"
            );
        }
        assert!(parse_status("applied twice").is_err());
        assert!(parse_status("conflict nothex").is_err());
    }

    #[test]
    fn root_states_round_trip() {
        let root = RootState {
            sequence: 3,
            keep: vec![OpHash([4; 32])],
        };
        assert_eq!(RootState::parse(&root.format()).unwrap(), root);
        assert!(RootState::parse("revocation 00 live\n").is_err());
    }

    #[test]
    fn revocations_round_trip() {
        let revocation = Revocation {
            revocation_id: vec![0, 1, 0xab, 0xff],
            revoked: false,
            keep: vec![OpHash([1; 32]), OpHash([2; 32])],
        };
        assert_eq!(Revocation::parse(&revocation.format()).unwrap(), revocation);
        let none = Revocation {
            revocation_id: vec![7; 64],
            revoked: true,
            keep: vec![],
        };
        assert_eq!(Revocation::parse(&none.format()).unwrap(), none);
        assert!(Revocation::parse("applied\n").is_err());
    }

    #[test]
    fn objects_and_versions_round_trip() {
        let object = ObjectKey::Deployment("my-app".parse().unwrap());
        assert_eq!(format_object(&object), "deployment:my-app");
        assert_eq!(parse_object("deployment:my-app").unwrap(), object);
        assert!(parse_object("pin:my-app").is_err());
        assert!(parse_object("deployment:My App").is_err());

        for (seq, live) in [(0, false), (7, true), (3, false)] {
            assert_eq!(
                parse_version(&format!("{}\n", format_version(seq, live))).unwrap(),
                (seq, live)
            );
        }
        assert!(parse_version("1 maybe").is_err());
    }
}
