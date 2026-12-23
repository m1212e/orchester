//! End-to-end tests of service discovery (D11): a container resolves the
//! replicas of its own space, its ancestors and its children by name, and
//! nothing of a sibling space.
//!
//! The containers look names up themselves, with the resolver and the
//! `resolv.conf` the node gave them (`busybox nslookup`, which applies the
//! search list), and print the answers to their log.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const IMAGE: &str = "registry:5000/orchester-test:1";

/// Pulling and starting containers takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(120);

/// How long the cluster has to move a replica off a stopped node (D9.5).
const MOVE_WITHIN: Duration = Duration::from_secs(90);

/// A container of the test image that serves HTTP.
fn server(name: &str) -> String {
    format!("let {name} = container(#{{ image: \"{IMAGE}\" }});\n")
}

/// A container `api` that looks each of `names` up every 2 s and prints
/// the answers between `== <name>` markers.
fn asking(names: &[&str]) -> String {
    let lookups: String = names
        .iter()
        .map(|name| format!("echo '== {name}'; busybox nslookup -type=a {name} 2>&1; "))
        .collect();
    format!(
        "let api = container(#{{ image: \"{IMAGE}\", command: [\"busybox\", \"sh\", \"-c\", \"while true; do {lookups}echo '== end'; sleep 2; done & exec busybox httpd -f -p 8080\"] }});\n"
    )
}

/// A cluster of `nodes` nodes with `files` deployed as `/tmp/my-app`.
fn deployed(name: &str, nodes: usize, files: &[(&str, &str)]) -> Cluster {
    let cluster = Cluster::start(name, nodes);
    cluster.init();
    for n in 2..=nodes {
        cluster.join(n);
    }
    for (path, text) in files {
        cluster
            .exec(
                "admin",
                &[
                    "sh",
                    "-c",
                    &format!("mkdir -p \"$(dirname {path})\" && cat > {path}"),
                ],
                Some(text),
            )
            .expect_success();
    }
    cluster.admin(&["deploy", "/tmp/my-app"]).expect_success();
    cluster
}

/// A running replica as `orchester ps` shows it: container, node, address.
#[derive(Debug, Clone, PartialEq)]
struct Replica {
    container: String,
    node: String,
    address: String,
}

/// The running replicas with an overlay address.
fn running(cluster: &Cluster) -> Vec<Replica> {
    let listed = cluster.admin(&["ps"]);
    if !listed.success || !listed.stdout.starts_with("CONTAINER") {
        return Vec::new();
    }
    listed
        .stdout
        .lines()
        .skip(1)
        .map(|line| line.split_whitespace().collect::<Vec<_>>())
        .filter(|row| row.len() == 5 && row[3] == "Running" && row[4].starts_with("10.213."))
        .map(|row| Replica {
            container: row[0].to_owned(),
            node: row[2].to_owned(),
            address: row[4].to_owned(),
        })
        .collect()
}

/// The replica of `container`, once every one of `all` runs.
fn wait_for(cluster: &Cluster, all: &[&str]) -> Vec<Replica> {
    let mut replicas = Vec::new();
    eventually_within(PATIENCE, &format!("{all:?} run with addresses"), || {
        replicas = running(cluster);
        all.iter()
            .all(|c| replicas.iter().any(|r| r.container == *c))
    });
    replicas
}

fn find(replicas: &[Replica], container: &str) -> Replica {
    replicas
        .iter()
        .find(|r| r.container == container)
        .unwrap_or_else(|| panic!("{container} runs: {replicas:?}"))
        .clone()
}

/// The answers of the last complete round of lookups in `api`'s log, by
/// name: the addresses `nslookup` printed after a `Name:` line, or `None`
/// when it found nothing.
fn last_answers(cluster: &Cluster) -> Option<Vec<(String, Option<Vec<String>>)>> {
    let logs = cluster.admin(&["logs", "my-app/api/api"]);
    if !logs.success {
        return None;
    }
    let lines: Vec<&str> = logs.stdout.lines().collect();
    let end = lines.iter().rposition(|line| *line == "== end")?;
    let start = lines[..end]
        .iter()
        .rposition(|line| *line == "== end")
        .map_or(0, |i| i + 1);
    let mut answers = Vec::new();
    let mut current: Option<(String, Vec<String>, bool)> = None;
    for line in &lines[start..end] {
        if let Some(name) = line.strip_prefix("== ") {
            if let Some((name, addresses, named)) = current.take() {
                answers.push((name, named.then_some(addresses)));
            }
            current = Some((name.to_owned(), Vec::new(), false));
        } else if let Some((_, addresses, named)) = current.as_mut() {
            if line.starts_with("Name:") {
                *named = true;
            } else if *named && let Some(address) = line.strip_prefix("Address:") {
                addresses.push(address.trim().to_owned());
            }
        }
    }
    if let Some((name, addresses, named)) = current {
        answers.push((name, named.then_some(addresses)));
    }
    Some(answers)
}

