//! The rules for this node's containers: who may reach them (D6.5,
//! [`super::isolation`]) and what they may reach outside the overlay
//! (`Egress` in the deployment).
//!
//! Domains are enforced by what the node's resolver answers: it answers
//! only the listed names, and the addresses it answered with are what the
//! container may reach.

use super::host::{NetHost, Rules};
use super::isolation;
use super::ports::{self, NodePort, Running};
use crate::cluster_state::ClusterState;
use helper::protocol::{ContainerEgress, Reach};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use types::{ContainerPath, ContainerStatus, Egress, Port, SpacePath};

/// How often the rules are recomputed without a report change.
const RECHECK: Duration = Duration::from_secs(10);

/// How often the rules are applied although they did not change: another
/// program may have flushed them.
const REAPPLY: Duration = Duration::from_secs(60);

/// How long a container may reach an address after the resolver last
/// answered with it.
const LEARNED_FOR: Duration = Duration::from_secs(3600);

/// How many learned addresses one container may have, and all of them
/// together (a request to the helper holds 1 MiB).
const MAX_LEARNED: usize = 1000;
const MAX_LEARNED_TOTAL: usize = 16_000;

/// A container of this node, as the rules see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Local {
    pub(crate) path: ContainerPath,
    pub(crate) egress: Egress,
    pub(crate) ports: Vec<Port>,
}

/// The addresses the resolver answered each container with, and when.
type Learned = BTreeMap<Ipv4Addr, BTreeMap<IpAddr, Instant>>;

#[derive(Debug, Default)]
struct Known {
    /// This node's containers; `None` until the reconciler knows what
    /// runs, so a restarted daemon does not cut off what kept running.
    local: Option<BTreeMap<Ipv4Addr, Local>>,
    learned: Learned,
}

/// Computes and applies the rules, for the reconciler, the resolver and
/// the periodic check.
#[derive(Debug)]
pub(crate) struct Firewall {
    host: Arc<dyn NetHost>,
    registry: crate::node_registry::NodeRegistry,
    state: ClusterState,
    /// This node's overlay address, once it has one.
    tun: watch::Receiver<Option<Ipv4Addr>>,
    v6_prefix: Ipv6Addr,
    known: Mutex<Known>,
    /// What was applied last and when. Held while applying, so an older
    /// set of rules never replaces a newer one.
    applied: tokio::sync::Mutex<Option<(Rules, Instant)>>,
}

impl Firewall {
    pub(crate) fn new(
        host: Arc<dyn NetHost>,
        registry: crate::node_registry::NodeRegistry,
        state: ClusterState,
        tun: watch::Receiver<Option<Ipv4Addr>>,
        v6_prefix: Ipv6Addr,
    ) -> Self {
        Self {
            host,
            registry,
            state,
            tun,
            v6_prefix,
            known: Mutex::default(),
            applied: tokio::sync::Mutex::new(None),
        }
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().expect("firewall lock is not poisoned")
    }

    /// Sets the containers that already run when the daemon starts. No
    /// rules are applied before this.
    pub(crate) fn begin(&self, local: BTreeMap<Ipv4Addr, Local>) {
        self.known().local = Some(local);
    }

    /// Covers a container that is about to start at `address`; fails, and
    /// the container must not start, unless its rules are in place.
    pub(crate) async fn admit(&self, address: Ipv4Addr, container: Local) -> anyhow::Result<()> {
        {
            let mut known = self.known();
            // What the address' last container learned is not its.
            known.learned.remove(&address);
            known
                .local
                .get_or_insert_default()
                .insert(address, container);
        }
        self.refresh(false).await
    }

    /// Forgets the container that was at `address`. The next refresh drops
    /// its rules; until then they concern an address nobody has.
    pub(crate) fn forget(&self, address: Ipv4Addr) {
        let mut known = self.known();
        known.learned.remove(&address);
        if let Some(local) = &mut known.local {
            local.remove(&address);
        }
    }

