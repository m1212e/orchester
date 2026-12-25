//! Space isolation on the host (D6.5): the nftables table `inet
//! orchester`, replaced as a whole with every `ApplyFirewall`.

use crate::net::{OVERLAY_PREFIX, TUN};
use crate::protocol::{ContainerEgress, PublishedPorts, Reach};
use crate::wireguard::WG;
use nftables::schema::Nftables;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The table's name.
pub const TABLE: &str = "orchester";

/// The name of the set of addresses that may reach `dst`.
fn set_name(dst: IpAddr) -> String {
    match dst {
        IpAddr::V4(dst) => format!("allowed_{}", dst.to_string().replace('.', "_")),
        // An IPv6 address in full, so names never collide.
        IpAddr::V6(dst) => format!(
            "allowed6_{}",
            dst.segments().map(|s| format!("{s:04x}")).join("_")
        ),
    }
}

/// The IPv6 counterparts of the overlay's addresses lie in the ULA range.
const ULA: (Ipv6Addr, u8) = (Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 0), 8);

/// Refuses IPv6 addresses outside the ULA range the overlay's lie in.
pub fn validate_v6(allowed: &BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>) -> anyhow::Result<()> {
    for (dst, sources) in allowed {
        for address in std::iter::once(dst).chain(sources) {
            anyhow::ensure!(
                address.octets()[0] == 0xfd,
                "The firewall address {address} is outside the overlay's IPv6 range {}/{}",
                ULA.0,
                ULA.1
            );
        }
    }
    Ok(())
}

/// Refuses addresses outside the overlay.
pub fn validate(allowed: &BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>) -> anyhow::Result<()> {
    for (dst, sources) in allowed {
        for address in std::iter::once(dst).chain(sources) {
            anyhow::ensure!(
                crate::net::in_overlay(*address),
                "The firewall address {address} is outside the overlay {}/{}",
                OVERLAY_PREFIX.0,
                OVERLAY_PREFIX.1
            );
        }
    }
    Ok(())
}

/// The table: in `forward`, established and related traffic passes, each
/// local container accepts its allowed sources, and anything else to a
/// local container is dropped; in `prerouting` (priority raw), a packet a
/// container sends with a source address that is not its own is dropped.
pub fn ruleset(allowed: &BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>) -> Nftables<'static> {
    ruleset_dual(allowed, &BTreeMap::new())
}

