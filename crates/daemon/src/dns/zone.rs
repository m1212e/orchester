//! The `internal.` zone (D11.1): the replicas the nodes announce on
//! `orchester/dns`, by their fully qualified names. Pure.

use iroh::PublicKey;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::time::{Duration, Instant};
use types::{ContainerPath, Liveness};

/// The zone every name of a container lives under.
pub(crate) const ZONE: &str = "internal.";

/// How long a node's records count after its last announcement.
pub(crate) const RECORDS_FOR: Duration = Duration::from_secs(30);

/// A replica a node announces: its container, replica number and overlay
/// address.
pub(crate) type Record = (ContainerPath, u32, Ipv4Addr);

/// The fully qualified name of a container's replica set: its name, then
/// its space's segments from the innermost out, then `internal.`
/// (`web` in `my-app/api` is `web.api.my-app.internal.`).
pub(crate) fn fqdn(container: &ContainerPath) -> String {
    let mut labels = vec![container.name.as_str()];
    let segments: Vec<&str> = container.space.segments().collect();
    labels.extend(segments.into_iter().rev());
    labels.push(ZONE);
    labels.join(".")
}

/// The container a fully qualified name of the zone names (the inverse
/// of [`fqdn`]), if it names one.
pub(crate) fn container_of(name: &str) -> Option<ContainerPath> {
    let name = normalize(name);
    let inner = name.strip_suffix(&format!(".{ZONE}"))?;
    let mut labels: Vec<&str> = inner.split('.').collect();
    let container = labels.remove(0);
    labels.reverse();
    let space = labels.join("/").parse().ok()?;
    types::is_valid_segment(container).then(|| ContainerPath::new(space, container))
}

/// The search list of a container in `space`: its space and each
/// ancestor, the nearest first, then `internal`
/// (`api.my-app.internal my-app.internal internal`).
pub(crate) fn search_list(space: &types::SpacePath) -> Vec<String> {
    let segments: Vec<&str> = space.segments().collect();
    let zone = ZONE.trim_end_matches('.');
    let mut list: Vec<String> = (1..=segments.len())
        .rev()
        .map(|depth| {
            let mut labels: Vec<&str> = segments[..depth].iter().rev().copied().collect();
            labels.push(zone);
            labels.join(".")
        })
        .collect();
    list.push(zone.to_owned());
    list
}

/// The `resolv.conf` of a container in `space` whose node answers on
/// `nameserver` (D11.2).
pub(crate) fn resolv_conf(nameserver: Ipv4Addr, space: &types::SpacePath) -> String {
    format!(
        "nameserver {nameserver}\nsearch {}\noptions ndots:2\n",
        search_list(space).join(" ")
    )
}

/// `name` in the form `fqdn` writes it: lowercase, with the final dot.
pub(crate) fn normalize(name: &str) -> String {
    let mut name = name.to_ascii_lowercase();
    if !name.ends_with('.') {
        name.push('.');
    }
    name
}

/// The records each node announced, and when it last did.
#[derive(Debug, Default, Clone)]
pub(crate) struct Zone {
    nodes: BTreeMap<PublicKey, (Instant, Vec<Record>)>,
}

impl Zone {
    /// `node` runs `records` as of `now`; replaces what it announced before.
    pub(crate) fn announce(&mut self, node: PublicKey, records: Vec<Record>, now: Instant) {
        self.nodes.insert(node, (now, records));
    }

    /// Drops the records of nodes not heard from for 30 s before `now`, or
    /// that `liveness` says are `Dead`.
    pub(crate) fn expire(&mut self, now: Instant, liveness: impl Fn(PublicKey) -> Liveness) {
        self.nodes.retain(|node, (at, _)| {
            now.saturating_duration_since(*at) < RECORDS_FOR && liveness(*node) != Liveness::Dead
        });
    }

