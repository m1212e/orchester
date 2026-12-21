//! Cluster state as pure logic: the signed operations that change it and the
//! deterministic fold over them (orchester.md §7, Part III "The `state`
//! crate"). No I/O, no async: the daemon feeds it from iroh-docs.

pub mod auth;
mod fold;
mod hlc;
mod operation;
pub mod retention;
pub mod secrets;
mod snapshot;

pub use auth::Authority;
pub use fold::{MAX_SECRET_CIPHERTEXT, MAX_SECRET_VALUE, MIN_ID_PREFIX, fold, is_id_prefix};
pub use hlc::*;
pub use operation::*;
pub use retention::retained;
pub use snapshot::*;
pub use types::{PublishedUpgrade, UpgradeBinary};