/// [`ruleset`] for both families (D6.9): the IPv6 counterparts get their
/// own sets and accept rules, and anything else to a local container's
/// IPv6 address is dropped too.
pub fn ruleset_dual(
    allowed: &BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
    allowed_v6: &BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
) -> Nftables<'static> {
    let table = json!({"family": "inet", "name": TABLE});
    let chain = |name: &str, hook: &str, prio: i32| {
        json!({"add": {"chain": {
            "family": "inet", "table": TABLE, "name": name,
            "type": "filter", "hook": hook, "prio": prio, "policy": "accept"
        }}})
    };
    let rule = |chain: &str, expr: Value| json!({"add": {"rule": {"family": "inet", "table": TABLE, "chain": chain, "expr": expr}}});
    let ip = |field: &str| json!({"payload": {"protocol": "ip", "field": field}});
    let ip6 = |field: &str| json!({"payload": {"protocol": "ip6", "field": field}});
    let is =
        |left: Value, right: Value| json!({"match": {"op": "==", "left": left, "right": right}});
    let ifname = |key: &str| json!({"meta": {"key": key}});

    // Adding the table first makes deleting it work when it is missing;
    // nft applies the whole document as one transaction.
    let mut objects = vec![
        json!({"add": {"table": table}}),
        json!({"delete": {"table": table}}),
        json!({"add": {"table": table}}),
        chain("prerouting", "prerouting", -300),
        // The host end of a veth routes only its container's /32, so a
        // spoofed source has no route back through it.
        rule(
            "prerouting",
            json!([
                is(ifname("iifname"), json!("oc*")),
                is(json!({"fib": {"result": "oif", "flags": ["saddr", "iif"]}}), json!(false)),
                {"drop": null}
            ]),
        ),
        chain("forward", "forward", 0),
        rule(
            "forward",
            json!([
                {"match": {"op": "in", "left": {"ct": {"key": "state"}}, "right": ["established", "related"]}},
                {"accept": null}
            ]),
        ),
    ];
    let v4 = allowed.iter().map(|(dst, sources)| {
        let sources: Vec<IpAddr> = sources.iter().copied().map(IpAddr::V4).collect();
        (IpAddr::V4(*dst), sources)
    });
    let v6 = allowed_v6.iter().map(|(dst, sources)| {
        let sources: Vec<IpAddr> = sources.iter().copied().map(IpAddr::V6).collect();
        (IpAddr::V6(*dst), sources)
    });
    for (dst, sources) in v4.chain(v6) {
        let name = set_name(dst);
        let (kind, field): (&str, &dyn Fn(&str) -> Value) = match dst {
            IpAddr::V4(_) => ("ipv4_addr", &ip),
            IpAddr::V6(_) => ("ipv6_addr", &ip6),
        };
        let mut set = json!({"family": "inet", "table": TABLE, "name": name, "type": kind});
        if !sources.is_empty() {
            set["elem"] = sources.iter().map(|s| json!(s.to_string())).collect();
        }
        objects.push(json!({"add": {"set": set}}));
        objects.push(rule(
            "forward",
            json!([
                is(field("saddr"), json!(format!("@{name}"))),
                is(field("daddr"), json!(dst.to_string())),
                {"accept": null}
            ]),
        ));
    }
    // Anything else to a local container goes nowhere; traffic to other
    // nodes' containers is checked by those nodes.
    objects.push(rule(
        "forward",
        json!([
            is(
                ip("daddr"),
                json!({"prefix": {"addr": OVERLAY_PREFIX.0.to_string(), "len": OVERLAY_PREFIX.1}})
            ),
            is(ifname("oifname"), json!("oc*")),
            {"drop": null}
        ]),
    ));
    objects.push(rule(
        "forward",
        json!([
            is(
                ip6("daddr"),
                json!({"prefix": {"addr": ULA.0.to_string(), "len": ULA.1}})
            ),
            is(ifname("oifname"), json!("oc*")),
            {"drop": null}
        ]),
    ));
    serde_json::from_value(json!({"nftables": objects}))
        .expect("the ruleset matches nftables' schema")
}

/// The /48 the IPv6 counterparts of a cluster's overlay addresses lie in.
pub(crate) fn overlay_v6(address: Ipv6Addr) -> Value {
    let s = address.segments();
    let network = Ipv6Addr::new(s[0], s[1], s[2], 0, 0, 0, 0, 0);
    json!({"prefix": {"addr": network.to_string(), "len": 48}})
}

/// The name of the set of addresses outside the overlay `src` may reach.
fn egress_set_name(src: IpAddr) -> String {
    set_name(src).replacen("allowed", "egress", 1)
}

