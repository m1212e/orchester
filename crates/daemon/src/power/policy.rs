//! When an idle node suspends (§19, D14.4): a pure decision over what this
//! node knows about itself and the members that share a subnet with it.

use iroh::PublicKey;
use std::net::Ipv4Addr;
use std::time::Duration;
use types::{AwakeWhen, Liveness, PowerPolicy, PowerState};

/// A member that shares a subnet with this node: its id, subnets, power
/// state and liveness.
pub(crate) type IslandMember = (PublicKey, Vec<(Ipv4Addr, u8)>, PowerState, Liveness);

/// What [`decide`] looks at.
#[derive(Debug, Clone)]
pub(crate) struct PolicyInput {
    pub(crate) policy: PowerPolicy,
    /// How long nothing has held the node; `None` while something does.
    pub(crate) idle_since: Option<Duration>,
    /// Image pulls, volume replication, an upgrade.
    pub(crate) own_work: bool,
    /// Other programs' logind inhibitor locks, logged-in sessions.
    pub(crate) inhibitors_or_sessions: bool,
    /// A replica holds the node (see [`holds`]).
    pub(crate) holding_containers: bool,
    /// The members that share at least one subnet with this node, with
    /// their subnets, power state and liveness.
    pub(crate) island: Vec<IslandMember>,
    pub(crate) own_subnets: Vec<(Ipv4Addr, u8)>,
    pub(crate) own: PublicKey,
    pub(crate) has_wake_hook: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    StayAwake(String),
    Suspend,
}

/// The rendezvous key of a subnet: its network address, then its prefix
/// length.
pub(crate) fn subnet_key((address, prefix_len): (Ipv4Addr, u8)) -> [u8; 5] {
    let [a, b, c, d] = address.octets();
    [a, b, c, d, prefix_len]
}

/// The keeper of `subnet`: the awake member on it with the highest
/// rendezvous hash; `own` counts as awake.
pub(crate) fn keeper_of(subnet: (Ipv4Addr, u8), input: &PolicyInput) -> Option<PublicKey> {
    let mut awake: Vec<PublicKey> = input
        .island
        .iter()
        .filter(|(_, subnets, state, _)| *state == PowerState::Awake && subnets.contains(&subnet))
        .map(|(id, ..)| *id)
        .collect();
    if input.own_subnets.contains(&subnet) {
        awake.push(input.own);
    }
    crate::scheduler::owner::rendezvous_order(&subnet_key(subnet), &awake)
        .first()
        .copied()
}

/// Whether this node may suspend now (§19): never with power off, while
/// anything holds it, as the keeper of one of its subnets, while a keeper
/// of its subnets is not alive, or alone in its island without a wake
/// hook; otherwise once it has been idle for `idle_timeout`.
pub(crate) fn decide(input: &PolicyInput) -> Decision {
    let stay = |reason: &str| Decision::StayAwake(reason.to_owned());
    if !input.policy.enabled {
        return stay("power management is off for this node");
    }
    if input.own_work {
        return stay("the node has work of its own");
    }
    if input.inhibitors_or_sessions {
        return stay("another program holds an inhibitor lock or a user is logged in");
    }
    if input.holding_containers {
        return stay("a container holds the node");
    }
    let shared = |subnet: &(Ipv4Addr, u8)| {
        input
            .island
            .iter()
            .any(|(id, subnets, ..)| *id != input.own && subnets.contains(subnet))
    };
    if !input.own_subnets.iter().any(shared) && !input.has_wake_hook {
        return stay("no other member shares a subnet with it, and it has no wake hook");
    }
    for subnet in &input.own_subnets {
        // With a wake hook, a subnet nobody else is on needs no keeper.
        if input.has_wake_hook && !shared(subnet) {
            continue;
        }
        match keeper_of(*subnet, input) {
            Some(keeper) if keeper == input.own => {
                return Decision::StayAwake(format!(
                    "it keeps {}/{} awake for the others",
                    subnet.0, subnet.1
                ));
            }
            Some(keeper) => {
                let alive = input
                    .island
                    .iter()
                    .any(|(id, _, _, liveness)| *id == keeper && *liveness == Liveness::Alive);
                if !alive {
                    return Decision::StayAwake(format!(
                        "the keeper of {}/{} is not reachable",
                        subnet.0, subnet.1
                    ));
                }
            }
            None => return stay("its subnet has no keeper"),
        }
    }
    let timeout = Duration::from_secs(input.policy.idle_timeout_secs);
    match input.idle_since {
        Some(idle) if idle >= timeout => Decision::Suspend,
        _ => stay("it has not been idle for its idle timeout yet"),
    }
}

/// A replica this node runs, as far as power cares.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ReplicaPower {
    pub(crate) power: Option<AwakeWhen>,
    pub(crate) running: bool,
    /// What its busy check said; `None` when there is no check or it could
    /// not run.
    pub(crate) busy: Option<bool>,
}

