//! Hard-coded data until the UI shows the live cluster.

/// Name, status and IP of each node.
pub const NODES: &[(&str, &str, &str)] = &[
    ("node-1", "healthy", "10.0.0.1"),
    ("node-2", "healthy", "10.0.0.2"),
    ("node-3", "draining", "10.0.0.3"),
];

/// Name and number of containers of each space.
pub const SPACES: &[(&str, usize)] = &[("my-app", 3), ("my-app/api", 2), ("monitoring", 1)];

pub const LOG_LINES: &[&str] = &[
    "node-1 listening",
    "node-2 joined the cluster",
    "my-app/db started on node-2",
];
