//! The helper's containerd client: the calls S3 found
//! (docs/findings/S3.md), in the namespace of each container's space.

use crate::oci::{self, ImageConfig};
use crate::protocol::{HelperContainer, HelperContainerId, HelperContainerSpec, HelperMounts};
use crate::rootfs::Rootfs;
use anyhow::{Context, bail};
use containerd_client::{
    services::v1::{
        CloseIoRequest, Container, CreateContainerRequest, CreateTaskRequest,
        DeleteContainerRequest, DeleteProcessRequest, DeleteTaskRequest, ExecProcessRequest,
        GetContainerRequest, GetImageRequest, GetRequest, KillRequest, ListContainersRequest,
        ListNamespacesRequest, PauseTaskRequest, ReadContentRequest, ResizePtyRequest,
        ResumeTaskRequest, StartRequest, StreamInit, TransferOptions, TransferRequest, WaitRequest,
        container::Runtime,
        containers_client::ContainersClient,
        content_client::ContentClient,
        images_client::ImagesClient,
        namespaces_client::NamespacesClient,
        snapshots::{
            MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
            snapshots_client::SnapshotsClient,
        },
        streaming_client::StreamingClient,
        tasks_client::TasksClient,
        transfer_client::TransferClient,
    },
    to_any,
    tonic::{Code, Request, Status, transport::Channel},
    types::{
        Mount, Platform,
        transfer::{
            AuthRequest, AuthResponse, AuthType, ImageStore, OciRegistry, RegistryResolver,
            UnpackConfiguration,
        },
        v1::Status as TaskStatus,
    },
    with_namespace,
};
use oci_spec::image::{ImageConfiguration, ImageIndex, ImageManifest};
use oci_spec::runtime::Spec;
use prost::Message;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use types::{ContainerStatus, RegistryCredentials};

/// containerd's socket.
pub const SOCKET: &str = "/run/containerd/containerd.sock";
/// The `hosts.toml` files that say how to reach a registry (containerd 2.x
/// reads them for pulls through the transfer service; 1.7 ignores them).
const HOSTS_DIR: &str = "/etc/containerd/certs.d";
const SNAPSHOTTER: &str = "overlayfs";
/// The label that keeps containerd from collecting something nothing refers
/// to yet.
const GC_ROOT: &str = "containerd.io/gc.root";
const RUNTIME: &str = "io.containerd.runc.v2";
const SPEC_TYPE: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";
const PROCESS_TYPE: &str = "types.containerd.io/opencontainers/runtime-spec/1/Process";
/// How long an `Exec` may run before it is killed (D14.4).
const EXEC_TIMEOUT: Duration = Duration::from_secs(10);
/// Where each container's stdout and stderr go.
pub const LOG_DIR: &str = "/var/log/orchester/containers";
/// The namespace `PullImage` pulls into. Images (and their snapshots)
/// belong to a namespace, so creating a container pulls the image into its
/// space's namespace too, which reuses the blobs pulled here. No space
/// maps onto it: those namespaces start with `orchester-`.
pub const PULL_NAMESPACE: &str = "orchester";

/// Checks an `Exec` command: at least the program, at most 64 arguments of
/// 4 KiB each, no NUL bytes.
pub fn validate_exec(command: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(!command.is_empty(), "an exec needs a command");
    anyhow::ensure!(command.len() <= 64, "an exec takes at most 64 arguments");
    for arg in command {
        anyhow::ensure!(
            arg.len() <= 4096 && !arg.contains('\0'),
            "an exec argument is longer than 4 KiB or holds a NUL byte"
        );
    }
    Ok(())
}

/// An id for a command that is to run in a container.
pub fn new_exec_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // An earlier helper with the same process id may have used the same.
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!("orchester-exec-{}-{since}-{next}", std::process::id())
}

/// The named pipes of a command, by path; empty ones are not there.
#[derive(Debug, Clone, Default)]
pub struct ExecPipes {
    pub stdin: String,
    pub stdout: String,
    pub stderr: String,
}

/// A command that runs in a container.
pub struct ExecProcess {
    tasks: TasksClient<Channel>,
    id: HelperContainerId,
    namespace: String,
    container_id: String,
    exec_id: String,
}

impl ExecProcess {
    /// Waits for its end and returns its exit status.
    pub async fn wait(&self) -> anyhow::Result<u32> {
        let request = WaitRequest {
            container_id: self.container_id.clone(),
            exec_id: self.exec_id.clone(),
        };
        let waited = self
            .tasks
            .clone()
            .wait(with_namespace!(request, self.namespace))
            .await
            .map_err(|e| failed("wait for the exec in", &self.id, &e))?;
        Ok(waited.into_inner().exit_status)
    }

    pub async fn kill(&self) {
        let request = KillRequest {
            container_id: self.container_id.clone(),
            exec_id: self.exec_id.clone(),
            signal: 9,
            ..Default::default()
        };
        let _ = self
            .tasks
            .clone()
            .kill(with_namespace!(request, self.namespace))
            .await;
    }

