//! The OCI runtime spec of a container, built by the helper from a
//! validated request and the image's config. Pure: no containerd, no files.
//!
//! Nothing in a request can add a mount (but `/etc/resolv.conf`), a device,
//! a capability or a host namespace.

use crate::protocol::{HelperContainerId, HelperContainerSpec};
use anyhow::Context;
use oci_spec::runtime::{
    Capabilities, Capability, LinuxCapabilities, LinuxCpuBuilder, LinuxDeviceCgroupBuilder,
    LinuxMemoryBuilder, LinuxNamespace, LinuxNamespaceBuilder, LinuxNamespaceType,
    LinuxResourcesBuilder, MountBuilder, Spec, UserBuilder,
};
use std::path::PathBuf;

/// containerd's default capabilities (its `oci.WithDefaultSpec`): the
/// bounding, effective and permitted sets; none inheritable or ambient.
const DEFAULT_CAPABILITIES: [Capability; 14] = [
    Capability::Chown,
    Capability::DacOverride,
    Capability::Fsetid,
    Capability::Fowner,
    Capability::Mknod,
    Capability::NetRaw,
    Capability::Setgid,
    Capability::Setuid,
    Capability::Setfcap,
    Capability::Setpcap,
    Capability::NetBindService,
    Capability::SysChroot,
    Capability::Kill,
    Capability::AuditWrite,
];

/// The namespaces every container gets (fresh, unless the network one is
/// the helper's netns for the id).
const NAMESPACES: [LinuxNamespaceType; 5] = [
    LinuxNamespaceType::Pid,
    LinuxNamespaceType::Ipc,
    LinuxNamespaceType::Uts,
    LinuxNamespaceType::Mount,
    LinuxNamespaceType::Network,
];

/// What the helper takes from an image's config.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImageConfig {
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    /// `KEY=value` entries.
    pub env: Vec<String>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
}

impl ImageConfig {
    /// The parts of an OCI (or Docker) image config the helper uses.
    pub fn from_oci(config: &oci_spec::image::ImageConfiguration) -> Self {
        let Some(c) = config.config() else {
            return Self::default();
        };
        Self {
            entrypoint: c.entrypoint().clone().unwrap_or_default(),
            cmd: c.cmd().clone().unwrap_or_default(),
            env: c.env().clone().unwrap_or_default(),
            working_dir: c.working_dir().clone().filter(|dir| !dir.is_empty()),
            user: c.user().clone().filter(|user| !user.is_empty()),
        }
    }
}

/// The network namespace `ContainerNetwork` (D6.2) makes for a container.
pub fn netns_path(id: &HelperContainerId) -> PathBuf {
    PathBuf::from(format!("/run/netns/orchester-{}", id.hash()))
}

/// Where the helper writes a container's `resolv.conf`: on disk, as a
/// container that is started again after a reboot still mounts it.
pub fn resolv_conf_path(id: &HelperContainerId) -> PathBuf {
    PathBuf::from(format!(
        "/var/lib/orchester-helper/resolv/{}.conf",
        id.hash()
    ))
}