    /// The addresses of the replicas named `name` (with or without the
    /// final dot, in any case), sorted.
    pub(crate) fn lookup(&self, name: &str) -> Vec<Ipv4Addr> {
        let name = normalize(name);
        let mut found: Vec<Ipv4Addr> = self
            .records()
            .filter(|(container, _, _)| fqdn(container) == name)
            .map(|(_, _, address)| *address)
            .collect();
        found.sort();
        found.dedup();
        found
    }

    /// Every record that counts.
    pub(crate) fn records(&self) -> impl Iterator<Item = &Record> {
        self.nodes.values().flat_map(|(_, records)| records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(space: &str, name: &str) -> ContainerPath {
        ContainerPath::new(space.parse().unwrap(), name)
    }

    fn node(n: u8) -> PublicKey {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn the_fqdn_reverses_the_space() {
        assert_eq!(fqdn(&path("my-app", "db")), "db.my-app.internal.");
        assert_eq!(fqdn(&path("a/b", "name")), "name.b.a.internal.");
        assert_eq!(
            fqdn(&path("my-app/api/v2", "web")),
            "web.v2.api.my-app.internal."
        );
        for container in [path("my-app", "db"), path("my-app/api/v2", "web")] {
            assert_eq!(container_of(&fqdn(&container)), Some(container));
        }
        assert_eq!(
            container_of("WEB.my-app.internal"),
            Some(path("my-app", "web"))
        );
        assert_eq!(container_of("my-app.internal."), None);
        assert_eq!(container_of("example.com."), None);
    }

    #[test]
    fn a_container_searches_its_space_its_ancestors_then_the_zone() {
        assert_eq!(
            resolv_conf(Ipv4Addr::new(10, 213, 1, 1), &"my-app/api".parse().unwrap()),
            "nameserver 10.213.1.1\nsearch api.my-app.internal my-app.internal internal\noptions ndots:2\n"
        );
        assert_eq!(
            search_list(&"my-app".parse().unwrap()),
            ["my-app.internal", "internal"]
        );
    }

    #[test]
    fn stale_records_expire() {
        let start = Instant::now();
        let alive = |_| Liveness::Alive;
        let mut zone = Zone::default();
        let web = path("my-app", "web");
        zone.announce(
            node(1),
            vec![
                (web.clone(), 0, Ipv4Addr::new(10, 213, 1, 2)),
                (path("my-app", "db"), 0, Ipv4Addr::new(10, 213, 1, 3)),
            ],
            start,
        );
        zone.announce(
            node(2),
            vec![(web.clone(), 1, Ipv4Addr::new(10, 213, 2, 2))],
            start + Duration::from_secs(20),
        );
        assert_eq!(
            zone.lookup("web.my-app.internal."),
            [Ipv4Addr::new(10, 213, 1, 2), Ipv4Addr::new(10, 213, 2, 2)]
        );
        assert_eq!(
            zone.lookup("WEB.my-app.internal"),
            zone.lookup("web.my-app.internal.")
        );

        // 29 s after node 1's announcement, all still count.
        zone.expire(start + Duration::from_secs(29), alive);
        assert_eq!(zone.lookup("web.my-app.internal.").len(), 2);

        // 30 s after it, node 1's records are gone; node 2's stay.
        zone.expire(start + RECORDS_FOR, alive);
        assert_eq!(
            zone.lookup("web.my-app.internal."),
            [Ipv4Addr::new(10, 213, 2, 2)]
        );
        assert!(zone.lookup("db.my-app.internal.").is_empty());

        // A new announcement replaces the old one.
        let later = start + Duration::from_secs(40);
        zone.announce(node(2), Vec::new(), later);
        assert!(zone.lookup("web.my-app.internal.").is_empty());

        // A dead node's records go at once.
        zone.announce(
            node(3),
            vec![(web.clone(), 0, Ipv4Addr::new(10, 213, 3, 2))],
            later,
        );
        zone.expire(later, |id| {
            if id == node(3) {
                Liveness::Dead
            } else {
                Liveness::Alive
            }
        });
        assert!(zone.lookup("web.my-app.internal.").is_empty());
    }
}
