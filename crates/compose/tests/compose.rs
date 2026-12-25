use compose::evaluate;
use std::path::{Path, PathBuf};
use types::Container;

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/my-app")
}

/// Writes `files` (path, content) into `<tempdir>/<name>/` and returns the
/// tempdir and the root.
fn tree(name: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join(name);
    for (path, content) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    (dir, root)
}

fn container<'a>(containers: &'a [Container], space: &str, name: &str) -> &'a Container {
    containers
        .iter()
        .find(|c| c.space.as_str() == space && c.name == name)
        .unwrap_or_else(|| panic!("no container {space}/{name} in {containers:#?}"))
}

#[test]
fn evaluates_the_fixture() {
    let containers = evaluate(&fixture()).unwrap();

    let mut found: Vec<_> = containers
        .iter()
        .map(|c| format!("{}:{}", c.space, c.name))
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            "my-app/api:api",
            "my-app/workers/heavy:crunch",
            "my-app:db",
            "my-app:web-server",
        ]
    );

    let db = container(&containers, "my-app", "db");
    assert_eq!(db.spec.image, "postgres:16");
    assert_eq!(db.spec.replicas, 3);
    assert_eq!(db.spec.env["POSTGRES_PASSWORD"], "${secret:db_password}");
    assert_eq!(db.spec.volumes[0].replicas, Some(2));
    assert_eq!(db.spec.ports[0].container, 5432);
    assert_eq!(db.spec.resources.as_ref().unwrap().memory_mb, Some(512));
    assert_eq!(db.spec.pin, Some(types::Pin::Auto));

    let web = container(&containers, "my-app", "web-server");
    assert_eq!(web.spec.replicas, 1);
    assert_eq!(web.spec.pin, Some(types::Pin::Node("node-4".to_owned())));
    assert_eq!(web.spec.backend, Some(types::ProxyBackend::Caddy));
    let proxy = web.spec.proxy.as_ref().unwrap();
    assert_eq!(proxy.strategy, types::LoadBalance::LeastConnections);
    assert_eq!(proxy.health_check.as_ref().unwrap().interval_seconds, 10);

    let api = container(&containers, "my-app/api", "api");
    assert_eq!(
        api.spec.env["DATABASE_URL"],
        "postgres://app:${secret:db_password}@db/myapp"
    );
    assert_eq!(
        api.spec.pin,
        Some(types::Pin::NodeId("a3f9c12e".to_owned()))
    );
}

#[test]
fn an_unknown_field_is_reported_with_the_line_of_its_container() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let a = 1;\nlet db = container(#{\n    image: \"x\",\n    imag: \"y\",\n});\n",
        )],
    );

    let errors = evaluate(&root).unwrap_err();

    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].line, Some(2));
    assert!(errors[0].file.ends_with("my-app/compose.rhai"));
    assert!(
        errors[0].message.contains("unknown field `imag`"),
        "{}",
        errors[0]
    );
}

#[test]
fn a_wrong_type_is_reported() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let db = container(#{ image: \"x\", replicas: \"many\" });",
        )],
    );

    let errors = evaluate(&root).unwrap_err();

    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].line, Some(1));
}

#[test]
fn a_wrong_nested_type_is_reported_at_its_constructor() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let db = container(#{\n image: \"x\",\n ports: [port(#{ container: \"http\" })],\n});",
        )],
    );

    let errors = evaluate(&root).unwrap_err();

    assert_eq!(errors[0].line, Some(3));
}

#[test]
fn a_missing_image_is_reported() {
    let (_dir, root) = tree(
        "my-app",
        &[("compose.rhai", "let db = container(#{ replicas: 2 });")],
    );

    let errors = evaluate(&root).unwrap_err();

    assert!(
        errors[0].message.contains("missing field `image`"),
        "{}",
        errors[0]
    );
}

#[test]
fn import_is_not_allowed() {
    let (_dir, root) = tree(
        "my-app",
        &[
            ("compose.rhai", "import \"other\" as other;"),
            ("other.rhai", "let x = 1;"),
        ],
    );

    assert_eq!(evaluate(&root).unwrap_err().len(), 1);
}

#[test]
fn an_endless_loop_is_stopped() {
    let (_dir, root) = tree("my-app", &[("compose.rhai", "loop { }")]);

    let errors = evaluate(&root).unwrap_err();

    assert!(errors[0].message.contains("perations"), "{}", errors[0]);
}

#[test]
fn helper_variables_are_ignored() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let image = \"x\";\nlet count = 3;\nlet api = container(#{ image: image });",
        )],
    );

    let containers = evaluate(&root).unwrap();

    assert_eq!(containers.len(), 1);
    assert_eq!(containers[0].name, "api");
}

#[test]
fn underscores_in_a_variable_name_become_dashes() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let web_server = container(#{ image: \"x\" });",
        )],
    );

    assert_eq!(evaluate(&root).unwrap()[0].name, "web-server");
}

#[test]
fn an_invalid_container_name_is_reported() {
    let (_dir, root) = tree(
        "my-app",
        &[("compose.rhai", "let Web = container(#{ image: \"x\" });")],
    );

    let errors = evaluate(&root).unwrap_err();

    assert_eq!(errors[0].line, None);
    assert!(errors[0].message.contains("`Web`"));
}

#[test]
fn errors_of_all_files_are_reported() {
    let (_dir, root) = tree(
        "my-app",
        &[
            ("compose.rhai", "let a = container(#{ });"),
            ("api/compose.rhai", "let b = container(#{ });"),
        ],
    );

    assert_eq!(evaluate(&root).unwrap_err().len(), 2);
}

