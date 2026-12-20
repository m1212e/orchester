use std::future::Future;

use crate::{ClusterError, Container, NodeRegistryEntry};

/// What the cluster state says, as seen from this node.
pub trait ClusterState: Send + Sync + 'static {
    fn nodes(&self) -> impl Future<Output = Result<Vec<NodeRegistryEntry>, ClusterError>> + Send;

    fn deployments(&self) -> impl Future<Output = Result<Vec<Container>, ClusterError>> + Send;
}
