//! The configuration of the proxies users bring (§11): for each container
//! with a `backend` on this node, the routes to the containers it serves,
//! in the proxy's own format. Those are the containers with `proxy` in the
//! proxy's space and below that have no nearer one.

use state::{Operation, Snapshot};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::net::Ipv4Addr;
use std::time::Duration;
use types::{
    Container, ContainerId, ContainerPath, ContainerSpec, ContainerStatus, LoadBalance,
    ProxyBackend, ProxyConfig, RunConfig, RunSpec, SpacePath,
};

use crate::node::Node;

/// Where a proxy finds what the node writes.
const TARGET: &str = "/etc/orchester";
/// Where Caddy looks for its configuration.
const CADDYFILE: &str = "/etc/caddy/Caddyfile";
/// How often the node looks for changes that no report tells of.
const CHECK_EVERY: Duration = Duration::from_secs(5);
/// How many tries in a row fail before the log says so: a proxy that just
/// started does not listen yet.
const QUIET_FAILURES: u32 = 3;

/// A replica that takes requests, as its node reports it.
type Running = (ContainerPath, Ipv4Addr);

/// Requests for a name (and a path) that go to a container.
#[derive(Debug, Clone, PartialEq)]
struct Route {
    host: String,
    path: Option<String>,
    container: ContainerPath,
    strategy: LoadBalance,
    port: u16,
    replicas: Vec<Ipv4Addr>,
}

/// How a proxy gets its certificates (`HTTPS` in its environment).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Https {
    /// From Let's Encrypt.
    Auto,
    /// Signed by the proxy itself, for names nobody outside can check.
    Internal,
    Off,
}

fn https(spec: &ContainerSpec) -> Https {
    match spec.env.get("HTTPS").map(String::as_str) {
        Some("off") => Https::Off,
        Some("internal") => Https::Internal,
        _ => Https::Auto,
    }
}

fn is_within(space: &SpacePath, parent: &SpacePath) -> bool {
    space
        .as_str()
        .strip_prefix(parent.as_str())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn containers(snapshot: &Snapshot) -> impl Iterator<Item = &Container> {
    snapshot.deployments.values().flat_map(|d| &d.containers)
}

/// The space of the proxies that serve a container in `space`.
fn proxy_space<'a>(
    containers: impl Iterator<Item = &'a Container>,
    space: &SpacePath,
) -> Option<&'a SpacePath> {
    containers
        .filter(|c| c.spec.backend.is_some() && is_within(space, &c.space))
        .map(|c| &c.space)
        .max_by_key(|space| space.as_str().len())
}

/// The name a container is served under, unless it only has a subdomain and
/// the proxy no `BASE_DOMAIN`.
fn host_of(config: &ProxyConfig, proxy: &ContainerSpec) -> Option<String> {
    let host = match (&config.domain, &config.subdomain) {
        (Some(domain), _) => domain.clone(),
        (None, subdomain) => {
            let base = proxy.env.get("BASE_DOMAIN")?;
            format!("{}.{base}", subdomain.as_ref()?)
        }
    };
    Some(host.to_ascii_lowercase())
}

