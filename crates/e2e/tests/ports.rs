//! End-to-end tests of ports of the nodes that lead to containers.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

/// Pulling and starting a container takes longer than a sync.
const PATIENCE: Duration = Duration::from_secs(90);

fn deploy(cluster: &Cluster, app: &str, port: &str) -> e2e::Output {
    let compose = format!(
        "let web = container(#{{ image: \"registry:5000/orchester-test:1\", ports: [port(#{{ {port} }})] }});\n"
    );
    let write = format!("mkdir -p /tmp/{app} && cat > /tmp/{app}/compose.rhai");
    cluster
        .exec("admin", &["sh", "-c", &write], Some(&compose))
        .expect_success();
    cluster.admin(&["deploy", &format!("/tmp/{app}")])
}

/// Whether the test image's web server answers `machine` at `url`.
fn answers(cluster: &Cluster, machine: &str, url: &str) -> bool {
    let answer = cluster.exec(
        machine,
        &["curl", "-fsS", "--noproxy", "*", "--max-time", "3", url],
        None,
    );
    answer.stdout.contains("orchester-test")
}

/// The STATUS of `container` in `ps`, and its node.
fn placed(cluster: &Cluster, container: &str) -> Option<(String, String)> {
    let listed = cluster.admin(&["ps"]);
    let row = listed.stdout.lines().find(|l| l.starts_with(container))?;
    let columns: Vec<&str> = row.split_whitespace().collect();
    Some((columns.get(2)?.to_string(), columns.get(3)?.to_string()))
}

fn node_of(cluster: &Cluster, container: &str) -> String {
    eventually_within(PATIENCE, &format!("{container} runs"), || {
        placed(cluster, container).is_some_and(|(_, status)| status == "Running")
    });
    placed(cluster, container).unwrap().0
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn an_exposed_port_answers_on_every_node() {
    let cluster = Cluster::start("expose", 2);
    cluster.init();
    cluster.join(2);
    deploy(&cluster, "shop", "container: 8080, host: 80, expose: true").expect_success();
    let node = node_of(&cluster, "shop/web");

    for n in ["node1", "node2"] {
        // From another machine, and on the node itself.
        for (from, url) in [
            ("admin", format!("http://{n}/")),
            (n, "http://localhost/".to_owned()),
        ] {
            eventually_within(PATIENCE, &format!("{from} reaches {url} of {n}"), || {
                answers(&cluster, from, &url)
            });
        }
    }

    // The port is the shop's in the whole cluster.
    let refused = deploy(&cluster, "blog", "container: 8080, host: 80").expect_failure();
    assert!(refused.contains("shop/web has it"), "{refused}");
    cluster.admin(&["undeploy", "shop"]).expect_success();
    eventually_within(PATIENCE, "the port is closed", || {
        !answers(&cluster, "admin", &format!("http://{node}/"))
    });
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_host_port_answers_where_the_container_runs() {
    let cluster = Cluster::start("host-port", 2);
    cluster.init();
    cluster.join(2);
    deploy(&cluster, "one", "container: 8080, host: 8000").expect_success();
    deploy(&cluster, "two", "container: 8080, host: 8000").expect_success();

    // The port keeps them apart.
    let (one, two) = (node_of(&cluster, "one/web"), node_of(&cluster, "two/web"));
    assert_ne!(one, two);
    for node in [&one, &two] {
        eventually_within(PATIENCE, &format!("{node} answers"), || {
            answers(&cluster, "admin", &format!("http://{node}:8000/"))
        });
    }

    // What the machine itself serves stays its own.
    deploy(&cluster, "ssh", "container: 8080, host: 22").expect_success();
    eventually_within(PATIENCE, "ps says who has the port", || {
        let listed = cluster.admin(&["ps"]);
        listed
            .stdout
            .contains("port 22/tcp of this node is taken by another program")
    });
}
