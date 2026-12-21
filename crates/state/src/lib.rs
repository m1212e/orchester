//! Cluster state as pure logic: the signed operations that change it and the
//! deterministic fold over them (orchester.md §7, Part III "The `state`
//! crate"). No I/O, no async: the daemon feeds it from iroh-docs.

mod hlc;
mod operation;

pub use hlc::*;
pub use operation::*;
