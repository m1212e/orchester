//! Space isolation on the host (D6.5): the nftables table `inet
//! orchester`, replaced as a whole with every `ApplyFirewall`.

use crate::net::OVERLAY_PREFIX;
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

/// Where `nft` may be: the helper runs no command by a name from `PATH`.
const NFT_PATHS: &[&str] = &["/usr/sbin/nft", "/sbin/nft", "/usr/bin/nft", "/bin/nft"];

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
    let nft = NFT_PATHS
        .iter()
        .find(|path| std::path::Path::new(path).exists())
        .ok_or_else(|| anyhow::anyhow!("nftables' `nft` is not installed"))?;
    tokio::task::spawn_blocking(move || {
        let ruleset = ruleset_dual(&allowed, &allowed_v6);
        nftables::helper::apply_ruleset_with_args(
            &ruleset,
            Some(*nft),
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

    #[test]
    fn refuses_addresses_outside_the_overlay() {
        let ip = Ipv4Addr::new(10, 213, 1, 2);
        validate(&BTreeMap::from([(ip, BTreeSet::from([ip]))])).unwrap();
        let outside = Ipv4Addr::new(192, 168, 1, 2);
        assert!(validate(&BTreeMap::from([(outside, BTreeSet::new())])).is_err());
        assert!(validate(&BTreeMap::from([(ip, BTreeSet::from([outside]))])).is_err());
    }
}