    /// Lets it read the end of its input.
    /// Closes its input. Fails only if it ended meanwhile, which `wait`
    /// tells.
    pub async fn close_input(&self) {
        let request = CloseIoRequest {
            container_id: self.container_id.clone(),
            exec_id: self.exec_id.clone(),
            stdin: true,
        };
        let closed = self
            .tasks
            .clone()
            .close_io(with_namespace!(request, self.namespace))
            .await;
        if let Err(e) = closed {
            tracing::debug!(id = %self.id, "could not close the input of the exec: {e}");
        }
    }

    /// Resizes its terminal, like `close_input`.
    pub async fn resize(&self, size: types::TerminalSize) {
        let request = ResizePtyRequest {
            container_id: self.container_id.clone(),
            exec_id: self.exec_id.clone(),
            width: size.columns.into(),
            height: size.rows.into(),
        };
        let resized = self
            .tasks
            .clone()
            .resize_pty(with_namespace!(request, self.namespace))
            .await;
        if let Err(e) = resized {
            tracing::debug!(id = %self.id, "could not resize the terminal of the exec: {e}");
        }
    }

    /// Forgets it after its end.
    pub async fn delete(&self) {
        let request = DeleteProcessRequest {
            container_id: self.container_id.clone(),
            exec_id: self.exec_id.clone(),
        };
        let _ = self
            .tasks
            .clone()
            .delete_process(with_namespace!(request, self.namespace))
            .await;
    }
}

/// Checks a container request before any call to containerd.
pub fn validate(id: &HelperContainerId, spec: &HelperContainerSpec) -> anyhow::Result<()> {
    validate_id(id)?;
    validate_image(&spec.image)?;
    if let Some(command) = &spec.command {
        anyhow::ensure!(
            (1..=64).contains(&command.len()),
            "a command has 1 to 64 arguments"
        );
        anyhow::ensure!(
            command.iter().all(|arg| arg.len() <= 4096),
            "a command argument has at most 4096 bytes"
        );
    }
    for key in spec.env.keys() {
        let mut chars = key.chars();
        let valid = chars
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        anyhow::ensure!(valid, "{key:?} is not a valid environment variable name");
    }
    for key in spec.labels.keys() {
        anyhow::ensure!(
            key.starts_with("orchester."),
            "label {key:?} does not start with `orchester.`"
        );
    }
    Ok(())
}

/// Checks a container id: a namespace of orchester's own and a name that
/// is one segment of a space path.
pub fn validate_id(id: &HelperContainerId) -> anyhow::Result<()> {
    anyhow::ensure!(
        id.namespace().starts_with("orchester-"),
        "not an orchester namespace"
    );
    anyhow::ensure!(
        types::is_valid_segment(&id.name),
        "{:?} is not a valid container name",
        id.name
    );
    Ok(())
}

/// Checks an image reference: plain, at most 255 bytes, no whitespace.
pub fn validate_image(image: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !image.is_empty() && image.len() <= 255,
        "an image reference has 1 to 255 bytes"
    );
    anyhow::ensure!(
        image
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\'),
        "{image:?} is not a plain image reference"
    );
    Ok(())
}

/// The fully qualified form containerd's resolver needs: `busybox` →
/// `docker.io/library/busybox:latest`.
pub fn normalize_image(image: &str) -> String {
    let (first, _) = image.split_once('/').unwrap_or(("", image));
    let has_domain =
        image.contains('/') && (first.contains('.') || first.contains(':') || first == "localhost");
    let mut name = if has_domain {
        image.to_string()
    } else if image.contains('/') {
        format!("docker.io/{image}")
    } else {
        format!("docker.io/library/{image}")
    };
    let last = name.rsplit('/').next().unwrap_or("");
    if !last.contains(':') && !name.contains('@') {
        name.push_str(":latest");
    }
    name
}

/// The file a container's output goes to.
pub fn log_path(id: &HelperContainerId) -> PathBuf {
    Path::new(LOG_DIR)
        .join(id.namespace())
        .join(format!("{}.log", id.containerd_id()))
}

/// What `host` gets when it asks who pulls: the credentials if they are for
/// it, else nothing. A mirror does not learn them.
fn login(host: &str, credentials: &RegistryCredentials) -> AuthResponse {
    if types::canonical(host) != credentials.registry {
        return AuthResponse::default();
    }
    AuthResponse {
        auth_type: AuthType::Credentials.into(),
        username: credentials.username.clone(),
        secret: credentials.password.clone(),
        expire_at: None,
    }
}

fn random_id() -> anyhow::Result<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/uuid")
        .context("Could not make an id for the stream")?;
    Ok(format!("orchester-{}", id.trim()))
}

fn platform() -> Platform {
    Platform {
        os: "linux".into(),
        architecture: architecture().into(),
        ..Default::default()
    }
}

pub(crate) fn architecture() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => other,
    }
}

/// A connection to containerd.
#[derive(Clone)]
pub struct Containerd {
    channel: Channel,
}

