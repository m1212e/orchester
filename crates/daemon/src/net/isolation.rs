//! Space isolation (D6.5, §10): a container reaches the containers of its
//! own space, its ancestors and its descendants, on any node, and nothing
//! else.

use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;
use types::SpacePath;

/// Whether containers in `a` and `b` may talk: the same space, or one is
/// an ancestor of the other. Siblings and their subtrees are not related.
pub(crate) fn related(a: &SpacePath, b: &SpacePath) -> bool {
    within(a, b) || within(b, a)
}

/// Whether `space` is `parent` or lies below it.
fn within(space: &SpacePath, parent: &SpacePath) -> bool {
    let (space, parent) = (space.as_str(), parent.as_str());
    space == parent
        || space
            .strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// For each local container address, every address (on any node) whose
/// space is related to its own.
pub(crate) fn allowed_sources(
    local: &[(Ipv4Addr, SpacePath)],
    all: &[(Ipv4Addr, SpacePath)],
) -> BTreeMap<Ipv4Addr, BTreeSet<Ipv4Addr>> {
    local
        .iter()
        .map(|(address, space)| {
            let sources = all
                .iter()
                .filter(|(_, other)| related(space, other))
                .map(|(source, _)| *source)
                .collect();
            (*address, sources)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(path: &str) -> SpacePath {
        path.parse().unwrap()
    }

    #[test]
    fn parents_children_and_the_same_space_are_related_siblings_are_not() {
        let cases = [
            ("my-app", "my-app/api", true),
            ("my-app/api", "my-app/workers", false),
            ("my-app/workers", "my-app/workers/heavy", true),
            ("my-app/api", "my-app/workers/heavy", false),
            ("my-app", "my-app", true),
            ("my-app", "my-app-2", false),
            ("my-app", "other", false),
        ];
        for (a, b, expected) in cases {
            assert_eq!(related(&space(a), &space(b)), expected, "{a} ↔ {b}");
            assert_eq!(related(&space(b), &space(a)), expected, "{b} ↔ {a}");
        }
    }

    #[test]
    fn allowed_sources_cover_other_nodes() {
        let ip = |c: u8, d: u8| Ipv4Addr::new(10, 213, c, d);
        // This node (10.213.1.0/24) runs web in my-app and api in
        // my-app/api; node 2 runs worker in my-app/workers and db in
        // my-app.
        let local = [(ip(1, 2), space("my-app")), (ip(1, 3), space("my-app/api"))];
        let remote = [
            (ip(2, 2), space("my-app/workers")),
            (ip(2, 3), space("my-app")),
        ];
        let all: Vec<_> = local.iter().chain(&remote).cloned().collect();

        let allowed = allowed_sources(&local, &all);

        assert_eq!(allowed.len(), 2, "one entry per local container");
        assert_eq!(
            allowed[&ip(1, 2)],
            BTreeSet::from([ip(1, 2), ip(1, 3), ip(2, 2), ip(2, 3)]),
            "web in my-app is reached from every space below it"
        );
        assert_eq!(
            allowed[&ip(1, 3)],
            BTreeSet::from([ip(1, 2), ip(1, 3), ip(2, 3)]),
            "api is not reached from its sibling's worker"
        );
    }
}
