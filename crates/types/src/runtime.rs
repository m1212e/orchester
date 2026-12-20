use std::future::Future;
use std::pin::Pin;

use crate::{ContainerSpec, RuntimeError};

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct ContainerId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ContainerStatus {
    Running,
    Stopped,
    Failed,
    Unknown,
}

/// The log of a container, one item per line.
pub type LogStream = Pin<Box<dyn futures_core::Stream<Item = Result<String, RuntimeError>> + Send>>;

/// What the node needs from the container runtime (`orchester.md §16`).
pub trait ContainerRuntime: Send + Sync + 'static {
    fn pull_image(&self, image: &str) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    fn create_container(
        &self,
        spec: &ContainerSpec,
    ) -> impl Future<Output = Result<ContainerId, RuntimeError>> + Send;

    fn start_container(
        &self,
        id: &ContainerId,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    fn stop_container(
        &self,
        id: &ContainerId,
    ) -> impl Future<Output = Result<(), RuntimeError>> + Send;

    fn container_status(
        &self,
        id: &ContainerId,
    ) -> impl Future<Output = Result<ContainerStatus, RuntimeError>> + Send;

    fn stream_logs(
        &self,
        id: &ContainerId,
    ) -> impl Future<Output = Result<LogStream, RuntimeError>> + Send;
}