/// The runtime spec of the container `id`: `oci-spec`'s defaults (the
/// mounts `/proc`, `/dev`, `/dev/pts`, `/dev/shm`, `/dev/mqueue` and a
/// read-only `/sys`, masked and read-only paths), containerd's default
/// capabilities, every device denied but runc's defaults, Docker's
/// default seccomp profile, the image's
/// command, env, working dir and user, and the request's limits.
pub fn runtime_spec(
    id: &HelperContainerId,
    spec: &HelperContainerSpec,
    image_config: &ImageConfig,
) -> anyhow::Result<Spec> {
    let mut oci = Spec::default();
    oci.set_hostname(Some(id.containerd_id()));
    oci.set_annotations(None);

    let mut process = oci
        .process()
        .clone()
        .context("default spec without process")?;
    let args = match &spec.command {
        Some(command) => command.clone(),
        None => image_config
            .entrypoint
            .iter()
            .chain(&image_config.cmd)
            .cloned()
            .collect(),
    };
    anyhow::ensure!(
        !args.is_empty(),
        "{} has no command: the image names none and the request gives none",
        spec.image
    );
    process.set_args(Some(args));
    process.set_env(Some(env(&image_config.env, spec)));
    process.set_cwd(PathBuf::from(
        image_config.working_dir.as_deref().unwrap_or("/"),
    ));
    let (uid, gid) = user(image_config.user.as_deref())?;
    process.set_user(UserBuilder::default().uid(uid).gid(gid).build()?);
    process.set_no_new_privileges(Some(true));
    let defaults: Capabilities = DEFAULT_CAPABILITIES.into_iter().collect();
    let mut capabilities = LinuxCapabilities::default();
    capabilities.set_bounding(Some(defaults.clone()));
    capabilities.set_effective(Some(defaults.clone()));
    capabilities.set_permitted(Some(defaults));
    capabilities.set_inheritable(None);
    capabilities.set_ambient(None);
    process.set_capabilities(Some(capabilities));
    oci.set_process(Some(process));

    let mut root = oci.root().clone().context("default spec without root")?;
    root.set_readonly(Some(false));
    oci.set_root(Some(root));

    if let Some(resolv_conf) = &spec.resolv_conf {
        check_resolv_conf(resolv_conf)?;
        let mut mounts = oci.mounts().clone().unwrap_or_default();
        mounts.push(
            MountBuilder::default()
                .destination("/etc/resolv.conf")
                .typ("bind")
                .source(resolv_conf_path(id))
                .options(vec![
                    "rbind".to_string(),
                    "ro".to_string(),
                    "nosuid".to_string(),
                    "nodev".to_string(),
                    "noexec".to_string(),
                ])
                .build()?,
        );
        oci.set_mounts(Some(mounts));
    }

    let mut linux = oci.linux().clone().context("default spec without linux")?;
    linux.set_cgroups_path(Some(PathBuf::from(format!(
        "/{}/{}",
        id.namespace(),
        id.containerd_id()
    ))));
    let namespaces: Vec<LinuxNamespace> = NAMESPACES
        .into_iter()
        .map(|typ| {
            let namespace = LinuxNamespaceBuilder::default().typ(typ);
            if typ == LinuxNamespaceType::Network && spec.network {
                namespace.path(netns_path(id)).build()
            } else {
                namespace.build()
            }
        })
        .collect::<Result<_, _>>()?;
    linux.set_namespaces(Some(namespaces));
    linux.set_devices(None);
    let capabilities: Vec<String> = DEFAULT_CAPABILITIES
        .iter()
        .map(serde_json::to_value)
        .map(|name| Ok(name?.as_str().unwrap_or_default().to_owned()))
        .collect::<anyhow::Result<_>>()?;
    linux.set_seccomp(Some(crate::seccomp::profile(
        crate::containerd::architecture(),
        &capabilities,
    )?));
    let mut resources = LinuxResourcesBuilder::default().devices(vec![
        // Deny every device; runc adds its defaults (null, zero, full,
        // random, urandom, tty, ptmx).
        LinuxDeviceCgroupBuilder::default()
            .allow(false)
            .access("rwm")
            .build()?,
    ]);
    if let Some(mb) = spec.memory_mb {
        let bytes = mb
            .checked_mul(1 << 20)
            .and_then(|bytes| i64::try_from(bytes).ok())
            .context("memory limit too large")?;
        resources = resources.memory(LinuxMemoryBuilder::default().limit(bytes).build()?);
    }
    if let Some(millicores) = spec.cpu_millicores {
        resources = resources.cpu(
            LinuxCpuBuilder::default()
                .quota(i64::from(millicores) * 100)
                .period(100_000u64)
                .build()?,
        );
    }
    linux.set_resources(Some(resources.build()?));
    oci.set_linux(Some(linux));
    Ok(oci)
}

/// The image's env, overlaid by the request's.
fn env(image: &[String], spec: &HelperContainerSpec) -> Vec<String> {
    let mut env: Vec<String> = image
        .iter()
        .filter(|entry| {
            let key = entry.split('=').next().unwrap_or("");
            !spec.env.contains_key(key)
        })
        .cloned()
        .collect();
    env.extend(spec.env.iter().map(|(key, value)| format!("{key}={value}")));
    if !env.iter().any(|entry| entry.starts_with("PATH=")) {
        env.insert(
            0,
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        );
    }
    env
}

/// The image's `USER`: `uid[:gid]` in numbers, or `root`. Names other
/// than root would need the image's `/etc/passwd`, which the helper does
/// not read.
fn user(user: Option<&str>) -> anyhow::Result<(u32, u32)> {
    let Some(user) = user else {
        return Ok((0, 0));
    };
    let (uid, gid) = match user.split_once(':') {
        Some((uid, gid)) => (uid, Some(gid)),
        None => (user, None),
    };
    let number = |text: &str| -> anyhow::Result<u32> {
        if text == "root" {
            return Ok(0);
        }
        text.parse().map_err(|_| {
            anyhow::anyhow!(
                "The image's user {user} is not numeric; orchester supports only numeric users (uid[:gid]) for now"
            )
        })
    };
    let uid = number(uid)?;
    let gid = match gid {
        Some(gid) => number(gid)?,
        None => uid,
    };
    Ok((uid, gid))
}