/// Why a deployment cannot have the names it wants, if so: a proxy would
/// lead them to another container, or does not know its domain.
pub(crate) fn conflict(snapshot: &Snapshot, operation: &Operation) -> Option<String> {
    let Operation::Deploy {
        root,
        containers: new,
        ..
    } = operation
    else {
        return None;
    };
    let others = snapshot
        .deployments
        .iter()
        .filter(|(other, _)| *other != root)
        .flat_map(|(_, deployment)| &deployment.containers);
    // Its own come last, so that they are the ones in conflict.
    let all: Vec<&Container> = others.chain(new).collect();
    let mut taken: BTreeMap<(&SpacePath, String, &Option<String>), &Container> = BTreeMap::new();
    for (n, container) in all.iter().enumerate() {
        let Some(config) = &container.spec.proxy else {
            continue;
        };
        let nearest = proxy_space(all.iter().copied(), &container.space);
        let Some(proxy) = all
            .iter()
            .find(|c| c.spec.backend.is_some() && Some(&c.space) == nearest)
        else {
            continue;
        };
        let is_new = n + new.len() >= all.len();
        let Some(host) = host_of(config, &proxy.spec) else {
            if is_new {
                return Some(format!(
                    "{} has a subdomain, but its proxy {} has no BASE_DOMAIN in its `env`; set it, or use `domain`",
                    container.path(),
                    proxy.path()
                ));
            }
            continue;
        };
        let name = format!("{host}{}", config.path.as_deref().unwrap_or_default());
        if let Some(holder) = taken.insert((&proxy.space, host, &config.path), container)
            && is_new
        {
            return Some(format!(
                "{} cannot have {name}: {} has it",
                container.path(),
                holder.path()
            ));
        }
    }
    None
}

/// What `proxy` leads to, by name; for one name the longest path first. Of
/// two containers that want the same, the first by its path gets it.
fn routes(proxy: &Container, snapshot: &Snapshot, running: &[Running]) -> Vec<Route> {
    let mut served: Vec<&Container> = containers(snapshot)
        .filter(|c| c.spec.proxy.is_some())
        .filter(|c| proxy_space(containers(snapshot), &c.space) == Some(&proxy.space))
        .collect();
    served.sort_by_key(|c| c.path());
    let mut routes: Vec<Route> = Vec::new();
    for container in served {
        let Some(config) = &container.spec.proxy else {
            continue;
        };
        let Some(host) = host_of(config, &proxy.spec) else {
            tracing::warn!(container = %container.path(), proxy = %proxy.path(), "the proxy of a container with a subdomain has no BASE_DOMAIN");
            continue;
        };
        if let Some(first) = routes
            .iter()
            .find(|r| r.host == host && r.path == config.path)
        {
            tracing::warn!(container = %container.path(), %host, holder = %first.container, "another container has this name already");
            continue;
        }
        let path = container.path();
        let mut replicas: Vec<Ipv4Addr> = running
            .iter()
            .filter(|(running, _)| *running == path)
            .map(|(_, address)| *address)
            .collect();
        replicas.sort();
        routes.push(Route {
            host,
            path: config.path.clone(),
            container: path,
            strategy: config.strategy,
            port: config.port,
            replicas,
        });
    }
    routes.sort_by(|a, b| {
        let length = |r: &Route| r.path.as_ref().map_or(0, String::len);
        (&a.host, length(b), &a.path).cmp(&(&b.host, length(a), &b.path))
    });
    routes
}

/// The Caddyfile for `routes`. It has no global options, so that a
/// Caddyfile of the user can import it.
fn caddyfile(routes: &[Route], https: Https, email: Option<&str>) -> String {
    let mut out = String::from("# Written by orchester; changes are lost.\n");
    let scheme = if https == Https::Off { "http://" } else { "" };
    for site in routes.chunk_by(|a, b| a.host == b.host) {
        let _ = writeln!(out, "\n{scheme}{} {{", site[0].host);
        match (https, email) {
            (Https::Internal, _) => out.push_str("\ttls internal\n"),
            (Https::Auto, Some(email)) => {
                let _ = writeln!(out, "\ttls {email}");
            }
            _ => {}
        }
        out.push_str("\troute {\n");
        for (n, route) in site.iter().enumerate() {
            let _ = writeln!(out, "\t\t# {}", route.container);
            match &route.path {
                Some(path) => {
                    let _ = writeln!(out, "\t\t@path{n} path {path} {path}/*");
                    let _ = writeln!(out, "\t\thandle @path{n} {{");
                }
                None => out.push_str("\t\thandle {\n"),
            }
            if route.replicas.is_empty() {
                out.push_str("\t\t\trespond \"No replica is ready\" 503\n");
            } else {
                out.push_str("\t\t\treverse_proxy");
                for address in &route.replicas {
                    let _ = write!(out, " {address}:{}", route.port);
                }
                let policy = match route.strategy {
                    LoadBalance::RoundRobin => "round_robin",
                    LoadBalance::LeastConnections => "least_conn",
                    LoadBalance::Sticky => "cookie",
                    LoadBalance::Random => "random",
                };
                let _ = writeln!(
                    out,
                    " {{\n\t\t\t\tlb_policy {policy}\n\t\t\t\tlb_try_duration 5s\n\t\t\t\tfail_duration 5s\n\t\t\t}}"
                );
            }
            out.push_str("\t\t}\n");
        }
        out.push_str("\t}\n}\n");
    }
    out
}