    /// Why a container cannot have a port of this node that it wants, if
    /// so: another container of this node, or another program, has it.
    pub(crate) async fn port_trouble(
        &self,
        path: &ContainerPath,
        wanted: &[Port],
    ) -> Option<String> {
        let applied = self.applied.lock().await;
        let published: BTreeSet<_> = applied
            .iter()
            .filter_map(|(rules, _)| rules.published.as_ref())
            .flat_map(|published| &published.ports)
            .map(|port| (port.protocol, port.port))
            .collect();
        let known = self.known();
        ports::taken_by(wanted).find_map(|(protocol, port)| {
            let holder = known.local.iter().flatten().find(|(_, local)| {
                local.path != *path && ports::taken_by(&local.ports).any(|p| p == (protocol, port))
            });
            let wire = ports::wire(protocol);
            let who = match holder {
                Some((_, holder)) => holder.path.to_string(),
                None if !published.contains(&(wire, port)) && helper::ports::in_use(wire, port) => {
                    "another program".to_owned()
                }
                None => return None,
            };
            Some(format!(
                "port {port}/{protocol} of this node is taken by {who}"
            ))
        })
    }

    /// What the container at `source` may ask the resolver for; `None`
    /// when it is not this node's.
    pub(crate) fn egress_of(&self, source: Ipv4Addr) -> Option<Egress> {
        Some(self.known().local.as_ref()?.get(&source)?.egress.clone())
    }

    /// Lets the container at `source` reach what the resolver is about to
    /// answer it with, if its egress lists domains.
    pub(crate) async fn learn(&self, source: Ipv4Addr, addresses: &[IpAddr]) -> anyhow::Result<()> {
        if self
            .known()
            .learn(source, addresses, self.v6_prefix, Instant::now())
        {
            self.refresh(false).await?;
        } else {
            // Another answer may just be opening the same address.
            drop(self.applied.lock().await);
        }
        Ok(())
    }

    /// Computes the rules and applies them if they changed, or if `again`
    /// says so.
    pub(crate) async fn refresh(&self, again: bool) -> anyhow::Result<()> {
        let mut applied = self.applied.lock().await;
        let reports = self.registry.container_reports().await?;
        let reported = || reports.values().flat_map(|report| &report.containers);
        let everyone: Vec<(Ipv4Addr, SpacePath)> = reported()
            .filter_map(|c| Some((c.address?, c.container.space.clone())))
            .collect();
        let running: Vec<Running> = reported()
            .filter(|c| c.status == ContainerStatus::Running)
            .filter_map(|c| Some((c.container.clone(), c.address?)))
            .collect();
        let gateway = *self.tun.borrow();
        let snapshot = self.state.snapshot();
        // A program that starts to listen on a published port later does
        // not get it.
        let had: BTreeSet<_> = applied
            .iter()
            .filter_map(|(rules, _)| rules.published.as_ref())
            .flat_map(|published| &published.ports)
            .map(|port| (port.protocol, port.port))
            .collect();
        let free = |(protocol, port): NodePort| {
            let protocol = ports::wire(protocol);
            had.contains(&(protocol, port)) || !helper::ports::in_use(protocol, port)
        };
        let rules = {
            let mut known = self.known();
            known.forget(Instant::now());
            let Some(local) = &known.local else {
                return Ok(());
            };
            let mut rules = rules(local, &known.learned, everyone, self.v6_prefix);
            rules.published = gateway.and_then(|gateway| {
                ports::published(local, &running, &snapshot, gateway, self.v6_prefix, &free)
            });
            rules
        };
        if !again && applied.as_ref().is_some_and(|(last, _)| *last == rules) {
            return Ok(());
        }
        self.host.apply_isolation(rules.clone()).await?;
        tracing::debug!(
            containers = rules.egress.len(),
            "applied the firewall rules"
        );
        *applied = Some((rules, Instant::now()));
        Ok(())
    }

    /// Whether the rules were not applied for a while.
    async fn due(&self) -> bool {
        self.applied
            .lock()
            .await
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() >= REAPPLY)
    }
}

impl crate::dns::server::Outside for Firewall {
    fn allows(&self, source: IpAddr, name: &str) -> bool {
        let IpAddr::V4(source) = source else {
            return false;
        };
        self.egress_of(source)
            .is_some_and(|egress| egress.allows_name(name))
    }

