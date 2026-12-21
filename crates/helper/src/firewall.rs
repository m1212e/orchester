//! Space isolation on the host (D6.5): the nftables table `inet
//! orchester`, replaced as a whole with every `ApplyFirewall`.

use crate::net::OVERLAY_PREFIX;
use nftables::schema::Nftables;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

/// The table's name.
pub const TABLE: &str = "orchester";

/// The name of the set of addresses that may reach `dst`.
fn set_name(dst: Ipv4Addr) -> String {
    format!("allowed_{}", dst.to_string().replace('.', "_"))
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
    let table = json!({"family": "inet", "name": TABLE});
    let chain = |name: &str, hook: &str, prio: i32| {
        json!({"add": {"chain": {
            "family": "inet", "table": TABLE, "name": name,
            "type": "filter", "hook": hook, "prio": prio, "policy": "accept"
        }}})
    };
    let rule = |chain: &str, expr: Value| json!({"add": {"rule": {"family": "inet", "table": TABLE, "chain": chain, "expr": expr}}});
    let ip = |field: &str| json!({"payload": {"protocol": "ip", "field": field}});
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
    for (dst, sources) in allowed {
        let name = set_name(*dst);
        let mut set = json!({"family": "inet", "table": TABLE, "name": name, "type": "ipv4_addr"});
        if !sources.is_empty() {
            set["elem"] = sources.iter().map(|s| json!(s.to_string())).collect();
        }
        objects.push(json!({"add": {"set": set}}));
        objects.push(rule(
            "forward",
            json!([
                is(ip("saddr"), json!(format!("@{name}"))),
                is(ip("daddr"), json!(dst.to_string())),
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
    serde_json::from_value(json!({"nftables": objects}))
        .expect("the ruleset matches nftables' schema")
}

/// Where `nft` may be: the helper runs no command by a name from `PATH`.
const NFT_PATHS: &[&str] = &["/usr/sbin/nft", "/sbin/nft", "/usr/bin/nft", "/bin/nft"];

/// Replaces the table with the rules for `allowed`, atomically.
pub async fn apply(allowed: BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>>) -> anyhow::Result<()> {
    validate(&allowed)?;
    let nft = NFT_PATHS
        .iter()
        .find(|path| std::path::Path::new(path).exists())
        .ok_or_else(|| anyhow::anyhow!("nftables' `nft` is not installed"))?;
    tokio::task::spawn_blocking(move || {
        let ruleset = ruleset(&allowed);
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
    fn refuses_addresses_outside_the_overlay() {
        let ip = Ipv4Addr::new(10, 213, 1, 2);
        validate(&BTreeMap::from([(ip, BTreeSet::from([ip]))])).unwrap();
        let outside = Ipv4Addr::new(192, 168, 1, 2);
        assert!(validate(&BTreeMap::from([(outside, BTreeSet::new())])).is_err());
        assert!(validate(&BTreeMap::from([(ip, BTreeSet::from([outside]))])).is_err());
    }
}