/// The dynamic configuration of Traefik for `routes`: JSON, which its file
/// provider reads as YAML.
fn traefik(routes: &[Route], https: Https) -> String {
    use serde_json::json;
    let mut routers = serde_json::Map::new();
    let mut services = serde_json::Map::new();
    for route in routes {
        let name = route.container.to_string().replace('/', "-");
        let mut rule = format!("Host(`{}`)", route.host);
        if let Some(path) = &route.path {
            let _ = write!(rule, " && (Path(`{path}`) || PathPrefix(`{path}/`))");
        }
        if https == Https::Off {
            routers.insert(
                name.clone(),
                json!({ "rule": rule, "service": name, "entryPoints": ["web"] }),
            );
        } else {
            let tls = match https {
                Https::Auto => json!({ "certResolver": "orchester" }),
                _ => json!({}),
            };
            routers.insert(
                name.clone(),
                json!({ "rule": rule, "service": name, "entryPoints": ["websecure"], "tls": tls }),
            );
            routers.insert(
                format!("{name}-http"),
                json!({
                    "rule": rule,
                    "service": name,
                    "entryPoints": ["web"],
                    "middlewares": ["to-https"],
                }),
            );
        }
        let servers: Vec<_> = route
            .replicas
            .iter()
            .map(|address| json!({ "url": format!("http://{address}:{}", route.port) }))
            .collect();
        let mut balancer = json!({ "servers": servers });
        match route.strategy {
            LoadBalance::Sticky => balancer["sticky"] = json!({ "cookie": {} }),
            LoadBalance::LeastConnections => balancer["strategy"] = json!("p2c"),
            // Traefik knows no random choice.
            LoadBalance::RoundRobin | LoadBalance::Random => {}
        }
        services.insert(name, json!({ "loadBalancer": balancer }));
    }
    // Traefik refuses empty maps.
    let mut http = serde_json::Map::new();
    if !routers.is_empty() {
        if https != Https::Off {
            let redirect = json!({ "to-https": { "redirectScheme": { "scheme": "https" } } });
            http.insert("middlewares".to_owned(), redirect);
        }
        http.insert("routers".to_owned(), routers.into());
        http.insert("services".to_owned(), services.into());
    }
    let config = match http.is_empty() {
        true => json!({}),
        false => json!({ "http": http }),
    };
    format!("{config:#}\n")
}

/// The file the proxy `container` reads, and what is in it now.
fn config(
    container: &Container,
    backend: ProxyBackend,
    snapshot: &Snapshot,
    running: &[Running],
) -> (&'static str, String) {
    let routes = routes(container, snapshot, running);
    let https = https(&container.spec);
    match backend {
        ProxyBackend::Caddy => {
            let email = container.spec.env.get("ACME_EMAIL").map(String::as_str);
            ("Caddyfile", caddyfile(&routes, https, email))
        }
        ProxyBackend::Traefik => ("orchester.yaml", traefik(&routes, https)),
    }
}

/// The replicas that take requests, as the nodes report them.
async fn running(node: &Node) -> anyhow::Result<Vec<Running>> {
    let reports = node.registry.container_reports().await?;
    Ok(reports
        .values()
        .flat_map(|report| &report.containers)
        .filter(|c| c.status == ContainerStatus::Running)
        .filter_map(|c| Some((c.container.clone(), c.address?)))
        .collect())
}