/// Whether the replicas hold the node: any running replica without
/// `power` or with `AwakeWhen::Running`; one with `AwakeWhen::Busy` only
/// while busy, and while that cannot be told.
pub(crate) fn holds(replicas: &[ReplicaPower]) -> bool {
    replicas.iter().any(|replica| {
        replica.running
            && match replica.power {
                None | Some(AwakeWhen::Running) => true,
                Some(AwakeWhen::Busy { .. }) => replica.busy != Some(false),
            }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    const LAN: (Ipv4Addr, u8) = (Ipv4Addr::new(192, 168, 1, 0), 24);

    fn id() -> PublicKey {
        SecretKey::generate().public()
    }

    fn enabled() -> PowerPolicy {
        PowerPolicy {
            enabled: true,
            idle_timeout_secs: 60,
            ..PowerPolicy::default()
        }
    }

    /// An idle node on `LAN` with `others` on it too.
    fn input(own: PublicKey, others: &[(PublicKey, PowerState, Liveness)]) -> PolicyInput {
        PolicyInput {
            policy: enabled(),
            idle_since: Some(Duration::from_secs(61)),
            own_work: false,
            inhibitors_or_sessions: false,
            holding_containers: false,
            island: others
                .iter()
                .map(|(id, state, liveness)| (*id, vec![LAN], *state, *liveness))
                .collect(),
            own_subnets: vec![LAN],
            own,
            has_wake_hook: false,
        }
    }

    /// Two awake, alive nodes on `LAN`: (keeper, the other).
    fn pair() -> (PublicKey, PublicKey) {
        let (a, b) = (id(), id());
        let order = crate::scheduler::owner::rendezvous_order(&subnet_key(LAN), &[a, b]);
        (order[0], order[1])
    }

    #[test]
    fn the_keeper_never_suspends() {
        let (keeper, other) = pair();
        let alive = |id| (id, PowerState::Awake, Liveness::Alive);

        let decision = decide(&input(keeper, &[alive(other)]));
        assert!(matches!(decision, Decision::StayAwake(_)), "{decision:?}");
        let mut forever = input(keeper, &[alive(other)]);
        forever.idle_since = Some(Duration::from_secs(365 * 24 * 3600));
        assert!(matches!(decide(&forever), Decision::StayAwake(_)));

        assert_eq!(decide(&input(other, &[alive(keeper)])), Decision::Suspend);

        // A keeper that sleeps is none: the next awake node in hash order
        // keeps the subnet.
        let third = id();
        let order =
            crate::scheduler::owner::rendezvous_order(&subnet_key(LAN), &[keeper, other, third]);
        let asleep_first = (order[0], PowerState::Asleep, Liveness::Alive);
        let decision = decide(&input(order[1], &[asleep_first, alive(order[2])]));
        assert!(matches!(decision, Decision::StayAwake(_)), "{decision:?}");
        let decision = decide(&input(order[2], &[asleep_first, alive(order[1])]));
        assert_eq!(decision, Decision::Suspend);
    }

    #[test]
    fn a_node_alone_in_its_island_needs_a_wake_hook() {
        let own = id();
        let alone = input(own, &[]);
        assert!(matches!(decide(&alone), Decision::StayAwake(_)));
        // A member on another subnet does not count.
        let mut elsewhere = input(own, &[]);
        elsewhere.island = vec![(
            id(),
            vec![(Ipv4Addr::new(10, 0, 0, 0), 24)],
            PowerState::Awake,
            Liveness::Alive,
        )];
        assert!(matches!(decide(&elsewhere), Decision::StayAwake(_)));

        let mut hooked = input(own, &[]);
        hooked.has_wake_hook = true;
        assert_eq!(decide(&hooked), Decision::Suspend);
    }

    #[test]
    fn a_running_container_holds_the_node_by_default() {
        let replica = |power, running| ReplicaPower {
            power,
            running,
            busy: None,
        };
        assert!(holds(&[replica(None, true)]));
        assert!(holds(&[replica(Some(AwakeWhen::Running), true)]));
        assert!(!holds(&[replica(None, false)]));
        assert!(!holds(&[]));

        let (keeper, other) = pair();
        let mut held = input(other, &[(keeper, PowerState::Awake, Liveness::Alive)]);
        held.holding_containers = holds(&[replica(None, true)]);
        assert!(matches!(decide(&held), Decision::StayAwake(_)));
        // Disabled power, own work and inhibitors hold it as well.
        for change in [
            |i: &mut PolicyInput| i.policy.enabled = false,
            |i: &mut PolicyInput| i.own_work = true,
            |i: &mut PolicyInput| i.inhibitors_or_sessions = true,
            |i: &mut PolicyInput| i.idle_since = Some(Duration::from_secs(59)),
            |i: &mut PolicyInput| i.idle_since = None,
        ] {
            let mut held = input(other, &[(keeper, PowerState::Awake, Liveness::Alive)]);
            change(&mut held);
            assert!(matches!(decide(&held), Decision::StayAwake(_)));
        }
    }

    #[test]
    fn a_busy_only_container_lets_an_idle_node_sleep() {
        let busy_only = |busy| ReplicaPower {
            power: Some(AwakeWhen::Busy {
                busy_check: Some(vec!["pgrep".into(), "rsync".into()]),
            }),
            running: true,
            busy,
        };
        assert!(!holds(&[busy_only(Some(false))]));
        assert!(holds(&[busy_only(Some(true))]));
        // A check that could not run holds it.
        assert!(holds(&[busy_only(None)]));

        let (keeper, other) = pair();
        let mut idle = input(other, &[(keeper, PowerState::Awake, Liveness::Alive)]);
        idle.holding_containers = holds(&[busy_only(Some(false))]);
        assert_eq!(decide(&idle), Decision::Suspend);
    }

    #[test]
    fn nobody_sleeps_while_the_keeper_is_unreachable() {
        let (keeper, other) = pair();
        for liveness in [Liveness::Suspect, Liveness::Dead] {
            let decision = decide(&input(other, &[(keeper, PowerState::Awake, liveness)]));
            assert!(matches!(decision, Decision::StayAwake(_)), "{decision:?}");
        }
        assert_eq!(
            decide(&input(
                other,
                &[(keeper, PowerState::Awake, Liveness::Alive)]
            )),
            Decision::Suspend
        );
    }
}
