//! Spike S3: containerd-client 0.9 against containerd 2.x and 1.7.
//!
//! `spike-s3 <socket> <image>` runs every step of the questions in
//! orchester.md#s3 against the containerd listening on `<socket>` and prints
//! what it saw. It expects to run as root next to containerd (see docker/).

use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use containerd_client::{
    services::v1::{
        Container, CreateContainerRequest, CreateTaskRequest, DeleteContainerRequest,
        DeleteTaskRequest, GetImageRequest, GetRequest, KillRequest, ReadContentRequest,
        StartRequest, TransferOptions, TransferRequest, WaitRequest,
        container::Runtime,
        containers_client::ContainersClient,
        content_client::ContentClient,
        images_client::ImagesClient,
        snapshots::{
            PrepareSnapshotRequest, RemoveSnapshotRequest, snapshots_client::SnapshotsClient,
        },
        tasks_client::TasksClient,
        transfer_client::TransferClient,
        version_client::VersionClient,
    },
    to_any,
    tonic::{Code, Request, transport::Channel},
    types::{
        Mount, Platform,
        transfer::{ImageStore, OciRegistry, RegistryResolver, UnpackConfiguration},
        v1::Status,
    },
    with_namespace,
};
use oci_spec::{
    image::{ImageConfiguration, ImageIndex, ImageManifest, MediaType},
    runtime::{
        LinuxCpuBuilder, LinuxMemoryBuilder, LinuxNamespace, LinuxNamespaceBuilder,
        LinuxNamespaceType, LinuxResourcesBuilder, Spec,
    },
};
use sha2::{Digest, Sha256};

const SNAPSHOTTER: &str = "overlayfs";
const NAMESPACE: &str = "orchester-spike.s3";

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let [_, socket, image] = &args[..] else {
        bail!("usage: spike-s3 <containerd socket> <image>");
    };
    let channel = containerd_client::connect(socket)
        .await
        .context("connect")?;

    // Q1: which containerd answers.
    let version = VersionClient::new(channel.clone())
        .version(())
        .await?
        .into_inner();
    println!("Q1: containerd {} ({})", version.version, version.revision);

    // Q2: pull through the transfer service, unpacked for this platform.
    let started = Instant::now();
    pull(&channel, image).await?;
    println!("Q2: pulled and unpacked {image} in {:?}", started.elapsed());
    let config = image_config(&channel, image).await?;
    let chain_id = chain_id(config.rootfs().diff_ids());
    println!(
        "Q2: image config: entrypoint {:?}, cmd {:?}, env {:?}, chain id {chain_id}",
        config
            .config()
            .as_ref()
            .and_then(|c| c.entrypoint().clone()),
        config.config().as_ref().and_then(|c| c.cmd().clone()),
        config.config().as_ref().and_then(|c| c.env().clone()),
    );

    // Q2: a container that stops on SIGTERM, with a memory and CPU limit.
    let log_dir = Path::new("/var/log/spike-s3");
    std::fs::create_dir_all(log_dir)?;
    let polite = Run {
        id: "polite-0",
        args: vec![
            "busybox".into(),
            "sh".into(),
            "-c".into(),
            "trap 'echo got TERM; exit 3' TERM; echo to stdout; echo to stderr >&2; while true; do sleep 0.1; done".into(),
        ],
        netns: None,
        memory_mb: Some(64),
        cpu_millicores: Some(250),
    };
    run_and_stop(&channel, image, &config, &chain_id, log_dir, &polite).await?;

    // Q2: the image's own command (busybox httpd as pid 1 ignores SIGTERM):
    // stopped by SIGKILL after the timeout.
    let stubborn = Run {
        id: "stubborn-0",
        args: process_args(&config, None),
        netns: None,
        memory_mb: None,
        cpu_millicores: None,
    };
    run_and_stop(&channel, image, &config, &chain_id, log_dir, &stubborn).await?;

    // Q3: a container in a network namespace made beforehand
    // (`ip netns add spike-s3` in the entrypoint).
    let in_netns = Run {
        id: "netns-0",
        args: vec![
            "busybox".into(),
            "sh".into(),
            "-c".into(),
            "busybox ip -o link; exec busybox httpd -f -p 8080".into(),
        ],
        netns: Some("/run/netns/spike-s3".into()),
        memory_mb: None,
        cpu_millicores: None,
    };
    run_and_stop(&channel, image, &config, &chain_id, log_dir, &in_netns).await?;

    println!("Q4: all steps passed");
    Ok(())
}

