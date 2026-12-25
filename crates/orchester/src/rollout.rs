//! What a deployment changes, and how far the cluster is with it: `deploy`
//! and `redeploy` end once every replica works, or say which one does not.

use anyhow::Context;
use clap::Args;
use ratatui::crossterm::{QueueableCommand, cursor, terminal};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Write};
use std::time::{Duration, Instant};
use types::{
    Container, ContainerPath, ContainerStatus, RolloutEntry, RolloutProgress, SpacePath, VolumeMode,
};

use crate::node_api::NodeApi;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// A replica that could not start for this long will not start by itself.
const FAILED_FOR: Duration = Duration::from_secs(60);
/// Times in a row the node may not answer.
const LOST_AFTER: u32 = 10;

#[derive(Args, Debug)]
pub struct WaitArgs {
    /// Do not wait until every replica works
    #[arg(short, long, env = "ORCHESTER_DETACH", value_parser = clap::builder::FalseyValueParser::new())]
    pub detach: bool,
    /// How long to wait until every replica works, e.g. 90s or 15m
    #[arg(long, value_name = "TIME", default_value = "10m", value_parser = humantime::parse_duration)]
    pub timeout: Duration,
}

/// What changes between the containers that are deployed and those that will
/// be, one line each.
pub(crate) fn changes(before: &[Container], after: &[Container]) -> anyhow::Result<Vec<String>> {
    let old = by_path(before);
    let new = by_path(after);
    let paths: BTreeSet<&ContainerPath> = old.keys().chain(new.keys()).collect();
    let mut lines = Vec::new();
    for path in paths {
        match (old.get(path), new.get(path)) {
            (None, Some(_)) => lines.push(format!("+ {path}")),
            (Some(_), None) => lines.push(format!("- {path}")),
            (Some(old), Some(new)) if old.spec != new.spec => {
                lines.push(format!("~ {path}: {}", changed_fields(old, new)?));
            }
            _ => {}
        }
    }
    Ok(lines)
}

fn by_path(containers: &[Container]) -> BTreeMap<ContainerPath, &Container> {
    containers.iter().map(|c| (c.path(), c)).collect()
}

/// The fields two specs differ in. Only the image and the number of replicas
/// come with their values: others can hold what should not be on a screen.
fn changed_fields(old: &Container, new: &Container) -> anyhow::Result<String> {
    let fields = |container: &Container| match serde_json::to_value(&container.spec)? {
        serde_json::Value::Object(fields) => Ok(fields),
        _ => anyhow::bail!("a spec is not an object"),
    };
    let (before, after) = (fields(old)?, fields(new)?);
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let changed: Vec<String> = names
        .into_iter()
        .filter(|name| before.get(*name) != after.get(*name))
        .map(|name| match name.as_str() {
            "image" => format!("image {} → {}", old.spec.image, new.spec.image),
            "replicas" => format!("replicas {} → {}", old.spec.replicas, new.spec.replicas),
            name => name.to_owned(),
        })
        .collect();
    Ok(changed.join(", "))
}

/// What may surprise in a deployment to a cluster of `nodes` nodes.
pub(crate) fn warnings(containers: &[Container], nodes: usize) -> Vec<String> {
    let copies = |container: &Container| {
        let mut volumes = container.spec.volumes.iter();
        volumes.any(|volume| volume.mode == VolumeMode::Dynamic && volume.replicas != Some(1))
    };
    if nodes != 2 {
        return Vec::new();
    }
    containers
        .iter()
        .filter(|container| copies(container))
        .map(|container| {
            format!(
                "{} has a replicated volume, and the cluster has two nodes: when one of them fails, the volume stops until it is back. A third node avoids that.",
                container.path()
            )
        })
        .collect()
}

