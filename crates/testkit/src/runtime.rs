use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use types::{
    ContainerId, ContainerRuntime, ContainerSpec, ContainerStatus, LogStream, RuntimeError,
};

/// What a [`MockContainerRuntime`] was asked to do. A test double, so the
/// size of `Create` does not matter.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Call {
    PullImage(String),
    Create(ContainerSpec),
    Start(ContainerId),
    Stop(ContainerId),
    Status(ContainerId),
    Logs(ContainerId),
}

/// A container runtime that runs nothing and remembers its calls.
#[derive(Debug, Clone, Default)]
pub struct MockContainerRuntime {
    calls: Arc<Mutex<Vec<Call>>>,
}

impl MockContainerRuntime {
    pub fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .expect("calls lock is not poisoned")
            .clone()
    }

    /// Records a call and returns how many were made before it.
    fn record(&self, call: Call) -> usize {
        let mut calls = self.calls.lock().expect("calls lock is not poisoned");
        calls.push(call);
        calls.len() - 1
    }
}

struct EmptyLog;

impl futures_core::Stream for EmptyLog {
    type Item = Result<String, RuntimeError>;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Poll::Ready(None)
    }
}

impl ContainerRuntime for MockContainerRuntime {
    async fn pull_image(&self, image: &str) -> Result<(), RuntimeError> {
        self.record(Call::PullImage(image.to_owned()));
        Ok(())
    }

    async fn create_container(&self, spec: &ContainerSpec) -> Result<ContainerId, RuntimeError> {
        let n = self.record(Call::Create(spec.clone()));
        Ok(ContainerId(format!("mock-{n}")))
    }

    async fn start_container(&self, id: &ContainerId) -> Result<(), RuntimeError> {
        self.record(Call::Start(id.clone()));
        Ok(())
    }

    async fn stop_container(&self, id: &ContainerId) -> Result<(), RuntimeError> {
        self.record(Call::Stop(id.clone()));
        Ok(())
    }

    async fn container_status(&self, id: &ContainerId) -> Result<ContainerStatus, RuntimeError> {
        self.record(Call::Status(id.clone()));
        Ok(ContainerStatus::Running)
    }

    async fn stream_logs(&self, id: &ContainerId) -> Result<LogStream, RuntimeError> {
        self.record(Call::Logs(id.clone()));
        Ok(Box::pin(EmptyLog))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ContainerSpec {
        ContainerSpec {
            image: "nginx:1".to_owned(),
            replicas: 1,
            volumes: Vec::new(),
            env: Default::default(),
            ports: Vec::new(),
            resources: None,
            pin: None,
            proxy: None,
            backend: None,
            command: None,
            power: None,
        }
    }

    #[tokio::test]
    async fn it_records_calls_and_hands_out_ids() {
        let runtime = MockContainerRuntime::default();

        runtime.pull_image("nginx:1").await.unwrap();
        let id = runtime.create_container(&spec()).await.unwrap();
        runtime.start_container(&id).await.unwrap();

        assert_eq!(id, ContainerId("mock-1".to_owned()));
        assert_eq!(
            runtime.calls(),
            [
                Call::PullImage("nginx:1".to_owned()),
                Call::Create(spec()),
                Call::Start(id.clone()),
            ]
        );
        assert_eq!(
            runtime.container_status(&id).await.unwrap(),
            ContainerStatus::Running
        );
    }
}