struct Run {
    id: &'static str,
    args: Vec<String>,
    netns: Option<String>,
    memory_mb: Option<u64>,
    cpu_millicores: Option<u32>,
}

async fn pull(channel: &Channel, image: &str) -> Result<()> {
    let platform = Platform {
        os: "linux".into(),
        architecture: match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        }
        .into(),
        ..Default::default()
    };
    let source = OciRegistry {
        reference: image.into(),
        resolver: Some(RegistryResolver {
            // Where `hosts.toml` files say how to reach a registry (here:
            // plain HTTP to registry:5000). Without it the transfer service
            // only speaks HTTPS.
            host_dir: std::env::var("HOST_DIR").unwrap_or_default(),
            // containerd 1.7 ignores host_dir in the transfer service.
            default_scheme: std::env::var("DEFAULT_SCHEME").unwrap_or_default(),
            ..Default::default()
        }),
    };
    let destination = ImageStore {
        name: image.into(),
        platforms: vec![platform.clone()],
        unpacks: vec![UnpackConfiguration {
            platform: Some(platform),
            snapshotter: SNAPSHOTTER.into(),
        }],
        ..Default::default()
    };
    let request = TransferRequest {
        source: Some(to_any(&source)),
        destination: Some(to_any(&destination)),
        options: Some(TransferOptions::default()),
    };
    TransferClient::new(channel.clone())
        .transfer(with_namespace!(request, NAMESPACE))
        .await
        .context("transfer (pull)")?;
    Ok(())
}

async fn read_blob(channel: &Channel, digest: &str) -> Result<Vec<u8>> {
    let request = ReadContentRequest {
        digest: digest.into(),
        ..Default::default()
    };
    let mut stream = ContentClient::new(channel.clone())
        .read(with_namespace!(request, NAMESPACE))
        .await
        .with_context(|| format!("read {digest}"))?
        .into_inner();
    let mut data = Vec::new();
    while let Some(chunk) = stream.message().await? {
        data.extend_from_slice(&chunk.data);
    }
    Ok(data)
}

/// The image's config: image record → (index →) manifest → config blob.
async fn image_config(channel: &Channel, image: &str) -> Result<ImageConfiguration> {
    let request = GetImageRequest { name: image.into() };
    let record = ImagesClient::new(channel.clone())
        .get(with_namespace!(request, NAMESPACE))
        .await?
        .into_inner()
        .image
        .context("no image")?;
    let target = record.target.context("image without target")?;
    let mut manifest_digest = target.digest.clone();
    if target.media_type == MediaType::ImageIndex.to_string()
        || target.media_type == "application/vnd.docker.distribution.manifest.list.v2+json"
    {
        let index: ImageIndex = serde_json::from_slice(&read_blob(channel, &target.digest).await?)?;
        let arch = if cfg!(target_arch = "x86_64") {
            "amd64"
        } else {
            "arm64"
        };
        let entry = index
            .manifests()
            .iter()
            .find(|m| {
                m.platform().as_ref().is_some_and(|p| {
                    p.os().to_string() == "linux" && p.architecture().to_string() == arch
                })
            })
            .context("no manifest for this platform")?;
        manifest_digest = entry.digest().to_string();
    }
    let manifest: ImageManifest =
        serde_json::from_slice(&read_blob(channel, &manifest_digest).await?)?;
    let config = read_blob(channel, &manifest.config().digest().to_string()).await?;
    Ok(serde_json::from_slice(&config)?)
}

