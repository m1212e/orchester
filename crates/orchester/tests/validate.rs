use std::path::Path;
use std::process::{Command, Output};

fn validate(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_orchester"))
        .arg("validate")
        .arg(path)
        .output()
        .unwrap()
}

#[test]
fn validates_the_fixture() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../compose/tests/fixtures/my-app");

    let output = validate(&fixture);

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "OK: 4 containers in 3 spaces\n"
    );
}

#[test]
fn names_the_file_of_a_broken_compose_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("my-app");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("compose.rhai"),
        "let db = container(#{ imag: \"x\" });",
    )
    .unwrap();

    let output = validate(&root);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("my-app/compose.rhai:1:"), "{stderr}");
    assert!(stderr.contains("1 errors in"), "{stderr}");
}