/// [`ruleset_dual`] plus what each local container may reach outside the
/// overlay: rules in `forward` for what it sends through the host, in
/// `input` for what it sends to the host itself (a restricted container
/// gets no more than the resolver), and in `postrouting` the source
/// address translation that lets answers from outside find their way back.
/// The egress rules only drop, before the rules for the target, so an
/// allowed address never opens a container of another space. `published`
/// adds the ports of the node that lead to containers.
pub fn ruleset_isolation(
    allowed: &BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
    allowed_v6: &BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
    egress: &BTreeMap<Ipv4Addr, ContainerEgress>,
    published: Option<&PublishedPorts>,
) -> Nftables<'static> {
    let base = serde_json::to_value(ruleset_dual(allowed, allowed_v6))
        .expect("a ruleset always serializes");
    let mut objects = base["nftables"]
        .as_array()
        .expect("a ruleset is a list")
        .clone();
    let rule = |chain: &str, expr: Vec<Value>| json!({"add": {"rule": {"family": "inet", "table": TABLE, "chain": chain, "expr": expr}}});
    let test = |op: &str, left: Value, right: Value| json!({"match": {"op": op, "left": left, "right": right}});
    let ip = |of: IpAddr, field: &str| {
        let protocol = if of.is_ipv4() { "ip" } else { "ip6" };
        json!({"payload": {"protocol": protocol, "field": field}})
    };
    let from_container = || test("==", json!({"meta": {"key": "iifname"}}), json!("oc*"));
    let established = || json!({"match": {"op": "in", "left": {"ct": {"key": "state"}}, "right": ["established", "related"]}});
    let drop = || json!({"drop": null});
    let accept = || json!({"accept": null});
    let any_v4 = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let any_v6 = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    let overlay_v4 =
        json!({"prefix": {"addr": OVERLAY_PREFIX.0.to_string(), "len": OVERLAY_PREFIX.1}});
    let set = |name: &str, kind: &str, elements: Vec<String>| {
        let mut set = json!({"family": "inet", "table": TABLE, "name": name, "type": kind});
        if !elements.is_empty() {
            set["elem"] = json!(elements);
        }
        json!({"add": {"set": set}})
    };

    let mut sets = vec![
        set(
            "containers",
            "ipv4_addr",
            egress.keys().map(Ipv4Addr::to_string).collect(),
        ),
        set(
            "containers6",
            "ipv6_addr",
            egress.values().map(|e| e.address_v6.to_string()).collect(),
        ),
    ];
    // A container nobody described reaches nothing.
    let unknown = |chain: &str| {
        [
            rule(
                chain,
                vec![
                    from_container(),
                    test("!=", ip(any_v4, "saddr"), json!("@containers")),
                    drop(),
                ],
            ),
            rule(
                chain,
                vec![
                    from_container(),
                    test("!=", ip(any_v6, "saddr"), json!("@containers6")),
                    drop(),
                ],
            ),
        ]
    };
    let mut forward = Vec::from(unknown("forward"));
    let mut input = vec![
        json!({"add": {"chain": {
            "family": "inet", "table": TABLE, "name": "input",
            "type": "filter", "hook": "input", "prio": 0, "policy": "accept"
        }}}),
        rule("input", vec![established(), accept()]),
        // Without these no container finds its IPv6 gateway.
        rule(
            "input",
            vec![
                from_container(),
                test(
                    "==",
                    json!({"payload": {"protocol": "icmpv6", "field": "type"}}),
                    json!({"set": ["nd-neighbor-solicit", "nd-neighbor-advert"]}),
                ),
                accept(),
            ],
        ),
    ];
    input.extend(unknown("input"));

    for (address, container) in egress {
        if container.reach == Reach::All {
            continue;
        }
        for source in [IpAddr::V4(*address), IpAddr::V6(container.address_v6)] {
            let overlay = match source {
                IpAddr::V4(_) => overlay_v4.clone(),
                IpAddr::V6(v6) => overlay_v6(v6),
            };
            let from = || {
                vec![
                    from_container(),
                    test("==", ip(source, "saddr"), json!(source.to_string())),
                ]
            };
            let mut outside = from();
            if container.reach != Reach::None {
                outside.push(test("!=", ip(source, "daddr"), overlay.clone()));
            }
            if let Reach::Addresses(addresses) = &container.reach {
                let name = egress_set_name(source);
                let kind = if source.is_ipv4() {
                    "ipv4_addr"
                } else {
                    "ipv6_addr"
                };
                sets.push(set(
                    &name,
                    kind,
                    addresses
                        .iter()
                        .filter(|to| to.is_ipv4() == source.is_ipv4())
                        .map(IpAddr::to_string)
                        .collect(),
                ));
                outside.push(test("!=", ip(source, "daddr"), json!(format!("@{name}"))));
            }
            outside.push(drop());
            forward.push(rule("forward", outside));

            if container.reach != Reach::None {
                // The nodes' own addresses end in 1. What listens there is
                // the host's, not another container's.
                let (host_bits, node) = match source {
                    IpAddr::V4(_) => ("0.0.0.255", "0.0.0.1"),
                    IpAddr::V6(_) => ("::ffff:ffff:ffff:ffff", "::1"),
                };
                let mut other_nodes = from();
                other_nodes.push(test("==", ip(source, "daddr"), overlay.clone()));
                other_nodes.push(test(
                    "==",
                    json!({"&": [ip(source, "daddr"), host_bits]}),
                    json!(node),
                ));
                other_nodes.push(drop());
                forward.push(rule("forward", other_nodes));

                for protocol in ["udp", "tcp"] {
                    let mut dns = from();
                    dns.push(test("==", ip(source, "daddr"), overlay.clone()));
                    dns.push(test(
                        "==",
                        json!({"payload": {"protocol": protocol, "field": "dport"}}),
                        json!(53),
                    ));
                    dns.push(accept());
                    input.push(rule("input", dns));
                }
            }
            let mut rest = from();
            rest.push(drop());
            input.push(rule("input", rest));
        }
    }

    // The egress rules come right after the one for established traffic,
    // which is the first of `forward`.
    let first = objects
        .iter()
        .position(|object| object["add"]["rule"]["chain"] == "forward")
        .expect("forward has rules");
    sets.extend(forward);
    sets.extend(
        published
            .map(crate::ports::forward_rules)
            .unwrap_or_default(),
    );
    objects.splice(first + 1..first + 1, sets);
    objects.extend(input);
    // The machine's own loopback address never comes in from outside:
    // `open_localhost` lifts the kernel's check on these interfaces.
    for interface in ["oc*", TUN, WG] {
        objects.push(rule(
            "prerouting",
            vec![
                test("==", json!({"meta": {"key": "iifname"}}), json!(interface)),
                test(
                    "==",
                    ip(any_v4, "daddr"),
                    json!({"prefix": {"addr": "127.0.0.0", "len": 8}}),
                ),
                drop(),
            ],
        ));
    }
    if let Some(published) = published {
        objects.extend(crate::ports::nat_chains(published, egress));
    }

    objects.push(json!({"add": {"chain": {
        "family": "inet", "table": TABLE, "name": "postrouting",
        "type": "nat", "hook": "postrouting", "prio": 100, "policy": "accept"
    }}}));
    let mut overlays = vec![(any_v4, overlay_v4)];
    overlays.extend(
        egress
            .values()
            .next()
            .map(|container| (any_v6, overlay_v6(container.address_v6))),
    );
    for (family, overlay) in overlays {
        let mut out = vec![
            test("==", ip(family, "saddr"), overlay.clone()),
            test("!=", ip(family, "daddr"), overlay),
        ];
        for interface in ["oc*", TUN, WG] {
            out.push(test(
                "!=",
                json!({"meta": {"key": "oifname"}}),
                json!(interface),
            ));
        }
        out.push(json!({"masquerade": null}));
        objects.push(rule("postrouting", out));
    }
    serde_json::from_value(json!({"nftables": objects}))
        .expect("the ruleset matches nftables' schema")
}

