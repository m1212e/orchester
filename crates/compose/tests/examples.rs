//! The examples people start from.

use std::path::Path;

#[test]
fn every_example_is_valid() {
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let mut found = 0;
    for example in std::fs::read_dir(examples).unwrap() {
        let example = example.unwrap().path();
        let containers = compose::evaluate(&example)
            .unwrap_or_else(|errors| panic!("{}: {errors:?}", example.display()));
        assert!(!containers.is_empty(), "{} is empty", example.display());
        found += 1;
    }
    assert!(found > 0);
}

/// Every `rhai` block of the documentation, as people copy it.
#[test]
fn the_documentation_shows_valid_files() {
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for page in ["README.md", "docs/compose.md", "docs/operations.md"] {
        let text = std::fs::read_to_string(repository.join(page)).unwrap();
        let blocks: Vec<&str> = text
            .split("```rhai\n")
            .skip(1)
            .map(|rest| rest.split("```").next().unwrap())
            .collect();
        assert!(!blocks.is_empty(), "{page} shows no file");

        for block in blocks {
            let dir = tempfile::tempdir().unwrap();
            if block.starts_with("node(") {
                let file = dir.path().join("cluster.rhai");
                std::fs::write(&file, block).unwrap();
                compose::evaluate_cluster(&file)
                    .unwrap_or_else(|error| panic!("{page}: {error:?}\n{block}"));
                continue;
            }
            let space = dir.path().join("shop");
            std::fs::create_dir(&space).unwrap();
            std::fs::write(space.join("compose.rhai"), block).unwrap();
            let containers = compose::evaluate(&space)
                .unwrap_or_else(|errors| panic!("{page}: {errors:?}\n{block}"));
            assert!(!containers.is_empty(), "{page}:\n{block}");
        }
    }
}
