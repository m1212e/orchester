//! What a node knows, for Prometheus: the cluster as this node sees it, and
//! what the containers on it use. `/healthz` answers as long as the daemon
//! runs.

use anyhow::Context;
use helper::protocol::HelperContainerId;
use std::fmt::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use types::{ContainerEntry, ContainerStatus, Liveness, NodeState, NodeStatusEntry, VolumeEntry};

use crate::control::Cluster;

const TIMEOUT: Duration = Duration::from_secs(10);
/// The longest request that is read.
const MAX_REQUEST: usize = 8 * 1024;
const CGROUPS: &str = "/sys/fs/cgroup";

/// Serves the metrics until it is dropped.
pub(crate) struct MetricsServer(JoinHandle<()>);

impl MetricsServer {
    /// `own` is this node's id.
    pub(crate) async fn start(
        address: SocketAddr,
        own: [u8; 32],
        cluster: impl Cluster,
    ) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(address)
            .await
            .with_context(|| format!("Cannot serve metrics on {address}"))?;
        tracing::info!(%address, "serving metrics");
        Ok(Self(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let cluster = cluster.clone();
                        tokio::spawn(async move {
                            let answered =
                                tokio::time::timeout(TIMEOUT, answer(stream, own, &cluster)).await;
                            if let Ok(Err(e)) = answered {
                                tracing::debug!("a request for metrics failed: {e:#}");
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "metrics accept failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        })))
    }
}

impl Drop for MetricsServer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Answers one request, and closes the connection.
async fn answer(
    mut stream: TcpStream,
    own: [u8; 32],
    cluster: &impl Cluster,
) -> anyhow::Result<()> {
    let mut request = Vec::new();
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        if request.len() > MAX_REQUEST || stream.read_buf(&mut request).await? == 0 {
            return Ok(());
        }
    }
    let line = request.split(|b| *b == b'\r').next().unwrap_or_default();
    let mut words = std::str::from_utf8(line)?.split(' ');
    let (method, path) = (words.next(), words.next().unwrap_or_default());
    let path = path.split('?').next();
    let (status, body) = match (method, path) {
        (Some("GET"), Some("/metrics")) => match collect(own, cluster).await {
            Ok(text) => ("200 OK", text),
            Err(e) => ("500 Internal Server Error", format!("{e:#}\n")),
        },
        (Some("GET"), Some("/healthz")) => ("200 OK", "ok\n".to_owned()),
        (Some("GET"), _) => ("404 Not Found", "Try /metrics\n".to_owned()),
        _ => ("405 Method Not Allowed", String::new()),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(body.as_bytes()).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn collect(own: [u8; 32], cluster: &impl Cluster) -> anyhow::Result<String> {
    let replicas = cluster.containers(None).await?;
    let mut text = render(
        &cluster.node_status().await?,
        &replicas,
        &cluster.volumes(None).await?,
    );
    let used: Vec<(&ContainerEntry, Usage)> = replicas
        .iter()
        .filter(|replica| replica.node == Some(own))
        .filter_map(|replica| Some((replica, usage(Path::new(CGROUPS), replica)?)))
        .collect();
    render_usage(&mut text, &used);
    Ok(text)
}

/// One family of metrics: its name, type and help, and then its values.
struct Family<'a> {
    text: &'a mut String,
    name: &'static str,
}

impl<'a> Family<'a> {
    fn new(text: &'a mut String, name: &'static str, kind: &str, help: &str) -> Self {
        let _ = writeln!(text, "# HELP {name} {help}\n# TYPE {name} {kind}");
        Self { text, name }
    }

    fn add(&mut self, labels: &[(&str, &str)], value: impl std::fmt::Display) {
        let labels: Vec<String> = labels
            .iter()
            .map(|(name, value)| format!("{name}=\"{}\"", escaped(value)))
            .collect();
        let _ = writeln!(self.text, "{}{{{}}} {value}", self.name, labels.join(","));
    }
}

fn escaped(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

fn render(
    nodes: &[NodeStatusEntry],
    replicas: &[ContainerEntry],
    volumes: &[VolumeEntry],
) -> String {
    let mut text = String::new();
    Family::new(
        &mut text,
        "orchester_build_info",
        "gauge",
        "The version of orchester on this node.",
    )
    .add(&[("version", crate::VERSION)], 1);

    let names: Vec<String> = nodes.iter().map(name_of).collect();
    let mut up = Family::new(
        &mut text,
        "orchester_node_up",
        "gauge",
        "Whether this node hears from the node.",
    );
    for (node, name) in nodes.iter().zip(&names) {
        up.add(
            &[("node", name)],
            u8::from(node.liveness == Liveness::Alive),
        );
    }
    let mut takes = Family::new(
        &mut text,
        "orchester_node_schedulable",
        "gauge",
        "Whether the node takes containers: 0 if cordoned or draining.",
    );
    for (node, name) in nodes.iter().zip(&names) {
        takes.add(&[("node", name)], u8::from(node.state == NodeState::Active));
    }

    let mut running = Family::new(
        &mut text,
        "orchester_replica_running",
        "gauge",
        "Whether the replica runs and is healthy. No node means it has none.",
    );
    for replica in replicas {
        let container = replica.container.to_string();
        let number = replica.replica.to_string();
        let node = replica.node_name.as_deref().unwrap_or_default();
        let labels = [
            ("container", container.as_str()),
            ("replica", &number),
            ("node", node),
        ];
        running.add(
            &labels,
            u8::from(replica.status == Some(ContainerStatus::Running)),
        );
    }

    let mut in_sync = Family::new(
        &mut text,
        "orchester_volume_copy_in_sync",
        "gauge",
        "Whether a node's copy of a replicated volume has everything.",
    );
    for volume in volumes {
        let Some(copy) = volume.copy else { continue };
        let container = volume.container.to_string();
        let number = volume.replica.to_string();
        let labels = [
            ("container", container.as_str()),
            ("replica", &number),
            ("volume", &volume.name),
            ("node", volume.node_name.as_deref().unwrap_or_default()),
        ];
        let behind = matches!(copy, types::VolumeCopy::Behind { .. });
        in_sync.add(&labels, u8::from(!behind));
    }
    text
}

fn name_of(node: &NodeStatusEntry) -> String {
    node.name
        .clone()
        .unwrap_or_else(|| data_encoding::HEXLOWER.encode(&node.entry.node_id[..8]))
}

/// What a container uses, as its cgroup counts it.
#[derive(Debug, PartialEq)]
struct Usage {
    cpu_seconds: f64,
    /// Without the files the kernel would drop first.
    memory_bytes: u64,
    /// How often a process was killed for want of memory.
    oom_kills: u64,
}

/// `None` once the container has ended.
fn usage(cgroups: &Path, replica: &ContainerEntry) -> Option<Usage> {
    let id = HelperContainerId {
        space: replica.container.space.clone(),
        name: replica.container.name.clone(),
        replica: replica.replica,
    };
    let cgroup = id.cgroup();
    let cgroup = cgroup.trim_start_matches('/');
    usage_v2(&cgroups.join(cgroup)).or_else(|| {
        usage_v1(
            &cgroups.join("cpuacct").join(cgroup),
            &cgroups.join("memory").join(cgroup),
        )
    })
}

fn usage_v2(dir: &Path) -> Option<Usage> {
    let inactive = value(&dir.join("memory.stat"), "inactive_file").unwrap_or(0);
    Some(Usage {
        cpu_seconds: value(&dir.join("cpu.stat"), "usage_usec")? as f64 / 1e6,
        memory_bytes: number(&dir.join("memory.current"))?.saturating_sub(inactive),
        oom_kills: value(&dir.join("memory.events"), "oom_kill").unwrap_or(0),
    })
}

/// On older distributions.
fn usage_v1(cpu: &Path, memory: &Path) -> Option<Usage> {
    let inactive = value(&memory.join("memory.stat"), "total_inactive_file").unwrap_or(0);
    Some(Usage {
        cpu_seconds: number(&cpu.join("cpuacct.usage"))? as f64 / 1e9,
        memory_bytes: number(&memory.join("memory.usage_in_bytes"))?.saturating_sub(inactive),
        oom_kills: value(&memory.join("memory.oom_control"), "oom_kill").unwrap_or(0),
    })
}

fn number(file: &Path) -> Option<u64> {
    std::fs::read_to_string(file).ok()?.trim().parse().ok()
}

/// The number after `key` in a file with one of each per line.
fn value(file: &Path, key: &str) -> Option<u64> {
    std::fs::read_to_string(file)
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
        .and_then(|value| value.trim().parse().ok())
}

fn render_usage(text: &mut String, used: &[(&ContainerEntry, Usage)]) {
    let mut family = |name, kind, help, value: &dyn Fn(&Usage) -> String| {
        let mut family = Family::new(text, name, kind, help);
        for (replica, usage) in used {
            let container = replica.container.to_string();
            let number = replica.replica.to_string();
            let labels = [("container", container.as_str()), ("replica", &number)];
            family.add(&labels, value(usage));
        }
    };
    family(
        "orchester_container_cpu_seconds_total",
        "counter",
        "Processor time of the containers on this node.",
        &|usage| usage.cpu_seconds.to_string(),
    );
    family(
        "orchester_container_memory_bytes",
        "gauge",
        "Memory of the containers on this node.",
        &|usage| usage.memory_bytes.to_string(),
    );
    family(
        "orchester_container_oom_kills_total",
        "counter",
        "Processes killed because their container was out of memory.",
        &|usage| usage.oom_kills.to_string(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replica(node: Option<&str>, status: Option<ContainerStatus>) -> ContainerEntry {
        ContainerEntry {
            container: "my-app/web".parse().unwrap(),
            replica: 1,
            node: node.map(|_| [1; 32]),
            node_name: node.map(str::to_owned),
            status,
            message: None,
            address: None,
            address_v6: None,
        }
    }

    #[test]
    fn replicas_and_nodes_are_shown_with_escaped_labels() {
        let node = NodeStatusEntry {
            entry: types::NodeRegistryEntry {
                node_id: [1; 32],
                capabilities: Vec::new(),
                addrs: Vec::new(),
            },
            name: Some("a\"b".to_owned()),
            liveness: Liveness::Dead,
            state: NodeState::Active,
        };
        let text = render(
            &[node],
            &[
                replica(Some("n1"), Some(ContainerStatus::Running)),
                replica(None, None),
            ],
            &[],
        );

        for line in [
            r#"orchester_node_up{node="a\"b"} 0"#,
            r#"orchester_node_schedulable{node="a\"b"} 1"#,
            r#"orchester_replica_running{container="my-app/web",replica="1",node="n1"} 1"#,
            r#"orchester_replica_running{container="my-app/web",replica="1",node=""} 0"#,
        ] {
            assert!(text.contains(line), "{line} is missing:\n{text}");
        }
    }

    #[test]
    fn what_a_container_uses_comes_from_its_cgroup() {
        let cgroups = tempfile::tempdir().unwrap();
        let dir = cgroups.path().join("orchester-my-app/web-1");
        std::fs::create_dir_all(&dir).unwrap();
        for (file, text) in [
            ("cpu.stat", "usage_usec 2500000\nuser_usec 1\n"),
            ("memory.current", "5000\n"),
            ("memory.stat", "anon 1\ninactive_file 1000\n"),
            ("memory.events", "oom 3\noom_kill 2\n"),
        ] {
            std::fs::write(dir.join(file), text).unwrap();
        }
        let replica = replica(Some("n1"), None);

        let used = usage(cgroups.path(), &replica).unwrap();
        assert_eq!(
            used,
            Usage {
                cpu_seconds: 2.5,
                memory_bytes: 4000,
                oom_kills: 2
            }
        );
        let mut text = String::new();
        render_usage(&mut text, &[(&replica, used)]);
        let line =
            r#"orchester_container_cpu_seconds_total{container="my-app/web",replica="1"} 2.5"#;
        assert!(text.contains(line), "{text}");

        let v1 = tempfile::tempdir().unwrap();
        assert_eq!(usage(v1.path(), &replica), None);
        for (file, text) in [
            (
                "cpuacct/orchester-my-app/web-1/cpuacct.usage",
                "1500000000\n",
            ),
            (
                "memory/orchester-my-app/web-1/memory.usage_in_bytes",
                "5000\n",
            ),
            (
                "memory/orchester-my-app/web-1/memory.stat",
                "inactive_file 1\ntotal_inactive_file 2000\n",
            ),
            (
                "memory/orchester-my-app/web-1/memory.oom_control",
                "under_oom 0\noom_kill 4\n",
            ),
        ] {
            let file = v1.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, text).unwrap();
        }
        assert_eq!(
            usage(v1.path(), &replica),
            Some(Usage {
                cpu_seconds: 1.5,
                memory_bytes: 3000,
                oom_kills: 4
            })
        );
    }
}