/// What the last round of lookups in `api` answered for `name`.
fn answer(cluster: &Cluster, name: &str) -> Option<Option<Vec<String>>> {
    last_answers(cluster)?
        .into_iter()
        .find(|(asked, _)| asked == name)
        .map(|(_, addresses)| addresses)
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_resolves_a_service_in_its_parent_space() {
    let cluster = deployed(
        "dns-parent",
        2,
        &[
            ("/tmp/my-app/compose.rhai", &server("web")),
            (
                "/tmp/my-app/api/compose.rhai",
                &asking(&["web.my-app.internal", "web"]),
            ),
        ],
    );
    let replicas = wait_for(&cluster, &["my-app/web", "my-app/api/api"]);
    let web = find(&replicas, "my-app/web");

    for name in ["web.my-app.internal", "web"] {
        eventually_within(PATIENCE, &format!("api resolves {name}"), || {
            answer(&cluster, name) == Some(Some(vec![web.address.clone()]))
        });
    }
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_container_cannot_resolve_a_sibling_space() {
    let cluster = deployed(
        "dns-sibling",
        2,
        &[
            ("/tmp/my-app/compose.rhai", &server("web")),
            ("/tmp/my-app/workers/compose.rhai", &server("worker")),
            (
                "/tmp/my-app/api/compose.rhai",
                &asking(&["web.my-app.internal", "worker.workers.my-app.internal"]),
            ),
        ],
    );
    let replicas = wait_for(
        &cluster,
        &["my-app/web", "my-app/workers/worker", "my-app/api/api"],
    );
    let web = find(&replicas, "my-app/web");

    // Once the resolver knows the parent's replica, it knows the sibling's
    // too (both are announced the same way): yet it does not tell api.
    eventually_within(PATIENCE, "api resolves web", || {
        answer(&cluster, "web.my-app.internal") == Some(Some(vec![web.address.clone()]))
    });
    let logs = cluster.admin(&["logs", "my-app/api/api"]).expect_success();
    assert_eq!(
        answer(&cluster, "worker.workers.my-app.internal"),
        Some(None),
        "{logs}"
    );
    assert!(
        logs.contains("server can't find worker.workers.my-app.internal: NXDOMAIN"),
        "{logs}"
    );
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn names_follow_a_moved_container() {
    let cluster = deployed(
        "dns-moves",
        3,
        &[
            ("/tmp/my-app/compose.rhai", &server("web")),
            (
                "/tmp/my-app/api/compose.rhai",
                &asking(&["web.my-app.internal"]),
            ),
        ],
    );
    let mut replicas = wait_for(&cluster, &["my-app/web", "my-app/api/api"]);
    let web = find(&replicas, "my-app/web");
    // api must not run on the node that stops.
    if find(&replicas, "my-app/api/api").node == web.node {
        let other = ["node1", "node2", "node3"]
            .into_iter()
            .find(|n| *n != web.node)
            .unwrap();
        cluster
            .admin(&["pin", "set", "my-app/api/api", other])
            .expect_success();
        eventually_within(PATIENCE, &format!("api moves to {other}"), || {
            replicas = running(&cluster);
            replicas
                .iter()
                .any(|r| r.container == "my-app/api/api" && r.node == other)
        });
    }
    eventually_within(PATIENCE, "api resolves web", || {
        answer(&cluster, "web.my-app.internal") == Some(Some(vec![web.address.clone()]))
    });
    let n: usize = web.node.strip_prefix("node").unwrap().parse().unwrap();

    cluster.stop(n);

    let mut moved = web.clone();
    eventually_within(MOVE_WITHIN, "web runs on another node", || {
        moved = find_or_none(&running(&cluster), "my-app/web").unwrap_or(web.clone());
        moved.node != web.node
    });
    eventually_within(PATIENCE, "api resolves web's new address", || {
        answer(&cluster, "web.my-app.internal") == Some(Some(vec![moved.address.clone()]))
    });
}

fn find_or_none(replicas: &[Replica], container: &str) -> Option<Replica> {
    replicas.iter().find(|r| r.container == container).cloned()
}
