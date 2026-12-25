use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use types::{
    BoxFuture, ContainerId, ContainerRuntime, ContainerStatus, LogStream, RunSpec,
    RuntimeContainer, RuntimeError, RuntimeVolume,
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
    List,
    Delete(ContainerId),
}

/// A container runtime that runs nothing and remembers its calls. It keeps
/// the containers it was asked to create, with their labels, until they are
/// deleted.
#[derive(Debug, Clone, Default)]
pub struct MockContainerRuntime {
    calls: Arc<Mutex<Vec<Call>>>,
    containers: Arc<Mutex<BTreeMap<String, RuntimeContainer>>>,
    /// The volumes it was asked to keep, until they are deleted.
    volumes: Arc<Mutex<Vec<RuntimeVolume>>>,
    /// Images whose pull fails.
    missing: Arc<Mutex<Vec<String>>>,
    /// Images in whose containers every command fails.
    broken: Arc<Mutex<Vec<String>>>,
}

impl MockContainerRuntime {
    pub fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .expect("calls lock is not poisoned")
            .clone()
    }

    /// The containers it holds now.
    pub fn containers(&self) -> Vec<RuntimeContainer> {
        self.held().values().cloned().collect()
    }

    /// Adds a container as if it had been there before, for tests of what
    /// a node finds at start.
    pub fn insert(&self, container: RuntimeContainer) {
        self.held().insert(container.id.0.clone(), container);
    }

    /// Has the container's process end by itself with `status`.
    pub fn exit(&self, id: &ContainerId, status: ContainerStatus) {
        self.set_status(id, status)
            .expect("only a container it holds exits");
    }

    /// Makes every pull of `image` fail.
    pub fn refuse_image(&self, image: &str) {
        self.missing
            .lock()
            .expect("missing lock is not poisoned")
            .push(image.to_owned());
    }

    /// Makes every command run in a container of `image` exit with 1.
    pub fn break_image(&self, image: &str) {
        self.broken
            .lock()
            .expect("broken lock is not poisoned")
            .push(image.to_owned());
    }

    /// The image the container was last created from.
    pub fn image_of(&self, id: &ContainerId) -> Option<String> {
        self.calls().into_iter().rev().find_map(|call| match call {
            Call::Create(created, spec) if created == *id => Some(spec.image),
            _ => None,
        })
    }

    fn held(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, RuntimeContainer>> {
        self.containers
            .lock()
            .expect("containers lock is not poisoned")
    }

    fn record(&self, call: Call) {
        self.calls
            .lock()
            .expect("calls lock is not poisoned")
            .push(call);
    }

    fn set_status(&self, id: &ContainerId, status: ContainerStatus) -> Result<(), RuntimeError> {
        match self.held().get_mut(&id.0) {
            Some(container) => {
                container.status = status;
                Ok(())
            }
            None => Err(RuntimeError::ContainerNotFound(id.clone())),
        }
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
            let missing = self.missing.lock().expect("missing lock is not poisoned");
            if missing.iter().any(|refused| refused == image) {
                return Err(RuntimeError::Other(format!("there is no {image}")));
            }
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
            let mut held = self.held();
            if held.contains_key(&id.0) {
                return Err(RuntimeError::Other(format!("{} exists already", id.0)));
            }
            let mut volumes = self.volumes.lock().expect("volumes lock is not poisoned");
            for volume in spec.volumes.iter().filter(|v| v.host_path.is_none()) {
                if !volumes.iter().any(|v| v.id == *id && v.name == volume.name) {
                    volumes.push(RuntimeVolume {
                        id: id.clone(),
                        name: volume.name.clone(),
                        modified_ms: 0,
                    });
                }
            }
            held.insert(
                id.0.clone(),
                RuntimeContainer {
                    id: id.clone(),
                    status: ContainerStatus::Stopped,
                    labels: spec.labels.clone(),
                },
            );
            Ok(())
        })
    }

    fn start_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Start(id.clone()));
            self.set_status(id, ContainerStatus::Running)
        })
    }

    fn stop_container<'a>(
        &'a self,
        id: &'a ContainerId,
        _grace: std::time::Duration,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Stop(id.clone()));
            self.set_status(id, ContainerStatus::Stopped)
        })
    }

    fn container_status<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<ContainerStatus, RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Status(id.clone()));
            self.held()
                .get(&id.0)
                .map(|container| container.status)
                .ok_or_else(|| RuntimeError::ContainerNotFound(id.clone()))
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

    fn exec<'a>(
        &'a self,
        id: &'a ContainerId,
        _command: &'a [String],
    ) -> BoxFuture<'a, Result<u32, RuntimeError>> {
        Box::pin(async move {
            let broken = self.broken.lock().expect("broken lock is not poisoned");
            let image = self.image_of(id);
            Ok(u32::from(
                image.is_some_and(|image| broken.contains(&image)),
            ))
        })
    }

    fn list_containers(&self) -> BoxFuture<'_, Result<Vec<RuntimeContainer>, RuntimeError>> {
        Box::pin(async move {
            self.record(Call::List);
            Ok(self.containers())
        })
    }

    fn list_volumes(&self) -> BoxFuture<'_, Result<Vec<RuntimeVolume>, RuntimeError>> {
        Box::pin(async move {
            let volumes = self.volumes.lock().expect("volumes lock is not poisoned");
            Ok(volumes.clone())
        })
    }

    fn delete_volume<'a>(
        &'a self,
        id: &'a ContainerId,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.volumes
                .lock()
                .expect("volumes lock is not poisoned")
                .retain(|volume| volume.id != *id || volume.name != name);
            Ok(())
        })
    }

    fn delete_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.record(Call::Delete(id.clone()));
            self.held().remove(&id.0);
            Ok(())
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
            volumes: Vec::new(),
            files: Default::default(),
            config: None,
            resolv_conf: None,
            labels: Default::default(),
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
