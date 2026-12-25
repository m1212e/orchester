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

    /// The space, name and replica the id names, if it is well formed.
    pub fn parts(&self) -> Option<(SpacePath, String, u32)> {
        let mut parts = self.0.rsplitn(3, '/');
        let replica = parts.next()?.parse().ok()?;
        let name = parts.next()?;
        let space = parts.next()?.parse().ok()?;
        crate::is_valid_segment(name).then(|| (space, name.to_owned(), replica))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ContainerStatus {
    Running,
    Stopped,
    Failed,
    Unknown,
    /// It runs, but has not passed its health check yet.
    Starting,
    /// It runs, but fails its health check.
    Unhealthy,
    /// It gets no new connections and is about to end.
    Stopping,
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
    /// The volumes it mounts.
    pub volumes: Vec<RunVolume>,
    /// The files it finds in place, by path, with their contents.
    pub files: BTreeMap<String, String>,
    /// A directory whose files the node rewrites while it runs.
    pub config: Option<RunConfig>,
    /// The container's `/etc/resolv.conf` (D11).
    pub resolv_conf: Option<String>,
    /// Labels the runtime keeps with the container and lists again; keys
    /// start with `orchester.` (D8.5).
    pub labels: BTreeMap<String, String>,
}

/// A read-only directory at `target`, and the files in it at first
/// ([`ContainerRuntime::write_config`] replaces them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunConfig {
    pub target: String,
    pub files: BTreeMap<String, String>,
}

/// A volume a container mounts at `target`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunVolume {
    pub name: String,
    pub target: String,
    pub read_only: bool,
    /// The directory of the node to mount; `None`: one the runtime keeps
    /// for the container's replica under the volume's name.
    pub host_path: Option<String>,
    /// Its size, if it has copies on other nodes.
    pub replicated_gb: Option<u32>,
}

/// The data of a volume the runtime keeps, whether or not its container is
/// there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeVolume {
    pub id: ContainerId,
    pub name: String,
    /// When its directory last changed, in ms since the Unix epoch.
    pub modified_ms: u64,
}

/// A container the runtime holds, as it lists it (D8.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeContainer {
    pub id: ContainerId,
    pub status: ContainerStatus,
    pub labels: BTreeMap<String, String>,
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

    /// Pulls an image from a registry that asks who does, for a container of
    /// `space`.
    fn pull_private_image<'a>(
        &'a self,
        image: &'a str,
        space: &'a SpacePath,
        credentials: &'a crate::RegistryCredentials,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        let _ = (space, credentials);
        self.pull_image(image)
    }

    fn create_container<'a>(
        &'a self,
        id: &'a ContainerId,
        spec: &'a RunSpec,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn start_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    /// Asks the container to end, and kills it after `grace`.
    fn stop_container<'a>(
        &'a self,
        id: &'a ContainerId,
        grace: std::time::Duration,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    fn container_status<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<ContainerStatus, RuntimeError>>;

    fn stream_logs<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<LogStream, RuntimeError>>;

    /// Every container the runtime holds for orchester (D8.5).
    fn list_containers(&self) -> BoxFuture<'_, Result<Vec<RuntimeContainer>, RuntimeError>>;

    /// Removes a container, stopping it first if it runs; a container that
    /// is not there is no error (D8.5).
    fn delete_container<'a>(
        &'a self,
        id: &'a ContainerId,
    ) -> BoxFuture<'a, Result<(), RuntimeError>>;

    /// Writes a file of the container's [`RunConfig`], all at once.
    fn write_config<'a>(
        &'a self,
        id: &'a ContainerId,
        file: &'a str,
        contents: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        let _ = (id, file, contents);
        Box::pin(async { Ok(()) })
    }

    /// The volumes whose data the runtime keeps.
    fn list_volumes(&self) -> BoxFuture<'_, Result<Vec<RuntimeVolume>, RuntimeError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// Deletes the data of the volume `name` of a container that is not
    /// there any more.
    fn delete_volume<'a>(
        &'a self,
        id: &'a ContainerId,
        name: &'a str,
    ) -> BoxFuture<'a, Result<(), RuntimeError>> {
        Box::pin(async move {
            Err(RuntimeError::Other(format!(
                "there is no volume {name} of {}",
                id.0
            )))
        })
    }

    /// Opens a session with the container: its output, or a command in it.
    /// The socket carries [`crate::ToSession`] and [`crate::FromSession`].
    fn open_session<'a>(
        &'a self,
        id: &'a ContainerId,
        kind: &'a crate::SessionKind,
    ) -> BoxFuture<'a, Result<std::os::unix::net::UnixStream, RuntimeError>> {
        let _ = (id, kind);
        Box::pin(async {
            Err(RuntimeError::Unavailable(
                "this runtime has no sessions with containers".to_owned(),
            ))
        })
    }

    /// Runs `command` in the running container and returns its exit status
    /// (D14.4: a busy check). Runtimes that cannot fail.
    fn exec<'a>(
        &'a self,
        id: &'a ContainerId,
        command: &'a [String],
    ) -> BoxFuture<'a, Result<u32, RuntimeError>> {
        let _ = (id, command);
        Box::pin(async {
            Err(RuntimeError::Unavailable(
                "this runtime cannot run commands in containers".to_owned(),
            ))
        })
    }
}