#[test]
fn an_invalid_directory_name_is_reported() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "Bad_Dir/compose.rhai",
            "let a = container(#{ image: \"x\" });",
        )],
    );

    let errors = evaluate(&root).unwrap_err();

    assert!(errors[0].file.ends_with("Bad_Dir/compose.rhai"));
    assert!(errors[0].message.contains("Bad_Dir"));
}

#[test]
fn an_invalid_root_name_is_reported() {
    let (_dir, root) = tree("My App", &[("compose.rhai", "")]);

    assert!(evaluate(&root).is_err());
}

#[test]
fn a_path_that_is_no_directory_is_reported() {
    let (_dir, root) = tree("my-app", &[("compose.rhai", "")]);

    let errors = evaluate(&root.join("compose.rhai")).unwrap_err();

    assert!(errors[0].message.contains("not a directory"));
}

#[test]
fn hidden_directories_are_skipped() {
    let (_dir, root) = tree(
        "my-app",
        &[(".git/compose.rhai", "let a = container(#{ });")],
    );

    assert!(evaluate(&root).unwrap().is_empty());
}

#[test]
fn defining_a_name_twice_is_an_error() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let a = container(#{ image: \"x\" });\nlet a = container(#{ image: \"y\" });",
        )],
    );

    assert!(evaluate(&root).is_err());
}

#[test]
fn command_and_power_are_read_from_rhai() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let web = container(#{ image: \"x\", command: [\"sh\", \"-c\", \"echo hi\"], \
             power: AwakeWhen::Busy(#{ busy_check: [\"true\"] }) });\n\
             let db = container(#{ image: \"y\", power: AwakeWhen::Running });",
        )],
    );

    let containers = evaluate(&root).unwrap();

    let web = container(&containers, "my-app", "web");
    assert_eq!(
        web.spec.command,
        Some(vec!["sh".to_owned(), "-c".to_owned(), "echo hi".to_owned()])
    );
    assert_eq!(
        web.spec.power,
        Some(types::AwakeWhen::Busy {
            busy_check: Some(vec!["true".to_owned()])
        })
    );
    let db = container(&containers, "my-app", "db");
    assert_eq!(db.spec.command, None);
    assert_eq!(db.spec.power, Some(types::AwakeWhen::Running));
}

#[test]
fn egress_is_read_from_rhai_and_checked_at_its_line() {
    let (_dir, root) = tree(
        "my-app",
        &[(
            "compose.rhai",
            "let all = container(#{ image: \"x\" });\n\
             let some = container(#{ image: \"x\", egress: Egress::Domains([\"api.example.com\", \"*.github.com\"]) });\n\
             let overlay = container(#{ image: \"x\", egress: Egress::Overlay });\n\
             let none = container(#{ image: \"x\", egress: Egress::None });",
        )],
    );
    let containers = evaluate(&root).unwrap();
    let egress = |name: &str| container(&containers, "my-app", name).spec.egress.clone();
    assert_eq!(egress("all"), types::Egress::All);
    assert_eq!(
        egress("some"),
        types::Egress::Domains(vec!["api.example.com".into(), "*.github.com".into()])
    );
    assert_eq!(egress("overlay"), types::Egress::Overlay);
    assert_eq!(egress("none"), types::Egress::None);

    for bad in [
        "egress: Egress::Domains([\"https://x.com\"])",
        "replicas: 4000000000",
    ] {
        let code = format!("let ok = 1;\nlet bad = container(#{{ image: \"x\", {bad} }});");
        let (_dir, root) = tree("my-app", &[("compose.rhai", &code)]);
        let errors = evaluate(&root).unwrap_err();
        assert_eq!(errors[0].line, Some(2), "{errors:?}");
    }
}

#[test]
fn a_file_comes_from_the_deployed_directory_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("my-app");
    std::fs::create_dir_all(root.join("web")).unwrap();
    std::fs::write(root.join("web/nginx.conf"), "listen 80; # ${secret:key}").unwrap();
    std::fs::write(dir.path().join("id_ed25519"), "private").unwrap();
    let compose = root.join("web/compose.rhai");
    let with = |name: &str| {
        let text = format!(
            r#"let web = container(#{{ image: "nginx", files: #{{ "/etc/nginx.conf": file("{name}") }} }});"#
        );
        std::fs::write(&compose, text).unwrap();
        compose::evaluate(&root)
    };

    let containers = with("nginx.conf").unwrap();
    assert_eq!(
        containers[0].spec.files["/etc/nginx.conf"],
        "listen 80; # ${secret:key}"
    );
    let outside = with("../../id_ed25519").unwrap_err();
    assert!(
        outside[0]
            .message
            .contains("outside of the deployed directory"),
        "{}",
        outside[0].message
    );
    assert_eq!(outside[0].line, Some(1));
    assert!(with("missing.conf").is_err());
}

#[test]
fn a_port_names_its_transport_and_a_node_port_is_used_once() {
    let ports = |ports: &str| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("my-app");
        std::fs::create_dir(&root).unwrap();
        let text = format!(r#"let dns = container(#{{ image: "coredns", ports: [{ports}] }});"#);
        std::fs::write(root.join("compose.rhai"), text).unwrap();
        compose::evaluate(&root)
    };

    let udp = "port(#{ container: 53, host: 53, protocol: Protocol::Udp })";
    let containers = ports(&format!("{udp}, port(#{{ container: 53, host: 53 }})")).unwrap();
    assert_eq!(
        containers[0].spec.ports[0].published(),
        Some((types::Protocol::Udp, 53))
    );
    let twice = ports(&format!("{udp}, {udp}")).unwrap_err();
    assert!(twice[0].message.contains("53/udp"), "{}", twice[0].message);
}
