//! `orchester cluster os-updates` (D19.8): when the nodes that run
//! orchester-os update themselves.

use clap::Args;
use orchester_config::AppConfig;
use state::Operation;
use std::time::{Duration, UNIX_EPOCH};
use types::{ObjectKey, OsUpdatePolicy, OsUpdateStatus};

use crate::iroh_client;
use crate::known_nodes;
use crate::node_api::{ControlSocket, NodeApi};
use crate::ops;
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::RootKeyArgs;

#[derive(Args, Debug)]
pub struct OsUpdatesArgs {
    #[arg(
        long,
        value_name = "FROM-TO",
        value_parser = parse_window,
        help = "When nodes may restart, in UTC, e.g. 02:00-05:00; security releases do not wait for it"
    )]
    window: Option<(u16, u16)>,
    #[arg(
        long,
        default_value = "24h",
        value_parser = humantime::parse_duration,
        help = "How old a release must be; at most 2h count for a security release"
    )]
    soak: Duration,
    #[arg(
        long,
        requires = "window",
        help = "Security releases wait for the window too"
    )]
    strict_window: bool,
    #[arg(
        long,
        value_name = "URL",
        default_value = daemon::releases::DEFAULT_SOURCE,
        help = "Where the files of the newest release are"
    )]
    source: String,
    #[arg(long, conflicts_with_all = ["status", "window", "soak", "strict_window", "source"], help = "Stop updating")]
    off: bool,
    #[arg(long, conflicts_with_all = ["window", "soak", "strict_window", "source"], help = "Show the policy, the releases and the nodes")]
    status: bool,
    #[command(flatten)]
    target: TargetArgs,
    #[command(flatten)]
    root_key: RootKeyArgs,
}

pub(super) async fn handle(args: &OsUpdatesArgs, config: &AppConfig) -> anyhow::Result<()> {
    if args.status {
        print!(
            "{}",
            render(&ask(&args.target, &args.root_key, config).await?)
        );
        return Ok(());
    }
    let policy = (!args.off).then(|| OsUpdatePolicy {
        window: args.window,
        soak_secs: args.soak.as_secs(),
        strict_window: args.strict_window,
        source: args.source.clone(),
    });
    if let Some(policy) = &policy {
        policy.check().map_err(anyhow::Error::msg)?;
    }
    let (_, status) = ops::submit(
        &args.target,
        config,
        &args.root_key,
        ObjectKey::OsUpdates,
        |seq, _| {
            Ok(Operation::SetOsUpdates {
                policy: policy.clone(),
                seq,
            })
        },
    )
    .await?;
    ops::expect_applied(&"The update policy", status, "update policy")?;
    match policy {
        Some(policy) => println!("The nodes update themselves: {}", describe(&policy)),
        None => println!("The nodes do not update themselves any more"),
    }
    Ok(())
}

/// Asks a node how orchester-os updates itself in the cluster.
pub(crate) async fn ask(
    target: &TargetArgs,
    root_key: &RootKeyArgs,
    config: &AppConfig,
) -> anyhow::Result<OsUpdateStatus> {
    if target.local {
        return ControlSocket(config.control_socket_path())
            .os_updates()
            .await;
    }
    let (_, known) = known_nodes::load_in_use(config)?;
    if target.iroh {
        let signer = root_key.resolve(config)?;
        let client = iroh_client::connect_any(config, &known, None, &signer).await?;
        let status = client.os_updates().await;
        client.close().await;
        return status;
    }
    on_any_node(target, &known, None, Remote::os_updates)
}

/// `02:00-05:00` as minutes of the day.
fn parse_window(text: &str) -> Result<(u16, u16), String> {
    let minute = |time: &str| -> Option<u16> {
        let (hours, minutes) = time.split_once(':')?;
        let (hours, minutes): (u16, u16) = (hours.parse().ok()?, minutes.parse().ok()?);
        (hours < 24 && minutes < 60).then_some(hours * 60 + minutes)
    };
    text.split_once('-')
        .and_then(|(from, to)| Some((minute(from)?, minute(to)?)))
        .filter(|(from, to)| from != to)
        .ok_or_else(|| "expected a window like 02:00-05:00".to_owned())
}

fn describe(policy: &OsUpdatePolicy) -> String {
    let time = |minute: u16| format!("{:02}:{:02}", minute / 60, minute % 60);
    let window = match policy.window {
        None => "at any time".to_owned(),
        Some((from, to)) => {
            let security = match policy.strict_window {
                true => "",
                false => ", security releases at any time",
            };
            format!("{}-{} UTC{security}", time(from), time(to))
        }
    };
    let soak = humantime::format_duration(Duration::from_secs(policy.soak_secs));
    format!("{window}, {soak} after a release, from {}", policy.source)
}

/// What `--status` prints.
fn render(status: &OsUpdateStatus) -> String {
    let mut text = match &status.policy {
        Some(policy) => format!("Updates: {}\n", describe(policy)),
        None => "Updates: off\n".to_owned(),
    };
    if let Some(target) = &status.target {
        text.push_str(&format!("Target: {target}\n"));
    }
    for release in &status.releases {
        let released_at = UNIX_EPOCH + Duration::from_secs(release.released_at);
        text.push_str(&format!(
            "Release {}, {}{}\n",
            release.version,
            humantime::format_rfc3339_seconds(released_at),
            if release.security { ", security" } else { "" }
        ));
    }
    text.push_str("NODE  OS\n");
    for node in &status.nodes {
        let id = iroh::PublicKey::from_bytes(&node.node_id)
            .map_or_else(|_| "?".to_owned(), |id| id.to_string());
        text.push_str(&format!("{id}  {}\n", os_text(status, &node.node_id)));
    }
    text
}

/// What `nodes` shows of a node's system; `-` if that is not orchester-os.
pub(crate) fn os_text(status: &OsUpdateStatus, node: &[u8; 32]) -> String {
    let Some(report) = status.nodes.iter().find(|report| report.node_id == *node) else {
        return "-".to_owned();
    };
    let mut text = vec![report.version.clone()];
    if !report.tpm {
        text.push("no tpm".to_owned());
    }
    if !report.secure_boot {
        text.push("no secure boot".to_owned());
    }
    if report.state != types::OsState::Running {
        text.push(report.state.to_string());
    }
    if status.overdue.contains(node) {
        text.push("security update overdue".to_owned());
    }
    text.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::{OsReport, OsState};

    #[test]
    fn a_window_is_two_times_of_the_day() {
        assert_eq!(parse_window("02:00-05:30"), Ok((120, 330)));
        assert_eq!(parse_window("23:00-01:00"), Ok((1380, 60)));
        for wrong in ["", "2-5", "24:00-01:00", "02:60-03:00", "02:00-02:00"] {
            assert!(parse_window(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_node_shows_what_needs_attention() {
        let report = |id, state, tpm| OsReport {
            node_id: [id; 32],
            version: "1.0.0".into(),
            state,
            since: 0,
            tpm,
            secure_boot: true,
            encrypted: tpm,
        };
        let status = OsUpdateStatus {
            policy: None,
            target: None,
            releases: vec![],
            nodes: vec![
                report(1, OsState::Running, true),
                report(2, OsState::Draining, false),
            ],
            overdue: vec![[2; 32]],
        };

        assert_eq!(os_text(&status, &[1; 32]), "1.0.0");
        assert_eq!(
            os_text(&status, &[2; 32]),
            "1.0.0, no tpm, draining, security update overdue"
        );
        assert_eq!(os_text(&status, &[3; 32]), "-");
    }
}