/// Refuses containers outside the overlay, or whose IPv6 address is not
/// the counterpart of their IPv4 one.
fn validate_egress(egress: &BTreeMap<Ipv4Addr, ContainerEgress>) -> anyhow::Result<()> {
    for (address, container) in egress {
        anyhow::ensure!(
            crate::net::in_overlay(*address),
            "The container address {address} is outside the overlay {}/{}",
            OVERLAY_PREFIX.0,
            OVERLAY_PREFIX.1
        );
        crate::net::validate_mirror(*address, container.address_v6)?;
    }
    let addresses: Vec<Ipv6Addr> = egress.values().map(|e| e.address_v6).collect();
    crate::net::validate_same_prefix(&addresses)
}

/// Where `iptables` and `ip6tables` may be.
const IPTABLES_DIRS: &[&str] = &["/usr/sbin", "/sbin", "/usr/bin", "/bin"];

/// Lets the containers' packets through a host whose `FORWARD` chain drops
/// by default, as Docker and ufw set it: this table's own rules decide
/// about them. `interfaces` is their name in iptables' notation. Docker keeps `DOCKER-USER` for rules like these.
/// `run` runs `iptables` with the arguments and returns its output, or
/// `None` when it failed.
fn open_forward_chain(interfaces: &str, run: impl Fn(&[&str]) -> Option<String>) {
    let chain = if run(&["-S", "DOCKER-USER"]).is_some() {
        "DOCKER-USER"
    } else if run(&["-S", "FORWARD"])
        .is_some_and(|rules| rules.lines().any(|line| line == "-P FORWARD DROP"))
    {
        "FORWARD"
    } else {
        return;
    };
    for direction in ["-i", "-o"] {
        let rule = [chain, direction, interfaces, "-j", "ACCEPT"];
        let there = run(&[&["-C"], &rule[..]].concat()).is_some();
        if !there && run(&[&["-I"], &rule[..]].concat()).is_none() {
            tracing::warn!(
                chain,
                "could not let the containers' packets through iptables"
            );
        }
    }
}