    fn learn<'a>(
        &'a self,
        source: IpAddr,
        addresses: &'a [IpAddr],
    ) -> types::BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move {
            match source {
                IpAddr::V4(source) => Firewall::learn(self, source, addresses).await,
                IpAddr::V6(_) => Ok(()),
            }
        })
    }
}

impl Known {
    /// Notes `addresses` for the container at `source`; returns whether
    /// one is new.
    fn learn(
        &mut self,
        source: Ipv4Addr,
        addresses: &[IpAddr],
        v6_prefix: Ipv6Addr,
        now: Instant,
    ) -> bool {
        let Some(local) = &self.local else {
            return false;
        };
        let lists_domains = |local: &Local| matches!(local.egress, Egress::Domains(_));
        if !local.get(&source).is_some_and(lists_domains) {
            return false;
        }
        let sharing = local.values().filter(|l| lists_domains(l)).count().max(1);
        let limit = (MAX_LEARNED_TOTAL / sharing).min(MAX_LEARNED);
        let learned = self.learned.entry(source).or_default();
        let mut new = false;
        for address in addresses {
            // The overlay has rules of its own.
            let inside = match address {
                IpAddr::V4(v4) => helper::net::in_overlay(*v4),
                IpAddr::V6(v6) => v6.octets()[..6] == v6_prefix.octets()[..6],
            };
            if !inside {
                new |= learned.insert(*address, now).is_none();
            }
        }
        while learned.len() > limit {
            let oldest = learned
                .iter()
                .min_by_key(|(_, at)| **at)
                .map(|(address, _)| *address)
                .expect("more than the limit");
            learned.remove(&oldest);
        }
        new
    }

    /// Drops what the resolver has not answered for an hour.
    fn forget(&mut self, now: Instant) {
        for addresses in self.learned.values_mut() {
            addresses.retain(|_, at| now.saturating_duration_since(*at) < LEARNED_FOR);
        }
    }
}

/// The rules for the containers `local`. `reported` are the addresses in
/// the members' reports, this node's own among them. Pure.
fn rules(
    local: &BTreeMap<Ipv4Addr, Local>,
    learned: &Learned,
    reported: Vec<(Ipv4Addr, SpacePath)>,
    v6_prefix: Ipv6Addr,
) -> Rules {
    let own: Vec<(Ipv4Addr, SpacePath)> = local
        .iter()
        .map(|(address, container)| (*address, container.path.space.clone()))
        .collect();
    // This node knows its own containers better than its last report does.
    let mut all: BTreeMap<Ipv4Addr, SpacePath> = reported.into_iter().collect();
    all.extend(own.iter().cloned());
    let all: Vec<(Ipv4Addr, SpacePath)> = all.into_iter().collect();
    let allowed = isolation::allowed_sources(&own, &all);
    let egress = local
        .iter()
        .map(|(address, container)| {
            let reach = match &container.egress {
                Egress::All => Reach::All,
                Egress::Overlay => Reach::Overlay,
                Egress::None => Reach::None,
                Egress::Domains(_) => Reach::Addresses(
                    learned
                        .get(address)
                        .map(|addresses| addresses.keys().copied().collect::<BTreeSet<_>>())
                        .unwrap_or_default(),
                ),
            };
            let address_v6 = super::v6::mirror(v6_prefix, *address);
            (*address, ContainerEgress { address_v6, reach })
        })
        .collect();
    Rules {
        allowed_v6: isolation::allowed_sources_v6(v6_prefix, &allowed),
        allowed,
        egress,
        published: None,
    }
}

