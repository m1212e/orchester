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
use types::{ObjectKey, OperationStatus};

#[derive(Subcommand, Debug)]
pub enum OpCommand {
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
}

pub async fn handle(command: &OpCommand, config: &AppConfig) -> anyhow::Result<()> {
    let socket = config.control_socket_path();
    match command {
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
    }
    Ok(())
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
pub(crate) fn format_object(object: &ObjectKey) -> String {
    match object {
        ObjectKey::Deployment(root) => format!("deployment:{root}"),
        ObjectKey::Key(name) => format!("key:{name}"),
    }
}

pub(crate) fn parse_object(text: &str) -> anyhow::Result<ObjectKey> {
    match text.split_once(':') {
        Some(("deployment", root)) => Ok(ObjectKey::Deployment(root.parse()?)),
        Some(("key", name)) if types::is_valid_segment(name) => Ok(ObjectKey::Key(name.to_owned())),
        _ => anyhow::bail!("Not an object: `{text}`. Expected deployment:<root> or key:<name>."),
    }
}

fn format_version(seq: u64, live: bool) -> String {
    format!("{seq} {}", if live { "live" } else { "gone" })
}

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