/// [`open_forward_chain`] with the host's `iptables` and `ip6tables`,
/// where it has them; with `publishes` also what a published port passes on
/// to other nodes.
fn open_host_forward_chains(publishes: bool) {
    for name in ["iptables", "ip6tables"] {
        let Some(binary) = IPTABLES_DIRS
            .iter()
            .map(|dir| std::path::Path::new(dir).join(name))
            .find(|path| path.exists())
        else {
            continue;
        };
        let run = |args: &[&str]| {
            let output = std::process::Command::new(&binary)
                .arg("-w")
                .args(args)
                .stdin(std::process::Stdio::null())
                .output()
                .ok()?;
            output
                .status
                .success()
                .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
        };
        open_forward_chain("oc+", run);
        if publishes {
            open_forward_chain("orch+", run);
        }
    }
}

/// Replaces the table with the rules for `allowed`, atomically.
pub async fn apply(allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>) -> anyhow::Result<()> {
    apply_dual(allowed, BTreeMap::new()).await
}

/// [`apply`] for both families (D6.9).
pub async fn apply_dual(
    allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
    allowed_v6: BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
) -> anyhow::Result<()> {
    validate(&allowed)?;
    validate_v6(&allowed_v6)?;
    replace_table(move || ruleset_dual(&allowed, &allowed_v6)).await
}

/// Replaces the table with [`ruleset_isolation`], atomically, and makes
/// sure the host's own firewall lets the containers' packets through.
pub async fn apply_isolation(
    allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>,
    allowed_v6: BTreeMap<Ipv6Addr, BTreeSet<Ipv6Addr>>,
    egress: BTreeMap<Ipv4Addr, ContainerEgress>,
    published: Option<PublishedPorts>,
) -> anyhow::Result<()> {
    validate(&allowed)?;
    validate_v6(&allowed_v6)?;
    validate_egress(&egress)?;
    if let Some(published) = &published {
        crate::ports::validate(published)?;
    }
    let publishes = published.is_some();
    replace_table(move || ruleset_isolation(&allowed, &allowed_v6, &egress, published.as_ref()))
        .await?;
    if publishes {
        crate::ports::open_localhost()?;
    }
    tokio::task::spawn_blocking(move || open_host_forward_chains(publishes)).await?;
    Ok(())
}