/// The snapshot an unpacked image's top layer has: the identity chain of its
/// layers' uncompressed digests.
fn chain_id(diff_ids: &[String]) -> String {
    let mut chain = diff_ids[0].clone();
    for diff_id in &diff_ids[1..] {
        chain = format!("sha256:{:x}", Sha256::digest(format!("{chain} {diff_id}")));
    }
    chain
}

fn process_args(config: &ImageConfiguration, command: Option<&[String]>) -> Vec<String> {
    if let Some(command) = command {
        return command.to_vec();
    }
    let c = config.config().as_ref();
    let mut args = c.and_then(|c| c.entrypoint().clone()).unwrap_or_default();
    args.extend(c.and_then(|c| c.cmd().clone()).unwrap_or_default());
    args
}

fn runtime_spec(config: &ImageConfiguration, run: &Run) -> Result<Spec> {
    let mut spec = Spec::default();
    spec.set_hostname(Some(run.id.into()));
    let mut process = spec.process().clone().unwrap();
    process.set_args(Some(run.args.clone()));
    let mut env = config
        .config()
        .as_ref()
        .and_then(|c| c.env().clone())
        .unwrap_or_else(|| {
            vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()]
        });
    env.push(format!("SPIKE_ID={}", run.id));
    process.set_env(Some(env));
    process.set_no_new_privileges(Some(true));
    spec.set_process(Some(process));
    let mut root = spec.root().clone().unwrap();
    root.set_readonly(Some(false));
    spec.set_root(Some(root));

    let mut linux = spec.linux().clone().unwrap();
    linux.set_cgroups_path(Some(format!("/{NAMESPACE}/{}", run.id).into()));
    let namespaces: Vec<LinuxNamespace> = linux
        .namespaces()
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|ns| match (&run.netns, ns.typ()) {
            (Some(path), LinuxNamespaceType::Network) => LinuxNamespaceBuilder::default()
                .typ(LinuxNamespaceType::Network)
                .path(path)
                .build()
                .unwrap(),
            _ => ns,
        })
        .collect();
    linux.set_namespaces(Some(namespaces));
    let mut resources = LinuxResourcesBuilder::default();
    if let Some(mb) = run.memory_mb {
        resources = resources.memory(
            LinuxMemoryBuilder::default()
                .limit((mb << 20) as i64)
                .build()?,
        );
    }
    if let Some(milli) = run.cpu_millicores {
        resources = resources.cpu(
            LinuxCpuBuilder::default()
                .quota(milli as i64 * 100)
                .period(100_000u64)
                .build()?,
        );
    }
    linux.set_resources(Some(resources.build()?));
    spec.set_linux(Some(linux));
    Ok(spec)
}