/// A `resolv.conf` may hold only `nameserver`, `search` and `options`
/// lines (and empty ones).
pub fn check_resolv_conf(text: &str) -> anyhow::Result<()> {
    anyhow::ensure!(text.len() <= 4096, "resolv.conf larger than 4 KiB");
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let keyword = line.split_whitespace().next().unwrap_or("");
        anyhow::ensure!(
            matches!(keyword, "nameserver" | "search" | "options")
                && line.chars().all(|c| !c.is_control() || c == '\t'),
            "resolv.conf may hold only nameserver, search and options lines, not {line:?}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_spec::runtime::{LinuxNamespaceType, Mount};
    use std::collections::BTreeMap;

    fn id(name: &str) -> HelperContainerId {
        HelperContainerId {
            space: "my-app/api".parse().unwrap(),
            name: name.into(),
            replica: 0,
        }
    }

    fn image() -> ImageConfig {
        ImageConfig {
            entrypoint: vec![],
            cmd: vec!["busybox".into(), "httpd".into(), "-f".into()],
            env: vec!["PATH=/usr/bin:/bin".into(), "MODE=image".into()],
            working_dir: Some("/srv".into()),
            user: None,
        }
    }

    fn request() -> HelperContainerSpec {
        HelperContainerSpec {
            image: "registry:5000/orchester-test:1".into(),
            ..Default::default()
        }
    }

    fn args(spec: &Spec) -> Vec<String> {
        spec.process().as_ref().unwrap().args().clone().unwrap()
    }

    fn env(spec: &Spec) -> Vec<String> {
        spec.process().as_ref().unwrap().env().clone().unwrap()
    }

    fn mounts(spec: &Spec) -> Vec<Mount> {
        spec.mounts().clone().unwrap_or_default()
    }

    fn network_namespace(spec: &Spec) -> Option<Option<PathBuf>> {
        let namespaces = spec.linux().as_ref()?.namespaces().clone()?;
        namespaces
            .iter()
            .find(|ns| ns.typ() == LinuxNamespaceType::Network)
            .map(|ns| ns.path().clone())
    }

    #[test]
    fn the_spec_has_the_image_command_and_the_env() {
        let mut request = request();
        request.env = BTreeMap::from([
            ("MODE".into(), "request".into()),
            ("EXTRA".into(), "1".into()),
        ]);

        let spec = runtime_spec(&id("web"), &request, &image()).unwrap();

        assert_eq!(args(&spec), ["busybox", "httpd", "-f"]);
        let env = env(&spec);
        assert!(env.contains(&"PATH=/usr/bin:/bin".to_string()));
        assert!(env.contains(&"MODE=request".to_string()));
        assert!(!env.contains(&"MODE=image".to_string()));
        assert!(env.contains(&"EXTRA=1".to_string()));
        assert_eq!(
            spec.process().as_ref().unwrap().cwd(),
            &PathBuf::from("/srv")
        );
        assert_eq!(
            spec.process().as_ref().unwrap().no_new_privileges(),
            Some(true)
        );
        assert_eq!(
            spec.root().as_ref().unwrap().path(),
            &PathBuf::from("rootfs")
        );
    }

    #[test]
    fn a_command_replaces_the_image_entrypoint_and_cmd() {
        let image = ImageConfig {
            entrypoint: vec!["/bin/a".into()],
            cmd: vec!["b".into()],
            ..image()
        };
        let mut request = request();
        request.command = Some(vec![
            "busybox".into(),
            "sh".into(),
            "-c".into(),
            "echo hi".into(),
        ]);

        let spec = runtime_spec(&id("web"), &request, &image).unwrap();

        assert_eq!(args(&spec), ["busybox", "sh", "-c", "echo hi"]);
        // Without a command, the entrypoint and then the cmd.
        let spec = runtime_spec(&id("web"), &self::request(), &image).unwrap();
        assert_eq!(args(&spec), ["/bin/a", "b"]);
    }

    #[test]
    fn limits_become_cgroup_values() {
        let mut request = request();
        request.memory_mb = Some(64);
        request.cpu_millicores = Some(250);

        let spec = runtime_spec(&id("web"), &request, &image()).unwrap();

        let resources = spec.linux().as_ref().unwrap().resources().clone().unwrap();
        let memory = resources.memory().unwrap();
        assert_eq!(memory.limit(), Some(64 * 1024 * 1024));
        let cpu = resources.cpu().clone().unwrap();
        assert_eq!(cpu.quota(), Some(25_000));
        assert_eq!(cpu.period(), Some(100_000));
    }

    #[test]
    fn nothing_in_the_request_adds_a_mount_or_capability() {
        let plain = runtime_spec(&id("web"), &request(), &image()).unwrap();
        let mut busy = request();
        busy.command = Some(vec!["/bin/sh".into(), "-c".into(), "mount".into()]);
        busy.env = BTreeMap::from([("LD_PRELOAD".into(), "/x.so".into())]);
        busy.memory_mb = Some(1);
        busy.cpu_millicores = Some(1);
        busy.labels = BTreeMap::from([("orchester.x".into(), "/:/host".into())]);
        let busy = runtime_spec(&id("web"), &busy, &image()).unwrap();

        assert_eq!(mounts(&busy), mounts(&plain));
        let capabilities = |spec: &Spec| spec.process().as_ref().unwrap().capabilities().clone();
        assert_eq!(capabilities(&busy), capabilities(&plain));
        let devices = |spec: &Spec| spec.linux().as_ref().unwrap().devices().clone();
        assert_eq!(devices(&busy), devices(&plain));
        // Only the runtime defaults: /proc, /dev (with pts, shm, mqueue) and
        // a read-only /sys with a read-only /sys/fs/cgroup.
        let destinations: Vec<PathBuf> = mounts(&plain)
            .iter()
            .map(|m| m.destination().clone())
            .collect();
        for destination in &destinations {
            assert!(
                [
                    "/proc",
                    "/dev",
                    "/dev/pts",
                    "/dev/shm",
                    "/dev/mqueue",
                    "/sys",
                    "/sys/fs/cgroup",
                ]
                .iter()
                .any(|d| destination == &PathBuf::from(d)),
                "unexpected mount {destination:?}"
            );
        }
        for read_only in ["/sys", "/sys/fs/cgroup"] {
            if let Some(mount) = mounts(&plain)
                .into_iter()
                .find(|m| m.destination() == &PathBuf::from(read_only))
            {
                assert!(mount.options().clone().unwrap().contains(&"ro".to_string()));
            }
        }
        // No capability beyond containerd's defaults.
        let bounding = capabilities(&plain).unwrap().bounding().clone().unwrap();
        assert!(!bounding.contains(&oci_spec::runtime::Capability::SysAdmin));
        assert!(!bounding.contains(&oci_spec::runtime::Capability::NetAdmin));
        // Docker's seccomp profile, with what the capabilities allow.
        let seccomp = plain.linux().clone().unwrap().seccomp().clone().unwrap();
        let named = |name: &str| {
            seccomp
                .syscalls()
                .iter()
                .flatten()
                .any(|rule| rule.names().iter().any(|n| n == name))
        };
        assert!(named("chroot") && named("read"));
        assert!(!named("mount") && !named("bpf"));
    }

    #[test]
    fn the_netns_is_derived_from_the_id() {
        let mut request = request();
        request.network = true;

        let web = runtime_spec(&id("web"), &request, &image()).unwrap();
        let db = runtime_spec(&id("db"), &request, &image()).unwrap();

        let path = format!("/run/netns/orchester-{}", id("web").hash());
        assert_eq!(network_namespace(&web), Some(Some(PathBuf::from(&path))));
        assert_ne!(network_namespace(&db), network_namespace(&web));

        let fresh = runtime_spec(&id("web"), &self::request(), &image()).unwrap();
        assert_eq!(network_namespace(&fresh), Some(None));
    }

    #[test]
    fn resolv_conf_is_the_only_mount_a_request_adds_and_is_checked() {
        let mut request = request();
        request.resolv_conf = Some(
            "nameserver 10.213.1.1\nsearch api.my-app.internal internal\noptions ndots:1\n".into(),
        );
        let spec = runtime_spec(&id("web"), &request, &image()).unwrap();
        let plain = runtime_spec(&id("web"), &self::request(), &image()).unwrap();
        let added: Vec<Mount> = mounts(&spec)
            .into_iter()
            .filter(|m| !mounts(&plain).contains(m))
            .collect();
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].destination(), &PathBuf::from("/etc/resolv.conf"));
        assert_eq!(added[0].source(), &Some(resolv_conf_path(&id("web"))));
        assert!(
            added[0]
                .options()
                .clone()
                .unwrap()
                .contains(&"ro".to_string())
        );

        request.resolv_conf = Some("nameserver 1.1.1.1\n/etc/shadow\n".into());
        assert!(runtime_spec(&id("web"), &request, &image()).is_err());
    }

    #[test]
    fn the_image_user_must_be_numeric() {
        assert_eq!(user(None).unwrap(), (0, 0));
        assert_eq!(user(Some("1000")).unwrap(), (1000, 1000));
        assert_eq!(user(Some("1000:50")).unwrap(), (1000, 50));
        assert_eq!(user(Some("root")).unwrap(), (0, 0));
        assert!(user(Some("nginx")).is_err());
    }
}