/// Applies a ruleset that replaces the table.
async fn replace_table(
    ruleset: impl FnOnce() -> Nftables<'static> + Send + 'static,
) -> anyhow::Result<()> {
    let nft = crate::programs::nft()?;
    tokio::task::spawn_blocking(move || {
        nftables::helper::apply_ruleset_with_args(
            &ruleset(),
            Some(&nft),
            nftables::helper::DEFAULT_ARGS,
        )
        .map_err(|e| anyhow::anyhow!("Could not apply the firewall: {e}"))
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rules of `chain`, each as its JSON statements.
    fn rules(ruleset: &Value, chain: &str) -> Vec<Value> {
        ruleset["nftables"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|object| object.get("add")?.get("rule"))
            .filter(|rule| rule["chain"] == chain)
            .map(|rule| rule["expr"].clone())
            .collect()
    }

    #[test]
    fn the_ruleset_drops_spoofed_container_sources() {
        let ip = |d: u8| Ipv4Addr::new(10, 213, 1, d);
        let allowed = BTreeMap::from([
            (ip(2), BTreeSet::from([ip(2), ip(3)])),
            (
                ip(3),
                BTreeSet::from([ip(2), ip(3), Ipv4Addr::new(10, 213, 2, 2)]),
            ),
        ]);
        let ruleset = serde_json::to_value(ruleset(&allowed)).unwrap();

        let mut prerouting = rules(&ruleset, "prerouting");
        assert_eq!(prerouting.len(), 1, "{prerouting:#?}");
        // fib's flags are bits, kept in a set: their order means nothing.
        let flags = &mut prerouting[0][1]["match"]["left"]["fib"]["flags"];
        let mut sorted: Vec<Value> = flags.as_array().expect("fib flags").clone();
        sorted.sort_by_key(|flag| flag.as_str().map(str::to_owned));
        *flags = Value::Array(sorted);
        assert_eq!(
            prerouting[0],
            json!([
                {"match": {"op": "==", "left": {"meta": {"key": "iifname"}}, "right": "oc*"}},
                {"match": {"op": "==", "left": {"fib": {"result": "oif", "flags": ["iif", "saddr"]}}, "right": false}},
                {"drop": null}
            ])
        );
        let chain = ruleset["nftables"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|object| object.get("add")?.get("chain"))
            .find(|chain| chain["name"] == "prerouting")
            .expect("a prerouting chain");
        assert_eq!(chain["hook"], "prerouting");
        assert_eq!(chain["prio"], -300, "priority raw");

        let forward = rules(&ruleset, "forward");
        let accepts: Vec<&Value> = forward
            .iter()
            .filter(|rule| {
                rule.as_array().unwrap().iter().any(|statement| {
                    statement["match"]["right"]
                        .as_str()
                        .is_some_and(|right| right.starts_with("@allowed_"))
                })
            })
            .collect();
        assert_eq!(accepts.len(), 2, "one accept rule per local container");
        for (dst, rule) in allowed.keys().zip(&accepts) {
            let statements = rule.as_array().unwrap();
            assert_eq!(statements[1]["match"]["right"], dst.to_string());
            assert_eq!(*statements.last().unwrap(), json!({"accept": null}));
        }
        // The last rule drops anything else to a local container.
        assert_eq!(
            *forward.last().unwrap().as_array().unwrap().last().unwrap(),
            json!({"drop": null})
        );
        // The table is replaced in one transaction.
        let objects = ruleset["nftables"].as_array().unwrap();
        assert_eq!(
            objects[0],
            json!({"add": {"table": {"family": "inet", "name": "orchester"}}})
        );
        assert_eq!(
            objects[1],
            json!({"delete": {"table": {"family": "inet", "name": "orchester"}}})
        );
    }

    #[test]
    fn ipv6_containers_get_their_own_sets_and_rules() {
        let v4 = Ipv4Addr::new(10, 213, 1, 2);
        let v6: Ipv6Addr = "fd12:3456:789a:1::2".parse().unwrap();
        let other: Ipv6Addr = "fd12:3456:789a:2::2".parse().unwrap();
        let ruleset = serde_json::to_value(ruleset_dual(
            &BTreeMap::from([(v4, BTreeSet::from([v4]))]),
            &BTreeMap::from([(v6, BTreeSet::from([v6, other]))]),
        ))
        .unwrap();
        let forward = rules(&ruleset, "forward");
        let accept_v6 = forward
            .iter()
            .find(|rule| rule[1]["match"]["right"] == v6.to_string())
            .expect("an accept rule for the IPv6 address");
        assert_eq!(accept_v6[0]["match"]["left"]["payload"]["protocol"], "ip6");
        assert_eq!(
            accept_v6[0]["match"]["right"],
            "@allowed6_fd12_3456_789a_0001_0000_0000_0000_0002"
        );
        let set = ruleset["nftables"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|object| object.get("add")?.get("set"))
            .find(|set| set["type"] == "ipv6_addr")
            .expect("an IPv6 set");
        assert_eq!(set["elem"].as_array().unwrap().len(), 2);
        // Both families end in a drop to local containers.
        let drops: Vec<&Value> = forward
            .iter()
            .filter(|rule| rule.as_array().unwrap().last() == Some(&json!({"drop": null})))
            .collect();
        assert_eq!(drops.len(), 2);
        assert_eq!(drops[1][0]["match"]["left"]["payload"]["protocol"], "ip6");

        assert!(validate_v6(&BTreeMap::from([(v6, BTreeSet::from([other]))])).is_ok());
        assert!(
            validate_v6(&BTreeMap::from([(
                v6,
                BTreeSet::from(["2001:db8::1".parse().unwrap()])
            )]))
            .is_err()
        );
    }

    fn container(last: u8, reach: Reach) -> (Ipv4Addr, ContainerEgress) {
        let v6 = Ipv6Addr::new(0xfd12, 0x3456, 0x789a, 1, 0, 0, 0, last.into());
        (
            Ipv4Addr::new(10, 213, 1, last),
            ContainerEgress {
                address_v6: v6,
                reach,
            },
        )
    }

    /// The rules of `chain` that test for the source `address`.
    fn rules_from(ruleset: &Value, chain: &str, address: &str) -> Vec<Value> {
        rules(ruleset, chain)
            .into_iter()
            .filter(|rule| {
                rule.as_array().unwrap().iter().any(|statement| {
                    statement["match"]["left"]["payload"]["field"] == "saddr"
                        && statement["match"]["right"] == address
                })
            })
            .collect()
    }

    fn drops(rule: &Value) -> bool {
        rule.as_array().unwrap().last() == Some(&json!({"drop": null}))
    }

    #[test]
    fn each_container_reaches_what_its_egress_says() {
        let web: IpAddr = "93.184.216.34".parse().unwrap();
        let web6: IpAddr = "2606:2800::1".parse().unwrap();
        let egress = BTreeMap::from([
            container(2, Reach::All),
            container(3, Reach::Addresses(BTreeSet::from([web, web6]))),
            container(4, Reach::Overlay),
            container(5, Reach::None),
        ]);
        let ruleset = serde_json::to_value(ruleset_isolation(
            &BTreeMap::new(),
            &BTreeMap::new(),
            &egress,
            None,
        ))
        .unwrap();
        let overlay = json!({"prefix": {"addr": "10.213.0.0", "len": 16}});

        for chain in ["forward", "input"] {
            assert_eq!(
                rules_from(&ruleset, chain, "10.213.1.2"),
                Vec::<Value>::new()
            );
        }

        let domains = rules_from(&ruleset, "forward", "10.213.1.3");
        assert_eq!(domains.len(), 2);
        assert_eq!(domains[0][2]["match"]["op"], "!=");
        assert_eq!(domains[0][2]["match"]["right"], overlay);
        assert_eq!(domains[0][3]["match"]["op"], "!=");
        assert_eq!(domains[0][3]["match"]["right"], "@egress_10_213_1_3");
        assert!(drops(&domains[0]));
        let set = |name: &str| {
            ruleset["nftables"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|object| object.get("add")?.get("set"))
                .find(|set| set["name"] == name)
                .unwrap_or_else(|| panic!("a set {name}"))
                .clone()
        };
        assert_eq!(set("egress_10_213_1_3")["elem"], json!([web.to_string()]));
        assert_eq!(
            set("egress6_fd12_3456_789a_0001_0000_0000_0000_0003")["elem"],
            json!([web6.to_string()])
        );
        assert_eq!(set("containers")["elem"].as_array().unwrap().len(), 4);

        let overlay_only = rules_from(&ruleset, "forward", "10.213.1.4");
        assert_eq!(overlay_only.len(), 2);
        assert_eq!(overlay_only[0].as_array().unwrap().len(), 4);
        assert_eq!(overlay_only[0][2]["match"]["right"], overlay);
        assert!(drops(&overlay_only[0]));
        assert_eq!(
            overlay_only[1][3]["match"]["right"], "0.0.0.1",
            "nor another node's own address"
        );
        assert!(drops(&overlay_only[1]));

        let none = rules_from(&ruleset, "forward", "10.213.1.5");
        assert_eq!(none.len(), 1);
        assert_eq!(none[0].as_array().unwrap().len(), 3, "whatever the target");
        assert!(drops(&none[0]));

        // To the host itself: the resolver, or nothing.
        let resolver = rules_from(&ruleset, "input", "10.213.1.4");
        assert_eq!(resolver.len(), 3, "udp, tcp, and a drop");
        assert_eq!(resolver[0][3]["match"]["right"], 53);
        assert!(drops(&resolver[2]));
        let none = rules_from(&ruleset, "input", "10.213.1.5");
        assert_eq!(none.len(), 1);
        assert!(drops(&none[0]));

        // An unknown container is cut off before anything else is asked.
        let forward = rules(&ruleset, "forward");
        assert_eq!(forward[0][1], json!({"accept": null}), "established");
        assert_eq!(forward[1][1]["match"]["right"], "@containers");
        assert!(drops(&forward[1]) && drops(&forward[2]));
    }

    #[test]
    fn traffic_that_leaves_the_overlay_is_masqueraded() {
        let egress = BTreeMap::from([container(2, Reach::All)]);
        let ruleset = serde_json::to_value(ruleset_isolation(
            &BTreeMap::new(),
            &BTreeMap::new(),
            &egress,
            None,
        ))
        .unwrap();
        let nat = rules(&ruleset, "postrouting");
        assert_eq!(nat.len(), 2, "one per family");
        for rule in &nat {
            let statements = rule.as_array().unwrap();
            assert_eq!(statements[0]["match"]["op"], "==");
            assert_eq!(statements[1]["match"]["op"], "!=");
            let stays: Vec<&Value> = statements[2..5]
                .iter()
                .map(|statement| &statement["match"]["right"])
                .collect();
            assert_eq!(stays, ["oc*", TUN, WG]);
            assert!(statements[5].get("masquerade").is_some());
        }
    }

    #[test]
    fn containers_pass_a_host_firewall_that_drops_forwarded_packets() {
        let run = |answers: &'static [(&'static str, &'static str)]| {
            let asked = std::cell::RefCell::new(Vec::new());
            open_forward_chain("oc+", |args| {
                let line = args.join(" ");
                let answer = answers
                    .iter()
                    .find(|(asked, _)| *asked == line)
                    .map(|(_, output)| (*output).to_owned());
                let inserts = line.starts_with("-I");
                asked.borrow_mut().push(line);
                answer.or(inserts.then(String::new))
            });
            let mut asked = asked.into_inner();
            asked.retain(|line| line.starts_with("-I"));
            asked
        };
        let inserts = |chain: &str| {
            ["-i", "-o"].map(|direction| format!("-I {chain} {direction} oc+ -j ACCEPT"))
        };

        assert_eq!(run(&[("-S FORWARD", "-P FORWARD ACCEPT")]), [""; 0]);
        assert_eq!(
            run(&[("-S FORWARD", "-P FORWARD DROP\n-A FORWARD -j ufw")]),
            inserts("FORWARD")
        );
        assert_eq!(
            run(&[
                ("-S DOCKER-USER", "-N DOCKER-USER"),
                ("-S FORWARD", "-P FORWARD DROP")
            ]),
            inserts("DOCKER-USER")
        );
        // The rules are there already.
        assert_eq!(
            run(&[
                ("-S DOCKER-USER", "-N DOCKER-USER"),
                ("-C DOCKER-USER -i oc+ -j ACCEPT", ""),
                ("-C DOCKER-USER -o oc+ -j ACCEPT", ""),
            ]),
            [""; 0]
        );
    }

    #[test]
    fn refuses_addresses_outside_the_overlay() {
        let ip = Ipv4Addr::new(10, 213, 1, 2);
        validate(&BTreeMap::from([(ip, BTreeSet::from([ip]))])).unwrap();
        let outside = Ipv4Addr::new(192, 168, 1, 2);
        assert!(validate(&BTreeMap::from([(outside, BTreeSet::new())])).is_err());
        assert!(validate(&BTreeMap::from([(ip, BTreeSet::from([outside]))])).is_err());
    }
}