async fn run_and_stop(
    channel: &Channel,
    image: &str,
    config: &ImageConfiguration,
    chain_id: &str,
    log_dir: &Path,
    run: &Run,
) -> Result<()> {
    let id = run.id;
    println!("--- {id}: args {:?}", run.args);
    let spec = runtime_spec(config, run)?;

    // The container's rootfs: a writable snapshot on top of the image's.
    let prepare = PrepareSnapshotRequest {
        snapshotter: SNAPSHOTTER.into(),
        key: id.into(),
        parent: chain_id.into(),
        labels: HashMap::new(),
    };
    let mounts: Vec<Mount> = SnapshotsClient::new(channel.clone())
        .prepare(with_namespace!(prepare, NAMESPACE))
        .await
        .context("prepare snapshot")?
        .into_inner()
        .mounts;
    println!(
        "Q2: snapshot {id}: {} mount(s), type {:?}",
        mounts.len(),
        mounts.first().map(|m| &m.r#type)
    );

    let container = Container {
        id: id.into(),
        image: image.into(),
        labels: HashMap::from([("orchester.spike".into(), "s3".into())]),
        runtime: Some(Runtime {
            name: "io.containerd.runc.v2".into(),
            options: None,
        }),
        spec: Some(prost_types::Any {
            type_url: "types.containerd.io/opencontainers/runtime-spec/1/Spec".into(),
            value: serde_json::to_vec(&spec)?,
        }),
        snapshotter: SNAPSHOTTER.into(),
        snapshot_key: id.into(),
        ..Default::default()
    };
    ContainersClient::new(channel.clone())
        .create(with_namespace!(
            CreateContainerRequest {
                container: Some(container)
            },
            NAMESPACE
        ))
        .await
        .context("create container")?;

    let log = log_dir.join(format!("{id}.log"));
    let _ = std::fs::remove_file(&log);
    let uri = format!("file://{}", log.display());
    let mut tasks = TasksClient::new(channel.clone());
    let create = CreateTaskRequest {
        container_id: id.into(),
        rootfs: mounts,
        stdout: uri.clone(),
        stderr: uri.clone(),
        ..Default::default()
    };
    let created = tasks
        .create(with_namespace!(create, NAMESPACE))
        .await
        .context("create task")?
        .into_inner();
    tasks
        .start(with_namespace!(
            StartRequest {
                container_id: id.into(),
                ..Default::default()
            },
            NAMESPACE
        ))
        .await
        .context("start task")?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (state, pid) = status(&mut tasks, id).await?;
    println!(
        "Q2: {id}: task pid {} (create said {}), status {state:?}",
        pid, created.pid
    );

    // Where its process ended up.
    let net_ns = std::fs::metadata(format!("/proc/{pid}/ns/net"))?.ino();
    let host_ns = std::fs::metadata("/proc/self/ns/net")?.ino();
    if let Some(path) = &run.netns {
        let wanted = std::fs::metadata(path)?.ino();
        println!(
            "Q3: {id}: netns inode {net_ns}, {path} inode {wanted}, same: {}",
            net_ns == wanted
        );
    } else {
        println!(
            "Q3: {id}: netns inode {net_ns}, own (host's is {host_ns}): {}",
            net_ns != host_ns
        );
    }
    let cgroups = std::fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    println!("Q2: {id}: limits {}", limits(&cgroups));

    // Stop: SIGTERM, then SIGKILL after the timeout.
    let started = Instant::now();
    let exit = stop(&mut tasks, id, Duration::from_secs(3)).await?;
    println!(
        "Q2: {id}: stopped after {:?} with {exit}",
        started.elapsed()
    );
    let (state, _) = status(&mut tasks, id).await?;
    println!("Q2: {id}: status after stop {state:?}");
    println!(
        "Q2: {id}: log file {}:\n{}",
        log.display(),
        std::fs::read_to_string(&log).unwrap_or_else(|e| format!("<{e}>"))
    );

    // Delete task, container and snapshot.
    let deleted = tasks
        .delete(with_namespace!(
            DeleteTaskRequest {
                container_id: id.into()
            },
            NAMESPACE
        ))
        .await
        .context("delete task")?
        .into_inner();
    println!(
        "Q2: {id}: task deleted, exit status {}",
        deleted.exit_status
    );
    ContainersClient::new(channel.clone())
        .delete(with_namespace!(
            DeleteContainerRequest { id: id.into() },
            NAMESPACE
        ))
        .await
        .context("delete container")?;
    SnapshotsClient::new(channel.clone())
        .remove(with_namespace!(
            RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.into(),
                key: id.into()
            },
            NAMESPACE
        ))
        .await
        .context("remove snapshot")?;
    match tasks
        .get(with_namespace!(
            GetRequest {
                container_id: id.into(),
                ..Default::default()
            },
            NAMESPACE
        ))
        .await
    {
        Err(e) if e.code() == Code::NotFound => println!(
            "Q2: {id}: after delete, task status: NotFound ({})",
            e.message()
        ),
        other => bail!("task still there: {other:?}"),
    }
    Ok(())
}