/// Gives a proxy that is about to start its configuration, and has it read
/// it unless the user says how the proxy starts.
pub(crate) async fn attach(
    node: &Node,
    path: &ContainerPath,
    spec: &ContainerSpec,
    run: &mut RunSpec,
) -> anyhow::Result<()> {
    let Some(backend) = spec.backend else {
        return Ok(());
    };
    let container = Container {
        space: path.space.clone(),
        name: path.name.clone(),
        spec: spec.clone(),
    };
    let running = running(node).await?;
    let (file, contents) = config(&container, backend, &node.state.snapshot(), &running);
    run.config = Some(RunConfig {
        target: TARGET.to_owned(),
        files: BTreeMap::from([(file.to_owned(), contents)]),
    });
    if run.command.is_some() {
        return Ok(());
    }
    match backend {
        ProxyBackend::Caddy => {
            let covered = |path: &str| CADDYFILE.starts_with(path);
            if !run.files.contains_key(CADDYFILE) && !run.volumes.iter().any(|v| covered(&v.target))
            {
                let import = format!("import {TARGET}/{file}\n");
                run.files.insert(CADDYFILE.to_owned(), import);
            }
        }
        ProxyBackend::Traefik => run.command = Some(traefik_command(spec)),
    }
    Ok(())
}

fn traefik_command(spec: &ContainerSpec) -> Vec<String> {
    let mut command = vec![
        "traefik".to_owned(),
        format!("--providers.file.directory={TARGET}"),
        "--entryPoints.web.address=:80".to_owned(),
    ];
    if https(spec) != Https::Off {
        command.push("--entryPoints.websecure.address=:443".to_owned());
    }
    if https(spec) == Https::Auto {
        let acme = "--certificatesResolvers.orchester.acme";
        command.push(format!("{acme}.tlsChallenge=true"));
        command.push(format!("{acme}.storage=/data/acme.json"));
        if let Some(email) = spec.env.get("ACME_EMAIL") {
            command.push(format!("{acme}.email={email}"));
        }
    }
    command
}

/// What the node last wrote for a proxy, and how often in a row the proxy
/// did not take it.
#[derive(Default)]
struct Written {
    contents: String,
    failures: u32,
}

/// Rewrites the configuration of this node's proxies when what they serve
/// changes, and has them read it.
pub(crate) async fn keep(node: Node) {
    use n0_future::StreamExt;
    let Ok(own_id) = node.registry.own_id() else {
        return;
    };
    let events = match node.registry.status_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch the container reports for the proxies");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    let mut written: BTreeMap<String, Written> = BTreeMap::new();
    loop {
        if let Err(e) = refresh(&node, own_id, &mut written).await {
            tracing::warn!(error = %e, "could not configure the proxies");
        }
        tokio::select! {
            event = events.next() => if event.is_none() { return },
            () = tokio::time::sleep(CHECK_EVERY) => {}
        }
    }
}

async fn refresh(
    node: &Node,
    own_id: iroh::PublicKey,
    written: &mut BTreeMap<String, Written>,
) -> anyhow::Result<()> {
    let snapshot = node.state.snapshot();
    let proxies: Vec<(&Container, ProxyBackend)> = containers(&snapshot)
        .filter_map(|container| Some((container, container.spec.backend?)))
        .collect();
    if proxies.is_empty() {
        written.clear();
        return Ok(());
    }
    let reports = node.registry.container_reports().await?;
    let running = running(node).await?;
    let mut here = std::collections::BTreeSet::new();
    for (container, backend) in proxies {
        let path = container.path();
        let replicas = reports
            .get(&own_id)
            .into_iter()
            .flat_map(|report| &report.containers)
            .filter(|c| c.container == path)
            .filter(|c| {
                matches!(
                    c.status,
                    ContainerStatus::Running
                        | ContainerStatus::Starting
                        | ContainerStatus::Unhealthy
                )
            });
        for replica in replicas {
            let id = ContainerId::of(&path.space, &path.name, replica.replica);
            here.insert(id.0.clone());
            let (file, contents) = config(container, backend, &snapshot, &running);
            let last = written.entry(id.0.clone()).or_default();
            if last.contents == contents {
                continue;
            }
            match update(node, &id, backend, file, &contents).await {
                Ok(()) => {
                    tracing::info!(id = %id.0, "configured a proxy");
                    *last = Written {
                        contents,
                        failures: 0,
                    };
                }
                Err(e) => {
                    last.failures += 1;
                    if last.failures == QUIET_FAILURES {
                        tracing::warn!(id = %id.0, error = %e, "a proxy does not take its configuration");
                    }
                }
            }
        }
    }
    // One that starts again is told again.
    written.retain(|id, _| here.contains(id));
    Ok(())
}