/// Waits until every replica of `root` works, and shows how far they are.
/// Fails once a replica does not get there.
pub(crate) async fn follow(
    node: &impl NodeApi,
    root: &SpacePath,
    timeout: Duration,
) -> anyhow::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut display = Display::new();
    let mut failing: BTreeMap<(ContainerPath, u32), Instant> = BTreeMap::new();
    let mut lost = 0;
    loop {
        let replicas = match node.rollout(root.clone()).await {
            Ok(replicas) => replicas,
            Err(e) if lost < LOST_AFTER && Instant::now() < deadline => {
                tracing::debug!(error = %e, "the node did not say how far the deployment is");
                lost += 1;
                tokio::time::sleep(POLL_INTERVAL).await;
                continue;
            }
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("{root} is deployed, but the node does not say how far it is")
                });
            }
        };
        lost = 0;
        display.show(summary(&replicas))?;
        if replicas.iter().all(is_done) {
            return Ok(());
        }

        let now = Instant::now();
        let troubled: BTreeSet<_> = replicas.iter().filter(|r| has_failed(r)).map(key).collect();
        failing.retain(|key, _| troubled.contains(key));
        for key in troubled {
            failing.entry(key).or_insert(now);
        }
        let gave_up = failing.values().any(|since| now - *since >= FAILED_FOR);
        if gave_up || now >= deadline {
            return Err(not_running(root, &replicas));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn key(entry: &RolloutEntry) -> (ContainerPath, u32) {
    (entry.replica.container.clone(), entry.replica.replica)
}

fn is_done(entry: &RolloutEntry) -> bool {
    matches!(
        entry.progress,
        RolloutProgress::Ready | RolloutProgress::Finished
    )
}

/// Whether a replica is stuck, and does not just need more time.
fn has_failed(entry: &RolloutEntry) -> bool {
    let replica = &entry.replica;
    !is_done(entry)
        && (replica.node.is_none()
            || replica.status == Some(ContainerStatus::Failed)
            || (entry.progress == RolloutProgress::Waiting && replica.message.is_some()))
}

fn not_running(root: &SpacePath, replicas: &[RolloutEntry]) -> anyhow::Error {
    let stuck: Vec<&RolloutEntry> = replicas.iter().filter(|entry| !is_done(entry)).collect();
    let mut message = format!("{root} is deployed, but not all of it works:");
    for entry in &stuck {
        let replica = &entry.replica;
        message.push_str(&format!(
            "\n  {}/{}: {}",
            replica.container,
            replica.replica,
            state(entry)
        ));
    }
    let with_logs = stuck
        .iter()
        .find(|entry| entry.progress == RolloutProgress::Started);
    if let Some(entry) = with_logs {
        message.push_str(&format!(
            "\nSee what it wrote with `orchester logs {} --replica {}`.",
            entry.replica.container, entry.replica.replica
        ));
    }
    message.push_str("\nThe cluster keeps trying. Deploy a corrected version to replace it.");
    anyhow::anyhow!(message)
}

/// One line for each container: how many replicas work, and what the first
/// of the others does.
fn summary(replicas: &[RolloutEntry]) -> Vec<String> {
    let mut containers: BTreeMap<&ContainerPath, Vec<&RolloutEntry>> = BTreeMap::new();
    for entry in replicas {
        containers
            .entry(&entry.replica.container)
            .or_default()
            .push(entry);
    }
    let names: Vec<String> = containers.keys().map(ToString::to_string).collect();
    let width = names.iter().map(String::len).max().unwrap_or(0);
    containers
        .values()
        .zip(names)
        .map(|(entries, name)| {
            let done = entries.iter().filter(|entry| is_done(entry)).count();
            let finished = entries
                .iter()
                .all(|entry| entry.progress == RolloutProgress::Finished);
            let word = if finished { "finished" } else { "ready" };
            let mut line = format!("{name:<width$}  {done}/{} {word}", entries.len());
            if let Some(next) = entries.iter().find(|entry| !is_done(entry)) {
                line.push_str(&format!(
                    ", replica {}: {}",
                    next.replica.replica,
                    state(next)
                ));
            }
            line
        })
        .collect()
}

/// What a replica does that is not done.
fn state(entry: &RolloutEntry) -> String {
    let replica = &entry.replica;
    let message = replica.message.as_deref();
    let Some(node) = replica.node else {
        return message.unwrap_or("has no node yet").to_owned();
    };
    let node = replica
        .node_name
        .clone()
        .unwrap_or_else(|| crate::output::hex(&node[..8]));
    let doing = match (entry.progress, replica.status) {
        (_, Some(ContainerStatus::Failed)) => "failed on",
        (_, Some(ContainerStatus::Unhealthy)) => "not healthy on",
        (RolloutProgress::Waiting, Some(ContainerStatus::Running)) => "waits for its update on",
        _ => "starting on",
    };
    match message {
        Some(message) => format!("{doing} {node}: {message}"),
        None => format!("{doing} {node}"),
    }
}

/// The lines of [`summary`]: drawn in place in a terminal, and printed when
/// they change elsewhere.
struct Display {
    in_place: bool,
    shown: Vec<String>,
}

impl Display {
    fn new() -> Self {
        Self {
            in_place: std::io::stdout().is_terminal(),
            shown: Vec::new(),
        }
    }

    fn show(&mut self, lines: Vec<String>) -> anyhow::Result<()> {
        if lines == self.shown {
            return Ok(());
        }
        let mut out = std::io::stdout().lock();
        if self.in_place {
            let columns = terminal::size().map_or(80, |(columns, _)| columns.max(20));
            if !self.shown.is_empty() {
                out.queue(cursor::MoveToPreviousLine(self.shown.len().try_into()?))?
                    .queue(terminal::Clear(terminal::ClearType::FromCursorDown))?;
            }
            for line in &lines {
                // A line that wraps would take two when it is drawn again.
                let line: String = line
                    .chars()
                    .map(|c| if c.is_control() { ' ' } else { c })
                    .take(usize::from(columns) - 1)
                    .collect();
                writeln!(out, "{line}")?;
            }
        } else {
            for line in lines.iter().filter(|line| !self.shown.contains(line)) {
                writeln!(out, "{line}")?;
            }
        }
        out.flush()?;
        self.shown = lines;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use types::{ContainerEntry, ContainerSpec};

    fn container(name: &str, image: &str) -> Container {
        let spec: ContainerSpec =
            serde_json::from_value(serde_json::json!({ "image": image })).unwrap();
        Container {
            space: "app".parse().unwrap(),
            name: name.parse().unwrap(),
            spec,
        }
    }

    fn entry(
        replica: u32,
        progress: RolloutProgress,
        status: Option<ContainerStatus>,
        message: Option<&str>,
    ) -> RolloutEntry {
        RolloutEntry {
            replica: ContainerEntry {
                container: "app/web".parse().unwrap(),
                replica,
                node: Some([1; 32]),
                node_name: Some("node1".to_owned()),
                status,
                message: message.map(str::to_owned),
                address: None,
                address_v6: None,
            },
            progress,
        }
    }

    #[test]
    fn changes_name_what_is_new_gone_and_different() {
        let before = [container("db", "db:1"), container("web", "web:1")];
        let mut web = container("web", "web:2");
        web.spec.replicas = 3;
        web.spec
            .env
            .insert("TOKEN".to_owned(), "very-secret".to_owned());
        let after = [container("api", "api:1"), web];

        assert_eq!(
            changes(&before, &after).unwrap(),
            [
                "+ app/api",
                "- app/db",
                "~ app/web: env, image web:1 → web:2, replicas 1 → 3"
            ]
        );
        assert!(changes(&before, &before).unwrap().is_empty());
    }

    #[test]
    fn the_summary_says_what_the_next_replica_does() {
        let lines = summary(&[
            entry(
                0,
                RolloutProgress::Ready,
                Some(ContainerStatus::Running),
                None,
            ),
            entry(
                1,
                RolloutProgress::Waiting,
                Some(ContainerStatus::Failed),
                Some("no such image"),
            ),
            entry(
                2,
                RolloutProgress::Waiting,
                Some(ContainerStatus::Running),
                None,
            ),
        ]);

        assert_eq!(
            lines,
            ["app/web  1/3 ready, replica 1: failed on node1: no such image"]
        );
    }

    #[test]
    fn a_replica_that_waits_for_its_turn_has_not_failed() {
        let running = Some(ContainerStatus::Running);
        assert!(!has_failed(&entry(
            0,
            RolloutProgress::Waiting,
            running,
            None
        )));
        assert!(!has_failed(&entry(0, RolloutProgress::Started, None, None)));
        let update = entry(0, RolloutProgress::Waiting, running, Some("could not"));
        assert!(has_failed(&update));
        let mut unplaced = entry(0, RolloutProgress::Waiting, None, Some("not enough nodes"));
        unplaced.replica.node = None;
        assert!(has_failed(&unplaced));
    }
}