async fn status(tasks: &mut TasksClient<Channel>, id: &str) -> Result<(Status, u32)> {
    let process = tasks
        .get(with_namespace!(
            GetRequest {
                container_id: id.into(),
                ..Default::default()
            },
            NAMESPACE
        ))
        .await
        .context("get task")?
        .into_inner()
        .process
        .context("no process")?;
    Ok((Status::try_from(process.status)?, process.pid))
}

async fn stop(tasks: &mut TasksClient<Channel>, id: &str, timeout: Duration) -> Result<String> {
    // Wait first, so the exit cannot be missed between kill and wait.
    let mut waiter = tasks.clone();
    let wait_id = id.to_string();
    let mut wait = tokio::spawn(async move {
        waiter
            .wait(with_namespace!(
                WaitRequest {
                    container_id: wait_id,
                    ..Default::default()
                },
                NAMESPACE
            ))
            .await
            .map(|r| r.into_inner().exit_status)
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let kill = |signal: u32| KillRequest {
        container_id: id.into(),
        signal,
        all: signal == 9,
        ..Default::default()
    };
    tasks
        .kill(with_namespace!(kill(15), NAMESPACE))
        .await
        .context("SIGTERM")?;
    match tokio::time::timeout(timeout, &mut wait).await {
        Ok(status) => Ok(format!("exit status {} after SIGTERM", status??)),
        Err(_) => {
            tasks
                .kill(with_namespace!(kill(9), NAMESPACE))
                .await
                .context("SIGKILL")?;
            let status = wait.await??;
            Ok(format!(
                "exit status {status} after SIGKILL ({timeout:?} timeout)"
            ))
        }
    }
}

/// The memory and CPU limits of a process's cgroup, cgroup v2 or v1.
fn limits(cgroups: &str) -> String {
    let read = |path: String| {
        std::fs::read_to_string(&path)
            .map(|s| s.trim().to_string())
            .unwrap_or_else(|e| format!("<{path}: {e}>"))
    };
    // Inside a container the cgroup file systems are mounted at the
    // container's own cgroup, which /proc/<pid>/cgroup still names.
    let own = std::fs::read_to_string("/proc/1/cgroup").unwrap_or_default();
    let own: HashMap<String, String> = own
        .lines()
        .filter_map(|l| {
            let mut parts = l.splitn(3, ':');
            let (_, c, p) = (parts.next()?, parts.next()?, parts.next()?);
            Some((c.split(',').next().unwrap_or("").to_string(), p.to_string()))
        })
        .collect();
    let mut v1 = HashMap::new();
    for line in cgroups.lines() {
        let mut parts = line.splitn(3, ':');
        let (_, controllers, path) = (
            parts.next(),
            parts.next().unwrap_or(""),
            parts.next().unwrap_or(""),
        );
        let prefix = own
            .get(controllers.split(',').next().unwrap_or(""))
            .map(String::as_str)
            .unwrap_or("");
        let path = path
            .strip_prefix(prefix)
            .filter(|_| prefix != "/")
            .unwrap_or(path);
        for controller in controllers.split(',') {
            v1.insert(controller.to_string(), path.to_string());
        }
    }
    if std::path::Path::new("/sys/fs/cgroup/cgroup.controllers").exists() {
        let path = &v1[""];
        format!(
            "cgroup v2 {path}: memory.max {}, cpu.max {}",
            read(format!("/sys/fs/cgroup{path}/memory.max")),
            read(format!("/sys/fs/cgroup{path}/cpu.max"))
        )
    } else {
        format!(
            "cgroup v1 {}: memory.limit_in_bytes {}, cpu.cfs_quota_us {} per cpu.cfs_period_us {}",
            v1["memory"],
            read(format!(
                "/sys/fs/cgroup/memory{}/memory.limit_in_bytes",
                v1["memory"]
            )),
            read(format!("/sys/fs/cgroup/cpu{}/cpu.cfs_quota_us", v1["cpu"])),
            read(format!("/sys/fs/cgroup/cpu{}/cpu.cfs_period_us", v1["cpu"]))
        )
    }
}