impl Containerd {
    pub async fn connect(socket: &Path) -> anyhow::Result<Self> {
        let channel = containerd_client::connect(socket)
            .await
            .with_context(|| format!("Could not reach containerd at {}", socket.display()))?;
        Ok(Self { channel })
    }

    /// Pulls and unpacks an image into `namespace`.
    pub async fn pull(&self, namespace: &str, image: &str) -> anyhow::Result<()> {
        self.pull_with(namespace, image, String::new()).await
    }

    /// Pulls and unpacks an image into `namespace`, and logs in with
    /// `credentials` if its registry asks to.
    pub async fn pull_private(
        &self,
        namespace: &str,
        image: &str,
        credentials: &RegistryCredentials,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            types::registry_of(image) == credentials.registry,
            "the credentials for {} are not for {image}",
            credentials.registry
        );
        let stream = random_id()?;
        let answering = self
            .answer_logins(namespace, &stream, credentials.clone())
            .await?;
        let pulled = self.pull_with(namespace, image, stream).await;
        answering.abort();
        pulled
    }

    /// Opens the stream `id`, on which containerd asks for credentials
    /// while it pulls, and answers there until the task is aborted.
    async fn answer_logins(
        &self,
        namespace: &str,
        id: &str,
        credentials: RegistryCredentials,
    ) -> anyhow::Result<tokio::task::JoinHandle<()>> {
        let (answers, outgoing) = tokio::sync::mpsc::channel(4);
        answers
            .send(to_any(&StreamInit { id: id.to_owned() }))
            .await?;
        let outgoing = tokio_stream::wrappers::ReceiverStream::new(outgoing);
        let mut questions = StreamingClient::new(self.channel.clone())
            .stream(with_namespace!(outgoing, namespace))
            .await
            .map_err(|e| anyhow::anyhow!("containerd takes no credentials: {}", e.message()))?
            .into_inner();
        // The first message says that the stream is there.
        questions
            .message()
            .await?
            .context("containerd closed the stream for credentials")?;
        Ok(tokio::spawn(async move {
            while let Ok(Some(question)) = questions.message().await {
                let answer = match AuthRequest::decode(question.value.as_slice()) {
                    Ok(question) => login(&question.host, &credentials),
                    Err(_) => AuthResponse::default(),
                };
                if answers.send(to_any(&answer)).await.is_err() {
                    return;
                }
            }
        }))
    }

    async fn pull_with(
        &self,
        namespace: &str,
        image: &str,
        auth_stream: String,
    ) -> anyhow::Result<()> {
        validate_image(image)?;
        let image = normalize_image(image);
        let source = OciRegistry {
            reference: image.clone(),
            resolver: Some(RegistryResolver {
                host_dir: HOSTS_DIR.into(),
                auth_stream,
                ..Default::default()
            }),
        };
        let destination = ImageStore {
            name: image.clone(),
            platforms: vec![platform()],
            unpacks: vec![UnpackConfiguration {
                platform: Some(platform()),
                snapshotter: SNAPSHOTTER.into(),
            }],
            ..Default::default()
        };
        let request = TransferRequest {
            source: Some(to_any(&source)),
            destination: Some(to_any(&destination)),
            options: Some(TransferOptions::default()),
        };
        TransferClient::new(self.channel.clone())
            .transfer(with_namespace!(request, namespace))
            .await
            .map_err(|e| anyhow::anyhow!("Could not pull {image}: {}", e.message()))?;
        Ok(())
    }

    /// Creates the container: its snapshot on top of the image (pulled into
    /// the space's namespace first, if it is not there yet) and its runtime
    /// spec. `host_paths` are the directories of the node it may mount.
    pub async fn create(
        &self,
        id: &HelperContainerId,
        spec: &HelperContainerSpec,
        mounts: &HelperMounts,
        host_paths: &Arc<Vec<PathBuf>>,
    ) -> anyhow::Result<()> {
        validate(id, spec)?;
        crate::volumes::validate(mounts)?;
        let namespace = id.namespace();
        if spec.network {
            let netns = oci::netns_path(id);
            anyhow::ensure!(
                netns.exists(),
                "no network for {id}; send ContainerNetwork first"
            );
        }
        let image = normalize_image(&spec.image);
        let labels = spec.labels.clone();
        // The space's namespace may hold what a tag such as `latest` named
        // some time ago; `PullImage` just brought what it names now.
        let pulled = self.image_target(PULL_NAMESPACE, &image).await?;
        let known = self.image_target(&namespace, &image).await?;
        if known.is_some() && pulled.is_some() && known != pulled {
            self.pull(&namespace, &image).await?;
        }
        let config = match self.image_config(&namespace, &image).await? {
            Some(config) => config,
            None => {
                self.pull(&namespace, &image).await?;
                self.image_config(&namespace, &image)
                    .await?
                    .with_context(|| format!("{image} is missing after its pull"))?
            }
        };
        if let Some(resolv_conf) = &spec.resolv_conf {
            let path = oci::resolv_conf_path(id);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, resolv_conf)?;
        }

        let key = id.containerd_id();
        let parent = chain_id(config.rootfs().diff_ids())?;
        let rootfs = self.prepare_snapshot(id, parent).await?;
        let made = async {
            let image_config = ImageConfig::from_oci(&config);
            let (id, spec, mounts) = (id.clone(), spec.clone(), mounts.clone());
            let host_paths = Arc::clone(host_paths);
            let runtime_spec = tokio::task::spawn_blocking(move || {
                let rootfs = Rootfs::mount(&rootfs, &id.hash())?;
                let user = rootfs.user(image_config.user.as_deref())?;
                let mounts = crate::volumes::prepare(&id, &mounts, &rootfs, &user, &host_paths)?;
                oci::runtime_spec(&id, &spec, &image_config, &user, mounts)
            })
            .await??;
            self.create_record(&namespace, &key, image, labels, &runtime_spec)
                .await
        }
        .await;
        if made.is_err() {
            // Leave nothing behind.
            let _ = self.remove_snapshot(&namespace, &key).await;
        }
        made.with_context(|| format!("Could not create {id}"))
    }

    /// Prepares the container's own layer on top of its image's, and
    /// returns how to mount both.
    async fn prepare_snapshot(
        &self,
        id: &HelperContainerId,
        parent: String,
    ) -> anyhow::Result<Vec<Mount>> {
        let namespace = id.namespace();
        let prepare = || PrepareSnapshotRequest {
            snapshotter: SNAPSHOTTER.into(),
            key: id.containerd_id(),
            parent: parent.clone(),
            // Until the container refers to it, containerd's garbage
            // collection would take it for rubbish.
            labels: [(GC_ROOT.to_owned(), "orchester".to_owned())].into(),
        };
        let mut snapshots = SnapshotsClient::new(self.channel.clone());
        let mut prepared = snapshots
            .prepare(with_namespace!(prepare(), namespace))
            .await;
        if prepared
            .as_ref()
            .is_err_and(|e| e.code() == Code::AlreadyExists)
            && !self.exists(id).await?
        {
            // Of a helper that was killed before it made the container.
            self.remove_snapshot(&namespace, &id.containerd_id())
                .await?;
            prepared = snapshots
                .prepare(with_namespace!(prepare(), namespace))
                .await;
        }
        Ok(prepared
            .map_err(|e| failed("prepare the snapshot of", id, &e))?
            .into_inner()
            .mounts)
    }

    /// Writes containerd's record of a container whose snapshot is there.
    async fn create_record(
        &self,
        namespace: &str,
        key: &str,
        image: String,
        labels: BTreeMap<String, String>,
        runtime_spec: &Spec,
    ) -> anyhow::Result<()> {
        let container = Container {
            id: key.to_owned(),
            image,
            labels: labels.into_iter().collect(),
            runtime: Some(Runtime {
                name: RUNTIME.into(),
                options: None,
            }),
            spec: Some(prost_types::Any {
                type_url: SPEC_TYPE.into(),
                value: serde_json::to_vec(runtime_spec)?,
            }),
            snapshotter: SNAPSHOTTER.into(),
            snapshot_key: key.to_owned(),
            ..Default::default()
        };
        ContainersClient::new(self.channel.clone())
            .create(with_namespace!(
                CreateContainerRequest {
                    container: Some(container)
                },
                namespace
            ))
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.message()))?;
        Ok(())
    }

    /// Whether containerd has a record of the container.
    pub async fn exists(&self, id: &HelperContainerId) -> anyhow::Result<bool> {
        let got = ContainersClient::new(self.channel.clone())
            .get(with_namespace!(
                GetContainerRequest {
                    id: id.containerd_id()
                },
                id.namespace()
            ))
            .await;
        match got {
            Ok(_) => Ok(true),
            Err(e) if e.code() == Code::NotFound => Ok(false),
            Err(e) => Err(failed("look up", id, &e)),
        }
    }

    /// Starts the container's task, replacing a stopped one.
    pub async fn start(&self, id: &HelperContainerId) -> anyhow::Result<()> {
        validate_id(id)?;
        let namespace = id.namespace();
        let key = id.containerd_id();
        let mut tasks = TasksClient::new(self.channel.clone());
        match self.task(id).await? {
            Some((TaskStatus::Running | TaskStatus::Paused | TaskStatus::Pausing, _)) => {
                bail!("{id} is already running")
            }
            // A task that exited, or one created but never started.
            Some(_) => {
                self.stop(id, Duration::ZERO).await?;
                self.delete_task(id).await?;
            }
            None => {}
        }

        let mounts = SnapshotsClient::new(self.channel.clone())
            .mounts(with_namespace!(
                MountsRequest {
                    snapshotter: SNAPSHOTTER.into(),
                    key: key.clone(),
                },
                namespace
            ))
            .await
            .map_err(|e| failed("find the snapshot of", id, &e))?
            .into_inner()
            .mounts;
        let log = log_path(id);
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir)?;
            // Container output can hold secrets: root only.
            std::fs::set_permissions(LOG_DIR, std::fs::Permissions::from_mode(0o700))?;
        }
        let uri = format!("file://{}", log.display());
        let create = CreateTaskRequest {
            container_id: key.clone(),
            rootfs: mounts,
            stdout: uri.clone(),
            stderr: uri,
            ..Default::default()
        };
        tasks
            .create(with_namespace!(create, namespace))
            .await
            .map_err(|e| failed("create the task of", id, &e))?;
        tasks
            .start(with_namespace!(
                StartRequest {
                    container_id: key,
                    ..Default::default()
                },
                namespace
            ))
            .await
            .map_err(|e| failed("start", id, &e))?;
        Ok(())
    }

    /// Stops every process of the container where it is. Returns whether
    /// there was one that ran.
    pub async fn pause(&self, id: &HelperContainerId) -> anyhow::Result<bool> {
        validate_id(id)?;
        if !matches!(self.task(id).await?, Some((TaskStatus::Running, _))) {
            return Ok(false);
        }
        let request = PauseTaskRequest {
            container_id: id.containerd_id(),
        };
        TasksClient::new(self.channel.clone())
            .pause(with_namespace!(request, id.namespace()))
            .await
            .map_err(|e| failed("pause", id, &e))?;
        Ok(true)
    }

    /// Lets a paused container go on.
    pub async fn resume(&self, id: &HelperContainerId) -> anyhow::Result<()> {
        let request = ResumeTaskRequest {
            container_id: id.containerd_id(),
        };
        TasksClient::new(self.channel.clone())
            .resume(with_namespace!(request, id.namespace()))
            .await
            .map_err(|e| failed("resume", id, &e))?;
        Ok(())
    }

    /// Lets every container go on that a helper paused and then did not get
    /// to resume.
    pub async fn resume_all(&self) -> anyhow::Result<()> {
        for container in self.list().await? {
            if let Some((TaskStatus::Paused, _)) = self.task(&container.id).await? {
                tracing::warn!("{} was left paused", container.id);
                self.resume(&container.id).await?;
            }
        }
        Ok(())
    }

    /// Stops the container's task: SIGTERM, then SIGKILL after `timeout`.
    /// Nothing to do if it has no running task.
    pub async fn stop(&self, id: &HelperContainerId, timeout: Duration) -> anyhow::Result<()> {
        validate_id(id)?;
        match self.task(id).await? {
            Some((TaskStatus::Stopped, _)) | None => return Ok(()),
            Some(_) => {}
        }
        let namespace = id.namespace();
        let key = id.containerd_id();
        // Wait first, so the exit cannot slip by between kill and wait.
        let mut waiter = TasksClient::new(self.channel.clone());
        let wait_request = WaitRequest {
            container_id: key.clone(),
            ..Default::default()
        };
        let wait_namespace = namespace.clone();
        let mut wait = tokio::spawn(async move {
            waiter
                .wait(with_namespace!(wait_request, wait_namespace))
                .await
                .map(|response| response.into_inner().exit_status)
        });
        let mut tasks = TasksClient::new(self.channel.clone());
        let kill = |signal: u32| KillRequest {
            container_id: key.clone(),
            signal,
            all: signal == 9,
            ..Default::default()
        };
        tasks
            .kill(with_namespace!(kill(15), namespace))
            .await
            .map_err(|e| failed("send SIGTERM to", id, &e))?;
        if tokio::time::timeout(timeout, &mut wait).await.is_ok() {
            return Ok(());
        }
        tasks
            .kill(with_namespace!(kill(9), namespace))
            .await
            .map_err(|e| failed("send SIGKILL to", id, &e))?;
        tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .with_context(|| format!("{id} did not stop after SIGKILL"))?
            .context("waiting for the task")?
            .map_err(|e| failed("wait for", id, &e))?;
        Ok(())
    }

    /// Deletes the container: its task (killed if it still runs), the
    /// container, its snapshot, its files, its log and its resolv.conf. The
    /// data of its volumes stays.
    pub async fn delete(&self, id: &HelperContainerId) -> anyhow::Result<()> {
        validate_id(id)?;
        let namespace = id.namespace();
        let key = id.containerd_id();
        if let Some((status, _)) = self.task(id).await? {
            if status != TaskStatus::Stopped {
                self.stop(id, Duration::ZERO).await?;
            }
            self.delete_task(id).await?;
        }
        let deleted = ContainersClient::new(self.channel.clone())
            .delete(with_namespace!(
                DeleteContainerRequest { id: key.clone() },
                namespace
            ))
            .await;
        match deleted {
            Ok(_) => {}
            Err(e) if e.code() == Code::NotFound => {}
            Err(e) => return Err(failed("delete", id, &e)),
        }
        self.remove_snapshot(&namespace, &key).await?;
        crate::volumes::forget_files(id)?;
        let log = log_path(id);
        for file in [crate::logs::rotated(&log), log, oci::resolv_conf_path(id)] {
            match std::fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Every container in a namespace of orchester's (`orchester-…`), with
    /// its status and labels (D8.5). Containers whose id the helper did not
    /// make are left out.
    pub async fn list(&self) -> anyhow::Result<Vec<HelperContainer>> {
        let namespaces = NamespacesClient::new(self.channel.clone())
            .list(ListNamespacesRequest::default())
            .await
            .context("Could not list containerd's namespaces")?
            .into_inner()
            .namespaces;
        let mut listed = Vec::new();
        for namespace in namespaces {
            if !namespace.name.starts_with("orchester-") {
                continue;
            }
            let containers = ContainersClient::new(self.channel.clone())
                .list(with_namespace!(
                    ListContainersRequest::default(),
                    namespace.name
                ))
                .await
                .with_context(|| format!("Could not list the containers of {}", namespace.name))?
                .into_inner()
                .containers;
            for container in containers {
                let Some(id) = HelperContainerId::from_containerd(&namespace.name, &container.id)
                else {
                    continue;
                };
                let status = match self.status(&id).await {
                    Ok(status) => status,
                    // Deleted since it was listed.
                    Err(_) => continue,
                };
                listed.push(HelperContainer {
                    id,
                    status,
                    labels: container.labels.into_iter().collect(),
                });
            }
        }
        listed.sort_by_key(|container| container.id.to_string());
        Ok(listed)
    }

    /// The container's state: `Running` while its task runs, `Stopped` when
    /// it exited with 0 or has no task, `Failed` after another exit status.
    pub async fn status(&self, id: &HelperContainerId) -> anyhow::Result<ContainerStatus> {
        validate_id(id)?;
        if !self.exists(id).await? {
            bail!("There is no container {id}");
        }
        Ok(match self.task(id).await? {
            None | Some((TaskStatus::Created, _)) => ContainerStatus::Stopped,
            Some((TaskStatus::Running | TaskStatus::Pausing | TaskStatus::Paused, _)) => {
                ContainerStatus::Running
            }
            Some((TaskStatus::Stopped, 0)) => ContainerStatus::Stopped,
            Some((TaskStatus::Stopped, _)) => ContainerStatus::Failed,
            Some((TaskStatus::Unknown, _)) => ContainerStatus::Unknown,
        })
    }

    /// Runs `command` in the container's running task, as the container's
    /// own process does (user, environment, working directory), without
    /// input or output, and returns its exit status (D14.4). A command that
    /// runs longer than 10 s is killed and fails.
    pub async fn exec(&self, id: &HelperContainerId, command: &[String]) -> anyhow::Result<u32> {
        let process = self
            .start_exec(id, &new_exec_id(), command, None, &ExecPipes::default())
            .await?;
        let ran = match tokio::time::timeout(EXEC_TIMEOUT, process.wait()).await {
            Ok(code) => code,
            Err(_) => {
                process.kill().await;
                Err(anyhow::anyhow!("the command in {id} ran longer than 10 s"))
            }
        };
        process.delete().await;
        ran
    }

    /// Starts `command` in the container's running task, as the container's
    /// own process does. Its input and output go over the named pipes.
    pub async fn start_exec(
        &self,
        id: &HelperContainerId,
        exec_id: &str,
        command: &[String],
        terminal: Option<&types::Terminal>,
        pipes: &ExecPipes,
    ) -> anyhow::Result<ExecProcess> {
        validate_id(id)?;
        validate_exec(command)?;
        let namespace = id.namespace();
        let key = id.containerd_id();
        let container = ContainersClient::new(self.channel.clone())
            .get(with_namespace!(
                GetContainerRequest { id: key.clone() },
                namespace
            ))
            .await
            .map_err(|e| failed("find", id, &e))?
            .into_inner()
            .container
            .with_context(|| format!("containerd returned no container for {id}"))?;
        let spec: serde_json::Value = serde_json::from_slice(
            &container
                .spec
                .with_context(|| format!("{id} has no runtime spec"))?
                .value,
        )?;
        let mut process = spec
            .get("process")
            .cloned()
            .with_context(|| format!("the runtime spec of {id} has no process"))?;
        process["args"] = serde_json::json!(command);
        process["terminal"] = serde_json::json!(terminal.is_some());
        if let Some(terminal) = terminal {
            process["consoleSize"] = serde_json::json!({
                "height": terminal.size.rows,
                "width": terminal.size.columns,
            });
            if let Some(env) = process["env"].as_array_mut() {
                let has_term = |var: &serde_json::Value| {
                    var.as_str().is_some_and(|var| var.starts_with("TERM="))
                };
                env.retain(|var| !has_term(var));
                env.push(format!("TERM={}", terminal.name).into());
            }
        }
        let running = ExecProcess {
            tasks: TasksClient::new(self.channel.clone()),
            id: id.clone(),
            namespace: namespace.clone(),
            container_id: key.clone(),
            exec_id: exec_id.to_owned(),
        };
        let mut tasks = running.tasks.clone();
        tasks
            .exec(with_namespace!(
                ExecProcessRequest {
                    container_id: key.clone(),
                    spec: Some(prost_types::Any {
                        type_url: PROCESS_TYPE.into(),
                        value: serde_json::to_vec(&process)?,
                    }),
                    exec_id: exec_id.to_owned(),
                    stdin: pipes.stdin.clone(),
                    stdout: pipes.stdout.clone(),
                    stderr: pipes.stderr.clone(),
                    terminal: terminal.is_some(),
                },
                namespace
            ))
            .await
            .map_err(|e| failed("exec in", id, &e))?;
        let started = tasks
            .start(with_namespace!(
                StartRequest {
                    container_id: key,
                    exec_id: exec_id.to_owned(),
                },
                namespace
            ))
            .await;
        if let Err(e) = started {
            running.delete().await;
            return Err(failed("start the exec in", id, &e));
        }
        if let Some(terminal) = terminal {
            running.resize(terminal.size).await;
        }
        Ok(running)
    }

    /// The task's status and exit status, if the container has a task.
    async fn task(&self, id: &HelperContainerId) -> anyhow::Result<Option<(TaskStatus, u32)>> {
        let got = TasksClient::new(self.channel.clone())
            .get(with_namespace!(
                GetRequest {
                    container_id: id.containerd_id(),
                    ..Default::default()
                },
                id.namespace()
            ))
            .await;
        match got {
            Ok(response) => {
                let process = response
                    .into_inner()
                    .process
                    .context("containerd returned a task without a process")?;
                let status = TaskStatus::try_from(process.status).unwrap_or(TaskStatus::Unknown);
                Ok(Some((status, process.exit_status)))
            }
            Err(e) if e.code() == Code::NotFound => Ok(None),
            Err(e) => Err(failed("look up the task of", id, &e)),
        }
    }

    async fn delete_task(&self, id: &HelperContainerId) -> anyhow::Result<()> {
        let deleted = TasksClient::new(self.channel.clone())
            .delete(with_namespace!(
                DeleteTaskRequest {
                    container_id: id.containerd_id()
                },
                id.namespace()
            ))
            .await;
        match deleted {
            Ok(_) => Ok(()),
            Err(e) if e.code() == Code::NotFound => Ok(()),
            Err(e) => Err(failed("delete the task of", id, &e)),
        }
    }

    async fn remove_snapshot(&self, namespace: &str, key: &str) -> anyhow::Result<()> {
        let removed = SnapshotsClient::new(self.channel.clone())
            .remove(with_namespace!(
                RemoveSnapshotRequest {
                    snapshotter: SNAPSHOTTER.into(),
                    key: key.into(),
                },
                namespace
            ))
            .await;
        match removed {
            Ok(_) => Ok(()),
            Err(e) if e.code() == Code::NotFound => Ok(()),
            Err(e) => bail!("Could not remove the snapshot {key}: {}", e.message()),
        }
    }

    /// The digest an image reference stands for in `namespace`, `None` if
    /// the image is not there.
    async fn image_target(&self, namespace: &str, image: &str) -> anyhow::Result<Option<String>> {
        let got = ImagesClient::new(self.channel.clone())
            .get(with_namespace!(
                GetImageRequest { name: image.into() },
                namespace
            ))
            .await;
        let record = match got {
            Ok(response) => response
                .into_inner()
                .image
                .context("containerd returned no image")?,
            Err(e) if e.code() == Code::NotFound => return Ok(None),
            Err(e) => bail!("Could not look up {image}: {}", e.message()),
        };
        let target = record.target.context("image without a target")?;
        Ok(Some(target.digest))
    }

    /// The config of a pulled image: image record → (index →) manifest →
    /// config blob. `None` if the image is not in the namespace.
    async fn image_config(
        &self,
        namespace: &str,
        image: &str,
    ) -> anyhow::Result<Option<ImageConfiguration>> {
        let Some(mut manifest_digest) = self.image_target(namespace, image).await? else {
            return Ok(None);
        };
        let blob = self.read_blob(namespace, &manifest_digest).await?;
        let value: serde_json::Value = serde_json::from_slice(&blob)?;
        let blob = if value.get("manifests").is_some() {
            let index: ImageIndex = serde_json::from_value(value)?;
            let entry = index
                .manifests()
                .iter()
                .find(|m| {
                    m.platform().as_ref().is_some_and(|p| {
                        p.os().to_string() == "linux"
                            && p.architecture().to_string() == architecture()
                    })
                })
                .with_context(|| format!("{image} has no manifest for linux/{}", architecture()))?;
            manifest_digest = entry.digest().to_string();
            self.read_blob(namespace, &manifest_digest).await?
        } else {
            blob
        };
        let manifest: ImageManifest = serde_json::from_slice(&blob)?;
        let config = self
            .read_blob(namespace, manifest.config().digest().as_ref())
            .await?;
        Ok(Some(serde_json::from_slice(&config)?))
    }

    async fn read_blob(&self, namespace: &str, digest: &str) -> anyhow::Result<Vec<u8>> {
        let mut stream = ContentClient::new(self.channel.clone())
            .read(with_namespace!(
                ReadContentRequest {
                    digest: digest.into(),
                    ..Default::default()
                },
                namespace
            ))
            .await
            .map_err(|e| anyhow::anyhow!("Could not read {digest}: {}", e.message()))?
            .into_inner();
        let mut data = Vec::new();
        while let Some(chunk) = stream.message().await? {
            data.extend_from_slice(&chunk.data);
            anyhow::ensure!(data.len() <= 4 << 20, "{digest} is larger than 4 MiB");
        }
        Ok(data)
    }
}

fn failed(what: &str, id: &HelperContainerId, status: &Status) -> anyhow::Error {
    anyhow::anyhow!("Could not {what} {id}: {}", status.message())
}

/// The snapshot an unpacked image's top layer has: the identity chain of
/// its layers' uncompressed digests.
fn chain_id(diff_ids: &[String]) -> anyhow::Result<String> {
    let (first, rest) = diff_ids.split_first().context("an image without layers")?;
    Ok(rest.iter().fold(first.clone(), |chain, diff_id| {
        format!("sha256:{:x}", Sha256::digest(format!("{chain} {diff_id}")))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> HelperContainerId {
        HelperContainerId {
            space: "my-app".parse().unwrap(),
            name: "web".into(),
            replica: 0,
        }
    }

    fn spec() -> HelperContainerSpec {
        HelperContainerSpec {
            image: "registry:5000/orchester-test:1".into(),
            ..Default::default()
        }
    }

    #[test]
    fn refuses_an_invalid_image_or_env_key() {
        assert!(validate(&id(), &spec()).is_ok());

        for image in ["", "busybox latest", "a\nb", &"a".repeat(256)] {
            let spec = HelperContainerSpec {
                image: image.into(),
                ..spec()
            };
            assert!(validate(&id(), &spec).is_err(), "accepted image {image:?}");
            assert!(validate_image(image).is_err());
        }
        for key in ["", "1A", "A-B", "A B", "A=B", "Ä"] {
            let spec = HelperContainerSpec {
                env: BTreeMap::from([(key.to_string(), "x".to_string())]),
                ..spec()
            };
            assert!(validate(&id(), &spec).is_err(), "accepted env key {key:?}");
        }
        for command in [vec![], vec!["x".to_string(); 65], vec!["x".repeat(4097)]] {
            let spec = HelperContainerSpec {
                command: Some(command),
                ..spec()
            };
            assert!(validate(&id(), &spec).is_err());
        }
        let spec = HelperContainerSpec {
            labels: BTreeMap::from([("io.containerd.x".to_string(), "y".to_string())]),
            ..spec()
        };
        assert!(
            validate(&id(), &spec).is_err(),
            "accepted a label outside orchester."
        );
        let bad_name = HelperContainerId {
            name: "../x".into(),
            ..id()
        };
        assert!(validate(&bad_name, &self::spec()).is_err());
    }

    #[test]
    fn an_exec_needs_a_short_command() {
        assert!(validate_exec(&["pgrep".into(), "rsync".into()]).is_ok());
        assert!(validate_exec(&[]).is_err());
        assert!(validate_exec(&vec!["x".to_owned(); 65]).is_err());
        assert!(validate_exec(&["a\0b".into()]).is_err());
        assert!(validate_exec(&["x".repeat(4097)]).is_err());
    }

    #[test]
    fn short_image_names_are_qualified() {
        assert_eq!(
            normalize_image("busybox"),
            "docker.io/library/busybox:latest"
        );
        assert_eq!(
            normalize_image("bitnami/redis:7"),
            "docker.io/bitnami/redis:7"
        );
        assert_eq!(
            normalize_image("registry:5000/orchester-test:1"),
            "registry:5000/orchester-test:1"
        );
        assert_eq!(normalize_image("ghcr.io/a/b"), "ghcr.io/a/b:latest");
        assert_eq!(
            normalize_image("localhost/x@sha256:00"),
            "localhost/x@sha256:00"
        );
    }

    #[test]
    fn credentials_go_only_to_the_registry_they_are_for() {
        let credentials = |registry: &str| RegistryCredentials {
            registry: registry.into(),
            username: "me".into(),
            password: "hush".into(),
        };
        let gets = |host: &str, registry: &str| login(host, &credentials(registry)).secret;

        assert_eq!(gets("ghcr.io", "ghcr.io"), "hush");
        assert_eq!(gets("registry-1.docker.io", "docker.io"), "hush");
        assert_eq!(gets("mirror.example", "ghcr.io"), "");
    }

    #[test]
    fn the_chain_id_chains_the_diff_ids() {
        assert_eq!(chain_id(&["sha256:a".into()]).unwrap(), "sha256:a");
        let two = chain_id(&["sha256:a".into(), "sha256:b".into()]).unwrap();
        assert_eq!(
            two,
            format!("sha256:{:x}", Sha256::digest("sha256:a sha256:b"))
        );
        assert!(chain_id(&[]).is_err());
    }
}
