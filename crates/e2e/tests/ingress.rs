//! End-to-end tests of a proxy that orchester configures (§11), with Caddy.

use e2e::{Cluster, eventually_within};
use std::time::Duration;

const PATIENCE: Duration = Duration::from_secs(120);

const EDGE: &str = r#"
let edge = container(#{
    image: "registry:5000/caddy:2",
    backend: ProxyBackend::Caddy,
    ports: [port(#{ container: 443, host: 443, expose: true })],
    env: #{ BASE_DOMAIN: "example.test", HTTPS: "internal", HOME: "/data" },
    volumes: [volume(#{ name: "data", mount: "/data" })],
});
"#;

fn web(version: &str) -> String {
    format!(
        r#"{EDGE}
let web = container(#{{
    image: "registry:5000/orchester-test:1",
    replicas: 2,
    files: #{{ "/version": "{version}" }},
    proxy: proxy(#{{ subdomain: "www", port: 8080, health_check: health_check(#{{ path: "/version" }}) }}),
}});
"#
    )
}

const API: &str = r#"
let api = container(#{
    image: "registry:5000/orchester-test:1",
    files: #{ "/api/version": "the api" },
    proxy: proxy(#{ domain: "www.example.test", path: "/api", port: 8080 }),
});
"#;

fn write(cluster: &Cluster, dir: &str, compose: &str) {
    let command = format!("mkdir -p {dir} && cat > {dir}/compose.rhai");
    cluster
        .exec("admin", &["sh", "-c", &command], Some(compose))
        .expect_success();
}

/// What `https://www.example.test<path>` answers by way of `node`.
fn get(cluster: &Cluster, node: &str, path: &str) -> String {
    let command = format!(
        "ip=$(getent hosts {node} | cut -d' ' -f1); \
         curl -fsSk --noproxy '*' --max-time 3 --resolve www.example.test:443:$ip https://www.example.test{path}"
    );
    cluster.exec("admin", &["sh", "-c", &command], None).stdout
}

#[test]
#[ignore = "needs Docker; run with `just e2e`"]
fn a_proxy_follows_the_containers_it_serves() {
    let cluster = Cluster::start("ingress", 2);
    cluster.init();
    cluster.join(2);
    cluster.push_caddy();
    write(&cluster, "/tmp/shop", &web("one"));
    write(&cluster, "/tmp/shop/api", API);
    cluster.admin(&["deploy", "/tmp/shop"]).expect_success();

    for node in ["node1", "node2"] {
        eventually_within(PATIENCE, &format!("{node} leads to the web server"), || {
            get(&cluster, node, "/version") == "one"
        });
        eventually_within(PATIENCE, &format!("{node} leads to the api"), || {
            get(&cluster, node, "/api/version") == "the api"
        });
    }
    eventually_within(PATIENCE, "both web servers run", || {
        let listed = cluster.admin(&["ps"]).stdout;
        let web = |line: &&str| line.starts_with("shop/web") && line.contains("Running");
        listed.lines().filter(web).count() == 2
    });

    // Caddy opens a new socket for each configuration. Without this switch,
    // the kernel resets the connections that wait on the old one.
    for node in [1, 2] {
        for netns in cluster.netns(node) {
            let switch = ["cat", "/proc/sys/net/ipv4/tcp_migrate_req"];
            let set = cluster.in_netns(node, &netns, &switch).stdout;
            assert_eq!(set.trim(), "1", "in {netns} on node{node}");
        }
    }

    // A deployment replaces both web servers; no request may fail.
    let ask = r#"ip=$(getent hosts node1 | cut -d' ' -f1); nohup sh -c "while [ ! -e /tmp/done ]; do
            curl -fsSk --noproxy '*' --max-time 8 --resolve www.example.test:443:$ip https://www.example.test/version >/dev/null || date +%T
            echo >>/tmp/asked
            sleep 0.05
        done" >/tmp/failed 2>&1 &"#;
    cluster
        .exec("admin", &["sh", "-c", ask], None)
        .expect_success();
    write(&cluster, "/tmp/shop", &web("two"));
    cluster.admin(&["deploy", "/tmp/shop"]).expect_success();
    let mut in_a_row = 0;
    eventually_within(PATIENCE, "only the new version answers", || {
        match get(&cluster, "node2", "/version").as_str() {
            "two" => in_a_row += 1,
            _ => in_a_row = 0,
        }
        in_a_row >= 10
    });
    let read = "touch /tmp/done; cat /tmp/failed; wc -l </tmp/asked >&2";
    let asked = cluster.exec("admin", &["sh", "-c", read], None);
    assert_eq!(asked.stdout, "", "of {} requests", asked.stderr);
    let count: u32 = asked.stderr.trim().parse().expect("a number of requests");
    assert!(count > 50, "only {count} requests");
}
