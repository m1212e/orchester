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
