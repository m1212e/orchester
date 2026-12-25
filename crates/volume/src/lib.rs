//! Replicated volumes (§15). The disk of a volume is a file on each of
//! several nodes. One of them, the primary, serves it to its machine and
//! sends every write to the others, in order; a flush succeeds once all
//! nodes that count as in sync have flushed.
//!
//! Which nodes those are, and who the primary is, is one [`VolumeState`]
//! that a majority of the cluster's members agrees on ([`register`]). A
//! node becomes the primary only from the set of those in sync, so what a
//! flush covered is never lost while one of them is left; the primary
//! before it can finish no flush any more, as the new one does not answer
//! it and the set cannot shrink without the majority.

#[cfg(target_os = "linux")]
mod disk;
pub mod local;
pub mod primary;
pub mod register;
pub mod replica;
#[cfg(target_os = "linux")]
pub mod serve;
pub mod state;
pub mod store;
pub mod wire;

pub use local::VolumeId;
pub use state::{Change, NodeId, Position, VolumeState};