/// Keeps the rules in step with the members' `status/` reports, and
/// applies them again every minute.
pub(crate) async fn keep(node: crate::node::Node) {
    use n0_future::StreamExt;
    let Some(firewall) = node.firewall.clone() else {
        return;
    };
    let mut tun = node.tun.clone();
    if tun.wait_for(Option::is_some).await.is_err() {
        return;
    }
    let events = match node.registry.status_report_events().await {
        Ok(events) => events,
        Err(e) => {
            tracing::error!(error = %e, "cannot watch the container reports");
            return;
        }
    };
    let mut events = std::pin::pin!(events);
    loop {
        let again = firewall.due().await;
        if let Err(e) = firewall.refresh(again).await {
            tracing::warn!(error = %e, "could not apply the firewall rules");
        }
        tokio::select! {
            event = events.next() => if event.is_none() { return },
            () = tokio::time::sleep(RECHECK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PREFIX: Ipv6Addr = Ipv6Addr::new(0xfd12, 0x3456, 0x789a, 0, 0, 0, 0, 0);

    fn ip(node: u8, last: u8) -> Ipv4Addr {
        Ipv4Addr::new(10, 213, node, last)
    }

    fn local(space: &str, egress: Egress) -> Local {
        Local {
            path: ContainerPath::new(space.parse().unwrap(), "web"),
            egress,
            ports: Vec::new(),
        }
    }

    fn known(containers: &[(Ipv4Addr, Local)]) -> Known {
        Known {
            local: Some(containers.iter().cloned().collect()),
            learned: Learned::new(),
        }
    }

    fn domains() -> Egress {
        Egress::Domains(vec!["example.com".into()])
    }

    #[test]
    fn a_container_is_covered_before_its_node_reported_it() {
        let containers = known(&[
            (ip(1, 2), local("my-app", Egress::Overlay)),
            (ip(1, 3), local("other", Egress::None)),
        ]);
        let reported = vec![(ip(2, 2), "my-app/api".parse().unwrap())];

        let rules = rules(
            &containers.local.unwrap(),
            &containers.learned,
            reported,
            PREFIX,
        );

        assert_eq!(
            rules.allowed[&ip(1, 2)],
            BTreeSet::from([ip(1, 2), ip(2, 2)])
        );
        assert_eq!(rules.allowed[&ip(1, 3)], BTreeSet::from([ip(1, 3)]));
        assert_eq!(rules.egress[&ip(1, 2)].reach, Reach::Overlay);
        assert_eq!(rules.egress[&ip(1, 3)].reach, Reach::None);
        assert_eq!(rules.allowed_v6.len(), 2);
    }

    #[test]
    fn only_a_container_with_domains_learns_addresses() {
        let now = Instant::now();
        let web: IpAddr = "93.184.216.34".parse().unwrap();
        let inside = IpAddr::V4(ip(2, 2));
        let mut known = known(&[
            (ip(1, 2), local("my-app", domains())),
            (ip(1, 3), local("my-app", Egress::Overlay)),
        ]);

        assert!(known.learn(ip(1, 2), &[web, inside], PREFIX, now));
        assert!(!known.learn(ip(1, 2), &[web], PREFIX, now), "known already");
        assert!(!known.learn(ip(1, 3), &[web], PREFIX, now));
        assert!(!known.learn(ip(3, 3), &[web], PREFIX, now));

        let rules = rules(
            known.local.as_ref().unwrap(),
            &known.learned,
            Vec::new(),
            PREFIX,
        );
        assert_eq!(
            rules.egress[&ip(1, 2)].reach,
            Reach::Addresses(BTreeSet::from([web])),
            "an answer never opens the overlay"
        );
        assert_eq!(rules.egress[&ip(1, 3)].reach, Reach::Overlay);

        known.forget(now + LEARNED_FOR);
        assert!(known.learned[&ip(1, 2)].is_empty());
    }

    #[test]
    fn the_oldest_learned_addresses_make_room() {
        let start = Instant::now();
        let mut known = known(&[(ip(1, 2), local("my-app", domains()))]);
        let address = |n: u32| IpAddr::V4(Ipv4Addr::from(0x0100_0000 + n));
        for n in 0..=MAX_LEARNED as u32 {
            let at = start + Duration::from_millis(n.into());
            known.learn(ip(1, 2), &[address(n)], PREFIX, at);
        }
        let learned = &known.learned[&ip(1, 2)];
        assert_eq!(learned.len(), MAX_LEARNED);
        assert!(!learned.contains_key(&address(0)));
        assert!(learned.contains_key(&address(MAX_LEARNED as u32)));
    }
}
