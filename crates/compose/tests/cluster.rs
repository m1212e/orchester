use compose::evaluate_cluster;
use std::path::PathBuf;
use types::{NodeSelector, PowerMode, PowerPolicy};

fn file(content: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cluster.rhai");
    std::fs::write(&path, content).unwrap();
    (dir, path)
}

#[test]
fn a_cluster_file_defines_power_per_node() {
    let (_dir, path) = file(
        r#"
        let nas = node(#{
            name: "nas",
            power: power(#{ enabled: true, idle_timeout: "10m", mode: PowerMode::Hibernate }),
        });
        node(#{ id: "abcdef12", power: power(#{ enabled: true, idle_timeout: "1h 30m" }) });
        let router = node(#{ name: "router" });
        "#,
    );
    let config = evaluate_cluster(&path).unwrap();
    assert_eq!(config.nodes.len(), 3, "{config:#?}");

    assert_eq!(config.nodes[0].selector, NodeSelector::Name("nas".into()));
    assert_eq!(
        config.nodes[0].power,
        PowerPolicy {
            enabled: true,
            idle_timeout_secs: 600,
            mode: PowerMode::Hibernate,
        }
    );
    assert_eq!(
        config.nodes[1].selector,
        NodeSelector::Id("abcdef12".into())
    );
    assert_eq!(config.nodes[1].power.idle_timeout_secs, 5400);
    assert_eq!(config.nodes[1].power.mode, PowerMode::Suspend);
    assert!(config.nodes[1].power.enabled);
    assert_eq!(
        config.nodes[2].selector,
        NodeSelector::Name("router".into())
    );
    assert!(!config.nodes[2].power.enabled);

    // A section names a node by name or by id, not both or neither.
    for broken in [
        r#"node(#{ name: "a", id: "b" });"#,
        r#"node(#{ power: power(#{ enabled: true }) });"#,
        r#"node(#{ name: "a", power: power(#{ idle_timeout: "soon" }) });"#,
    ] {
        let (_dir, path) = file(broken);
        let errors = evaluate_cluster(&path).unwrap_err();
        assert_eq!(errors[0].line, Some(1), "{broken}: {errors:?}");
    }
}

#[test]
fn wake_hook_is_refused_in_the_cluster_file() {
    let (_dir, path) = file(
        "let nas = node(#{\n    name: \"nas\",\n    power: power(#{ enabled: true, wake_hook: \"curl http://plug/on\" }),\n});\n",
    );
    let errors = evaluate_cluster(&path).unwrap_err();
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].message.contains("wake_hook"),
        "{}",
        errors[0].message
    );
    assert_eq!(errors[0].file, path);
    assert_eq!(errors[0].line, Some(3));

    // Not on the node either.
    let (_dir, path) = file(r#"node(#{ name: "nas", wake_hook: "reboot" });"#);
    let errors = evaluate_cluster(&path).unwrap_err();
    assert!(errors[0].message.contains("wake_hook"), "{errors:?}");
}

#[test]
fn defaults_are_disabled_thirty_minutes_suspend() {
    let (_dir, path) = file(r#"node(#{ name: "a", power: power(#{}) }); node(#{ name: "b" });"#);
    let config = evaluate_cluster(&path).unwrap();
    let defaults = PowerPolicy {
        enabled: false,
        idle_timeout_secs: 1800,
        mode: PowerMode::Suspend,
    };
    assert_eq!(config.nodes[0].power, defaults);
    assert_eq!(config.nodes[1].power, defaults);
    assert_eq!(PowerPolicy::default(), defaults);

    // An empty file has no sections: no node sleeps.
    let (_dir, path) = file("");
    assert!(evaluate_cluster(&path).unwrap().nodes.is_empty());
}
