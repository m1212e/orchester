//! The node's container runtime: containerd through the privileged helper
//! (§16, D7.4). Each call is one helper request.

use helper::protocol::{
    HelperContainerId, HelperContainerSpec, HelperMounts, HelperVolume, ReplicatedSource,
    VolumeSource,
};
use helper::{HelperRequest, HelperResponse};
use n0_future::Stream;
use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::mpsc;
use types::{
    BoxFuture, ContainerId, ContainerPath, ContainerRuntime, ContainerStatus, LogStream, RunSpec,
    RunVolume, RuntimeContainer, RuntimeError, RuntimeVolume,
};

/// `ContainerRuntime` by way of the helper listening on `socket`.
#[derive(Debug, Clone)]
pub struct HelperRuntime {
    socket: PathBuf,
    /// Where this node's daemon keeps replicated volumes.
    volumes: Option<crate::replication::Paths>,
}

impl HelperRuntime {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self {
            socket: socket.into(),
            volumes: None,
        }
    }

    /// Lets containers have replicated volumes.
    pub(crate) fn with_volumes(mut self, volumes: crate::replication::Paths) -> Self {
        self.volumes = Some(volumes);
        self
    }

    /// Where the data of a volume comes from.
    fn source(&self, spec: &RunSpec, volume: &RunVolume) -> Result<VolumeSource, RuntimeError> {
        if let Some(path) = &volume.host_path {
            return Ok(VolumeSource::HostPath(path.clone()));
        }
        let Some(size_gb) = volume.replicated_gb else {
            return Ok(VolumeSource::Managed);
        };
        let paths = self
            .volumes
            .as_ref()
            .ok_or_else(|| RuntimeError::Other("this node has no replicated volumes".to_owned()))?;
        let container = ContainerPath::new(spec.space.clone(), spec.name.clone());
        let id = crate::replication::volume_id(&container, spec.replica, &volume.name);
        let text = |path: &std::path::Path| match path.to_str() {
            Some(path) => Ok(path.to_owned()),
            None => Err(RuntimeError::Other(format!("{path:?} is not UTF-8"))),
        };
        Ok(VolumeSource::Replicated(ReplicatedSource {
            size_bytes: u64::from(size_gb) << 30,
            socket: text(&paths.socket)?,
            dir: text(&paths.copy(&id))?,
        }))
    }

    /// What the container sees besides its image.
    fn mounts(&self, spec: &RunSpec) -> Result<HelperMounts, RuntimeError> {
        let mut volumes = Vec::new();
        for volume in &spec.volumes {
            volumes.push(HelperVolume {
                name: volume.name.clone(),
                target: volume.target.clone(),
                read_only: volume.read_only,
                source: self.source(spec, volume)?,
            });
        }
        volumes.extend(spec.config.iter().map(|config| HelperVolume {
            name: "config".to_owned(),
            target: config.target.clone(),
            read_only: true,
            source: VolumeSource::Config(config.files.clone()),
        }));
        Ok(HelperMounts {
            volumes,
            files: spec
                .files
                .iter()
                .map(|(path, contents)| (path.clone(), contents.clone()))
                .collect(),
        })
    }
}

impl HelperRuntime {
    /// Sends one request; the helper's `Error` and a missing helper become
    /// runtime errors.
    async fn ask(&self, request: &HelperRequest) -> Result<HelperResponse, RuntimeError> {
        match helper::request(&self.socket, request).await {
            Ok(HelperResponse::Error { message }) => Err(RuntimeError::Other(message)),
            Ok(response) => Ok(response),
            Err(e) => Err(RuntimeError::Unavailable(format!("{e:#}"))),
        }
    }

    async fn ask_done(&self, request: HelperRequest) -> Result<(), RuntimeError> {
        match self.ask(&request).await? {
            HelperResponse::Done => Ok(()),
            other => Err(unexpected(&other)),
        }
    }
}

fn unexpected(response: &HelperResponse) -> RuntimeError {
    RuntimeError::Other(format!("the helper answered {response:?}"))
}