async fn update(
    node: &Node,
    id: &ContainerId,
    backend: ProxyBackend,
    file: &str,
    contents: &str,
) -> anyhow::Result<()> {
    node.runtime.write_config(id, file, contents).await?;
    // Traefik watches the directory.
    if backend == ProxyBackend::Caddy {
        let reload = ["caddy", "reload", "--config", CADDYFILE].map(str::to_owned);
        let status = node.runtime.exec(id, &reload).await?;
        anyhow::ensure!(
            status == 0,
            "`{}` exited with {status}; `orchester logs {}` may say why",
            reload.join(" "),
            id.0.rsplit_once('/')
                .map_or(id.0.as_str(), |(path, _)| path),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use state::{Deployment, OpHash};

    fn container(path: &str, spec: ContainerSpec) -> Container {
        let path: ContainerPath = path.parse().unwrap();
        Container {
            space: path.space,
            name: path.name,
            spec,
        }
    }

    fn proxy(path: &str) -> Container {
        let spec = ContainerSpec {
            backend: Some(ProxyBackend::Caddy),
            env: BTreeMap::from([("BASE_DOMAIN".to_owned(), "example.com".to_owned())]),
            ..ContainerSpec::new("caddy:2")
        };
        container(path, spec)
    }

    fn served(path: &str, subdomain: &str, below: Option<&str>) -> Container {
        let config = ProxyConfig {
            subdomain: Some(subdomain.to_owned()),
            domain: None,
            path: below.map(str::to_owned),
            port: 8080,
            strategy: LoadBalance::RoundRobin,
            health_check: None,
        };
        let spec = ContainerSpec {
            proxy: Some(config),
            ..ContainerSpec::new("app")
        };
        container(path, spec)
    }

    fn snapshot(containers: Vec<Container>) -> Snapshot {
        let mut snapshot = Snapshot::default();
        for (n, container) in containers.into_iter().enumerate() {
            snapshot.deployments.insert(
                format!("root{n}").parse().unwrap(),
                Deployment {
                    containers: vec![container],
                    restarts: 0,
                    seq: 1,
                    deploy_seq: 1,
                    version: OpHash([0; 32]),
                },
            );
        }
        snapshot
    }

    fn running(entries: &[(&str, u8)]) -> Vec<Running> {
        entries
            .iter()
            .map(|(path, last)| (path.parse().unwrap(), Ipv4Addr::new(10, 213, 1, *last)))
            .collect()
    }

    #[test]
    fn a_container_is_served_by_the_nearest_proxy_above_it() {
        let (outer, inner) = (proxy("shop/edge"), proxy("shop/team/edge"));
        let snapshot = snapshot(vec![
            outer.clone(),
            inner.clone(),
            served("shop/web", "www", None),
            served("shop/team/api/app", "api", None),
            served("other/web", "other", None),
        ]);
        let hosts = |proxy: &Container| -> Vec<String> {
            let routes = routes(proxy, &snapshot, &[]);
            routes.into_iter().map(|route| route.host).collect()
        };

        assert_eq!(hosts(&outer), ["www.example.com"]);
        assert_eq!(hosts(&inner), ["api.example.com"]);
    }

    #[test]
    fn the_longest_path_comes_first_and_the_first_container_keeps_a_name() {
        let edge = proxy("shop/edge");
        let snapshot = snapshot(vec![
            edge.clone(),
            served("shop/web", "www", None),
            served("shop/api", "www", Some("/api")),
            served("shop/admin", "www", Some("/api/admin")),
            served("shop/late", "www", Some("/api")),
        ]);

        let routes = routes(&edge, &snapshot, &[]);

        let order: Vec<&str> = routes.iter().map(|r| r.container.name.as_str()).collect();
        assert_eq!(order, ["admin", "api", "web"]);
    }

    #[test]
    fn the_caddyfile_leads_to_the_replicas_that_run() {
        let edge = proxy("shop/edge");
        let snapshot = snapshot(vec![
            edge.clone(),
            served("shop/web", "www", None),
            served("shop/api", "www", Some("/api")),
        ]);
        let running = running(&[("shop/web", 3), ("shop/web", 2), ("other/web", 9)]);
        let routes = routes(&edge, &snapshot, &running);

        let text = caddyfile(&routes, Https::Auto, Some("me@example.com"));

        assert_eq!(
            text,
            "# Written by orchester; changes are lost.

www.example.com {
\ttls me@example.com
\troute {
\t\t# shop/api
\t\t@path0 path /api /api/*
\t\thandle @path0 {
\t\t\trespond \"No replica is ready\" 503
\t\t}
\t\t# shop/web
\t\thandle {
\t\t\treverse_proxy 10.213.1.2:8080 10.213.1.3:8080 {
\t\t\t\tlb_policy round_robin
\t\t\t\tlb_try_duration 5s
\t\t\t\tfail_duration 5s
\t\t\t}
\t\t}
\t}
}
"
        );
        assert!(caddyfile(&routes, Https::Off, None).contains("\nhttp://www.example.com {\n"));
        assert!(caddyfile(&routes, Https::Internal, None).contains("\ttls internal\n"));
    }

    #[test]
    fn a_name_that_another_container_has_is_refused() {
        let edge = proxy("shop/edge");
        let snapshot = snapshot(vec![edge, served("shop/web", "www", None)]);
        let wants = |container: Container| {
            let deploy = Operation::Deploy {
                root: "more".parse().unwrap(),
                containers: vec![container],
                seq: 1,
            };
            conflict(&snapshot, &deploy)
        };

        let refused = wants(served("shop/blog", "www", None)).unwrap();
        assert_eq!(
            refused,
            "shop/blog cannot have www.example.com: shop/web has it"
        );
        assert_eq!(wants(served("shop/blog", "www", Some("/blog"))), None);
        assert_eq!(wants(served("other/blog", "www", None)), None);
        let mut nameless = proxy("other/edge");
        nameless.spec.env.clear();
        nameless.spec.proxy = served("x/y", "www", None).spec.proxy;
        assert!(wants(nameless).unwrap().contains("BASE_DOMAIN"));
    }

    #[test]
    fn traefik_gets_routers_and_services() {
        let edge = proxy("shop/edge");
        let snapshot = snapshot(vec![edge.clone(), served("shop/api", "www", Some("/api"))]);
        let routes = routes(&edge, &snapshot, &running(&[("shop/api", 2)]));

        let config: serde_json::Value =
            serde_json::from_str(&traefik(&routes, Https::Auto)).unwrap();

        let http = &config["http"];
        assert_eq!(
            http["routers"]["shop-api"]["rule"],
            "Host(`www.example.com`) && (Path(`/api`) || PathPrefix(`/api/`))"
        );
        assert_eq!(
            http["routers"]["shop-api"]["tls"]["certResolver"],
            "orchester"
        );
        assert_eq!(
            http["services"]["shop-api"]["loadBalancer"]["servers"][0]["url"],
            "http://10.213.1.2:8080"
        );
        assert_eq!(traefik(&[], Https::Auto), "{}\n");
    }
}
