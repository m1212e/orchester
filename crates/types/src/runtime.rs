use std::collections::BTreeMap;
use std::pin::Pin;

use crate::{RuntimeError, SpacePath};

/// A future the runtime returns: boxed, so `ContainerRuntime` can be used
/// as `dyn ContainerRuntime`.
pub use futures_core::future::BoxFuture;

/// A container on this node: replica `replica` of `name` in `space`,
/// written `<space>/<name>/<replica>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ContainerId(pub String);

impl ContainerId {
    pub fn of(space: &SpacePath, name: &str, replica: u32) -> Self {
        Self(format!("{space}/{name}/{replica}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ContainerStatus {
    Running,
    Stopped,
    Failed,
    Unknown,
}

/// What a container runs, as the node hands it to the runtime: the
/// container's `ContainerSpec` for one replica, with secret placeholders
/// already resolved (D13).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSpec {
    pub space: SpacePath,
    pub name: String,
    pub replica: u32,
    pub image: String,
    /// Replaces the image's entrypoint and cmd.
    pub command: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub memory_mb: Option<u64>,
    pub cpu_millicores: Option<u32>,
    /// Join the container network (D6).
    pub network: bool,
    /// The container's `/etc/resolv.conf` (D11).
    pub resolv_conf: Option<String>,
}

impl RunSpec {
    /// The id of the container this spec runs.
    pub fn container_id(&self) -> ContainerId {
        ContainerId::of(&self.space, &self.name, self.replica)
    }
}

/// The log of a container, one item per line.
pub type LogStream = Pin<Box<dyn futures_core::Stream<Item = Result<String, RuntimeError>> + Send>>;

/// What the node needs from the container runtime (`orchester.md §16`).
/// Object-safe: the node holds it as `Arc<dyn ContainerRuntime>`.
pub trait ContainerRuntime: Send + Sync + 'static {
    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn create_container<'a>(
        &'a self,
        id: &'a ContainerId,
        spec: &'a RunSpec,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn start_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn stop_container<'a>(&'a self, id: &'a ContainerId)
    -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn container_status<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<ContainerStatus, RuntimeError>>;

    fn stream_logs<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<LogStream, RuntimeError>>;
}
