use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use types::{
    BoxFuture, ContainerId, ContainerRuntime, ContainerStatus, LogStream, RunSpec, RuntimeError,
};

/// What a [`MockContainerRuntime`] was asked to do. A test double, so the
/// size of `Create` does not matter.
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum Call {
    PullImage(String),
    Create(ContainerId, RunSpec),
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

    fn record(&self, call: Call) {
        self.calls
            .lock()
            .expect("calls lock is not poisoned")
            .push(call);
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
    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::PullImage(image.to_owned()));
            Ok(())
        })
    }

    fn create_container<'a>(
        &'a self,
        id: &'a ContainerId,
        spec: &'a RunSpec,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Create(id.clone(), spec.clone()));
            Ok(())
        })
    }

    fn start_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Start(id.clone()));
            Ok(())
        })
    }

    fn stop_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Stop(id.clone()));
            Ok(())
        })
    }

    fn container_status<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<ContainerStatus, RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Status(id.clone()));
            Ok(ContainerStatus::Running)
        })
    }

    fn stream_logs<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<LogStream, RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Logs(id.clone()));
            Ok(Box::pin(EmptyLog) as LogStream)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> RunSpec {
        RunSpec {
            space: "my-app".parse().unwrap(),
            name: "web".to_owned(),
            replica: 0,
            image: "nginx:1".to_owned(),
            command: None,
            env: Default::default(),
            memory_mb: None,
            cpu_millicores: None,
            network: false,
            resolv_conf: None,
        }
    }

    #[tokio::test]
    async fn it_records_calls_and_hands_out_ids() {
        let runtime = MockContainerRuntime::default();
        let id = spec().container_id();

        runtime.pull_image("nginx:1").await.unwrap();
        runtime.create_container(&id, &spec()).await.unwrap();
        runtime.start_container(&id).await.unwrap();

        assert_eq!(id, ContainerId("my-app/web/0".to_owned()));
        assert_eq!(
            runtime.calls(),
            [
                Call::PullImage("nginx:1".to_owned()),
                Call::Create(id.clone(), spec()),
                Call::Start(id.clone()),
            ]
        );
        assert_eq!(
            runtime.container_status(&id).await.unwrap(),
            ContainerStatus::Running
        );
    }
}