/// The helper's id of a container: `ContainerId`s read
/// `<space>/<name>/<replica>`.
fn helper_id(id: &ContainerId) -> Result<HelperContainerId, RuntimeError> {
    let invalid = || RuntimeError::ContainerNotFound(id.clone());
    let mut parts = id.0.rsplitn(3, '/');
    let replica = parts
        .next()
        .and_then(|r| r.parse().ok())
        .ok_or_else(invalid)?;
    let name = parts.next().ok_or_else(invalid)?;
    let space = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(invalid)?;
    Ok(HelperContainerId {
        space,
        name: name.to_owned(),
        replica,
    })
}

/// Turns the helper's `LogLine`s into a stream.
struct LogLines(mpsc::Receiver<Result<String, RuntimeError>>);

impl Stream for LogLines {
    type Item = Result<String, RuntimeError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

impl ContainerRuntime for HelperRuntime {
    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(self.ask_done(HelperRequest::PullImage {
            image: image.to_owned(),
        }))
    }

    fn write_config<'a>(
        &'a self,
        id: &'a ContainerId,
        file: &'a str,
        contents: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.ask_done(HelperRequest::WriteConfig {
                id: helper_id(id)?,
                file: file.to_owned(),
                contents: contents.to_owned(),
            })
            .await
        })
    }

    fn pull_private_image<'a>(
        &'a self,
        image: &'a str,
        space: &'a types::SpacePath,
        credentials: &'a types::RegistryCredentials,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(self.ask_done(HelperRequest::PullPrivateImage {
            image: image.to_owned(),
            space: space.clone(),
            credentials: credentials.clone(),
        }))
    }

    fn create_container<'a>(
        &'a self,
        id: &'a ContainerId,
        spec: &'a RunSpec,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            if *id != spec.container_id() {
                return Err(RuntimeError::Other(format!(
                    "the spec of {} cannot create {}",
                    spec.container_id().0,
                    id.0
                )));
            }
            let id = HelperContainerId {
                space: spec.space.clone(),
                name: spec.name.clone(),
                replica: spec.replica,
            };
            let mounts = self.mounts(spec)?;
            let spec = HelperContainerSpec {
                image: spec.image.clone(),
                command: spec.command.clone(),
                env: spec.env.clone(),
                memory_mb: spec.memory_mb,
                cpu_millicores: spec.cpu_millicores,
                network: spec.network,
                resolv_conf: spec.resolv_conf.clone(),
                labels: spec.labels.clone(),
            };
            // A helper of an earlier version knows only the first.
            self.ask_done(if mounts == HelperMounts::default() {
                HelperRequest::CreateContainer { id, spec }
            } else {
                HelperRequest::CreateWithMounts { id, spec, mounts }
            })
            .await
        })
    }

    fn start_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.ask_done(HelperRequest::Start { id: helper_id(id)? })
                .await
        })
    }

    fn stop_container<'a>(
        &'a self,
        id: &'a ContainerId,
        grace: std::time::Duration,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.ask_done(HelperRequest::Stop {
                id: helper_id(id)?,
                timeout_secs: u32::try_from(grace.as_secs()).unwrap_or(u32::MAX),
            })
            .await
        })
    }

    fn container_status<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<ContainerStatus, RuntimeError>> {
        Box::pin(async move {
            match self
                .ask(&HelperRequest::Status { id: helper_id(id)? })
                .await?
            {
                HelperResponse::Status { status } => Ok(status),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn open_session<'a>(
        &'a self,
        id: &'a ContainerId,
        kind: &'a types::SessionKind,
    ) -> BoxFuture<'a, Result<std::os::unix::net::UnixStream, RuntimeError>> {
        Box::pin(async move {
            helper::client::open_session(&self.socket, helper_id(id)?, kind.clone())
                .await
                .and_then(|session| Ok(session.into_std()?))
                .map_err(|e| RuntimeError::Other(format!("{e:#}")))
        })
    }

    fn exec<'a>(
        &'a self,
        id: &'a ContainerId,
        command: &'a [String],
    ) -> BoxFuture<'a, Result<u32, RuntimeError>> {
        Box::pin(async move {
            let request = HelperRequest::Exec {
                id: helper_id(id)?,
                command: command.to_vec(),
            };
            match self.ask(&request).await? {
                HelperResponse::Exited { code } => Ok(code),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn stream_logs<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<LogStream, RuntimeError>> {
        Box::pin(async move {
            let request = HelperRequest::Logs { id: helper_id(id)? };
            let mut responses = helper::client::Responses::open(&self.socket, &request)
                .await
                .map_err(|e| RuntimeError::Unavailable(format!("{e:#}")))?;
            let (lines, received) = mpsc::channel(64);
            tokio::spawn(async move {
                loop {
                    let line = match responses.next().await {
                        Ok(Some(HelperResponse::LogLine { line })) => Ok(line),
                        Ok(Some(HelperResponse::Done)) => return,
                        Ok(Some(HelperResponse::Error { message })) => {
                            Err(RuntimeError::Other(message))
                        }
                        Ok(Some(other)) => Err(unexpected(&other)),
                        Ok(None) => Err(RuntimeError::Other(
                            "the helper closed the log before its end".into(),
                        )),
                        Err(e) => Err(RuntimeError::Unavailable(format!("{e:#}"))),
                    };
                    let last = line.is_err();
                    if lines.send(line).await.is_err() || last {
                        return;
                    }
                }
            });
            Ok(Box::pin(LogLines(received)) as LogStream)
        })
    }

    fn list_containers(&self) -> BoxFuture<'_, Result<Vec<RuntimeContainer>, RuntimeError>> {
        Box::pin(async move {
            match self.ask(&HelperRequest::List).await? {
                HelperResponse::Containers { containers } => Ok(containers
                    .into_iter()
                    .map(|container| RuntimeContainer {
                        id: ContainerId::of(
                            &container.id.space,
                            &container.id.name,
                            container.id.replica,
                        ),
                        status: container.status,
                        labels: container.labels,
                    })
                    .collect()),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn list_volumes(&self) -> BoxFuture<'_, Result<Vec<RuntimeVolume>, RuntimeError>> {
        Box::pin(async move {
            match self.ask(&HelperRequest::ListVolumes).await? {
                HelperResponse::Volumes { volumes } => Ok(volumes
                    .into_iter()
                    .map(|volume| RuntimeVolume {
                        id: ContainerId::of(&volume.id.space, &volume.id.name, volume.id.replica),
                        name: volume.name,
                        modified_ms: volume.modified_ms,
                    })
                    .collect()),
                other => Err(unexpected(&other)),
            }
        })
    }

    fn delete_volume<'a>(
        &'a self,
        id: &'a ContainerId,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.ask_done(HelperRequest::DeleteVolume {
                id: helper_id(id)?,
                name: name.to_owned(),
            })
            .await
        })
    }

    fn delete_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            self.ask_done(HelperRequest::Delete { id: helper_id(id)? })
                .await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use helper::{Handler, HelperConfig};
    use n0_future::StreamExt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    /// A helper that records the requests and answers like a good one.
    #[derive(Clone, Default)]
    struct Recorder {
        requests: Arc<Mutex<Vec<HelperRequest>>>,
    }

    impl Handler for Recorder {
        async fn handle(&self, request: HelperRequest, responses: mpsc::Sender<HelperResponse>) {
            self.requests.lock().unwrap().push(request.clone());
            if let HelperRequest::Logs { .. } = request {
                for line in ["first", "second"] {
                    let _ = responses
                        .send(HelperResponse::LogLine { line: line.into() })
                        .await;
                }
            }
            let response = match request {
                HelperRequest::Status { .. } => HelperResponse::Status {
                    status: ContainerStatus::Running,
                },
                HelperRequest::Version => HelperResponse::Version {
                    version: "test".into(),
                },
                _ => HelperResponse::Done,
            };
            let _ = responses.send(response).await;
        }
    }

    fn spec() -> RunSpec {
        RunSpec {
            space: "my-app/api".parse().unwrap(),
            name: "web".into(),
            replica: 1,
            image: "registry:5000/orchester-test:1".into(),
            command: Some(vec!["busybox".into(), "httpd".into()]),
            env: [("A".to_string(), "b".to_string())].into(),
            memory_mb: Some(64),
            cpu_millicores: Some(500),
            network: true,
            volumes: Vec::new(),
            files: Default::default(),
            config: None,
            resolv_conf: Some("nameserver 10.213.1.1\n".into()),
            labels: Default::default(),
        }
    }

    #[tokio::test]
    async fn helper_runtime_translates_calls() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("helper.sock");
        let recorder = Recorder::default();
        let config = HelperConfig {
            user: "test".into(),
            uid: nix_uid(),
            root_key: String::new(),
            ip: None,
            nft: None,
            mkfs_ext4: None,
            resize2fs: None,
            host_paths: Vec::new(),
            journalctl: None,
        };
        let serving = socket.clone();
        let handler = recorder.clone();
        tokio::spawn(async move { helper::serve(&serving, config, handler).await });
        while !socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let runtime: Arc<dyn ContainerRuntime> = Arc::new(HelperRuntime::new(&socket));
        let spec = spec();
        let id = spec.container_id();
        runtime.pull_image(&spec.image).await.unwrap();
        runtime.create_container(&id, &spec).await.unwrap();
        runtime.start_container(&id).await.unwrap();
        let status = runtime.container_status(&id).await.unwrap();
        runtime
            .stop_container(&id, std::time::Duration::from_secs(10))
            .await
            .unwrap();
        let lines: Vec<String> = runtime
            .stream_logs(&id)
            .await
            .unwrap()
            .map(|line| line.unwrap())
            .collect()
            .await;

        assert_eq!(status, ContainerStatus::Running);
        assert_eq!(lines, ["first", "second"]);
        let helper_id = HelperContainerId {
            space: "my-app/api".parse().unwrap(),
            name: "web".into(),
            replica: 1,
        };
        assert_eq!(
            *recorder.requests.lock().unwrap(),
            [
                HelperRequest::PullImage {
                    image: spec.image.clone()
                },
                HelperRequest::CreateContainer {
                    id: helper_id.clone(),
                    spec: HelperContainerSpec {
                        image: spec.image.clone(),
                        command: spec.command.clone(),
                        env: spec.env.clone(),
                        memory_mb: Some(64),
                        cpu_millicores: Some(500),
                        network: true,
                        resolv_conf: spec.resolv_conf.clone(),
                        labels: Default::default(),
                    },
                },
                HelperRequest::Start {
                    id: helper_id.clone()
                },
                HelperRequest::Status {
                    id: helper_id.clone()
                },
                HelperRequest::Stop {
                    id: helper_id.clone(),
                    timeout_secs: 10,
                },
                HelperRequest::Logs { id: helper_id },
            ]
        );
    }

    #[test]
    fn container_ids_name_space_name_and_replica() {
        let id = helper_id(&ContainerId("my-app/api/web/3".into())).unwrap();
        assert_eq!(id.space.as_str(), "my-app/api");
        assert_eq!(id.name, "web");
        assert_eq!(id.replica, 3);
        for bad in ["web/3", "my-app/web/x", "My App/web/0"] {
            assert!(helper_id(&ContainerId(bad.into())).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn an_unreachable_helper_makes_the_runtime_unavailable() {
        let runtime = HelperRuntime::new("/nonexistent/helper.sock");
        let error = runtime.pull_image("busybox").await.unwrap_err();
        assert!(matches!(error, RuntimeError::Unavailable(_)), "{error:?}");
    }

    fn nix_uid() -> u32 {
        // The test runs as itself; the helper only answers that uid.
        std::fs::metadata("/proc/self")
            .map(|m| {
                use std::os::unix::fs::MetadataExt;
                m.uid()
            })
            .unwrap()
    }
}
