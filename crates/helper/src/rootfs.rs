//! A look into a container's root file system before it starts: who the
//! image's user is, and what lies where a volume goes.
//!
//! What an image holds is not trusted. Every path is resolved inside the
//! root file system (`RESOLVE_IN_ROOT`), so a symlink in an image cannot
//! lead to a file of the node.

use anyhow::Context;
use containerd_client::types::Mount;
use nix::fcntl::{OFlag, OpenHow, ResolveFlag};
use nix::mount::{MntFlags, MsFlags};
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

/// Where root file systems are mounted for a moment.
const MOUNT_DIR: &str = "/run/orchester/rootfs";
/// The largest `/etc/passwd` or `/etc/group` that is read.
const MAX_DATABASE: u64 = 1024 * 1024;

/// A mounted root file system, unmounted when dropped.
pub struct Rootfs {
    target: PathBuf,
    root: OwnedFd,
}

impl Rootfs {
    /// Mounts what containerd says a snapshot consists of, read-only.
    /// `name` tells those mounted at the same time apart.
    pub fn mount(mounts: &[Mount], name: &str) -> anyhow::Result<Self> {
        let [mount] = mounts else {
            anyhow::bail!(
                "expected one mount for a root file system, got {}",
                mounts.len()
            );
        };
        let target = Path::new(MOUNT_DIR).join(name);
        std::fs::create_dir_all(&target)?;
        // What a killed helper left behind.
        let _ = nix::mount::umount2(&target, MntFlags::MNT_DETACH);
        mount_in_thread(mount, &target)
            .with_context(|| format!("Could not mount {}", target.display()))?;
        let root = nix::fcntl::open(
            &target,
            OFlag::O_PATH | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
            nix::sys::stat::Mode::empty(),
        );
        match root {
            Ok(root) => Ok(Self { target, root }),
            Err(e) => {
                let _ = nix::mount::umount2(&target, MntFlags::MNT_DETACH);
                Err(e.into())
            }
        }
    }

    /// A directory that is taken as the root file system.
    #[cfg(test)]
    pub(crate) fn at(dir: &Path) -> Self {
        Self {
            target: PathBuf::new(),
            root: File::open(dir).unwrap().into(),
        }
    }

    /// Opens `path` of the root file system; `None` if there is none.
    pub fn open(&self, path: &str, flags: OFlag) -> anyhow::Result<Option<File>> {
        let how = OpenHow::new()
            .flags(flags | OFlag::O_CLOEXEC)
            .resolve(ResolveFlag::RESOLVE_IN_ROOT | ResolveFlag::RESOLVE_NO_MAGICLINKS);
        match nix::fcntl::openat2(&self.root, path, how) {
            Ok(file) => Ok(Some(file.into())),
            Err(nix::Error::ENOENT | nix::Error::ENOTDIR) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("Could not open {path} of the image")),
        }
    }

    /// The text of a small file, empty if there is none.
    fn read(&self, path: &str) -> anyhow::Result<String> {
        // Not blocking, in case the image has a pipe there.
        let Some(file) = self.open(path, OFlag::O_RDONLY | OFlag::O_NONBLOCK)? else {
            return Ok(String::new());
        };
        if !file.metadata()?.is_file() {
            return Ok(String::new());
        }
        let mut bytes = Vec::new();
        file.take(MAX_DATABASE).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// The ids the image's `USER` stands for.
    pub fn user(&self, user: Option<&str>) -> anyhow::Result<User> {
        resolve_user(user, &self.read("etc/passwd")?, &self.read("etc/group")?)
    }
}

impl Drop for Rootfs {
    fn drop(&mut self) {
        if self.target.as_os_str().is_empty() {
            return;
        }
        // Lazily: `root` still refers to it.
        if let Err(e) = nix::mount::umount2(&self.target, MntFlags::MNT_DETACH) {
            tracing::warn!(target = %self.target.display(), error = %e, "could not unmount a root file system");
        }
        let _ = std::fs::remove_dir(&self.target);
    }
}

/// Mounts in a thread with a working directory of its own. The kernel takes
/// one page of options, which the layers of a large image exceed when each
/// is written in full; so they are written relative to their directory, as
/// containerd does.
fn mount_in_thread(mount: &Mount, target: &Path) -> anyhow::Result<()> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                nix::sched::unshare(nix::sched::CloneFlags::CLONE_FS)?;
                let (dir, data) = overlay_options(&mount.options);
                if let Some(dir) = dir {
                    std::env::set_current_dir(dir)?;
                }
                let mut flags = MsFlags::MS_RDONLY | MsFlags::MS_NODEV | MsFlags::MS_NOSUID;
                if matches!(mount.r#type.as_str(), "bind" | "rbind") {
                    flags |= MsFlags::MS_BIND;
                }
                nix::mount::mount(
                    Some(mount.source.as_str()),
                    target,
                    Some(mount.r#type.as_str()),
                    flags,
                    Some(data.as_str()),
                )?;
                anyhow::Ok(())
            })
            .join()
            .map_err(|_| anyhow::anyhow!("the mounting thread panicked"))?
    })
}

/// The options for the kernel, and the directory the layers in them are
/// relative to. Flags such as `rw` are left out: these mounts are read-only.
fn overlay_options(options: &[String]) -> (Option<PathBuf>, String) {
    let mut dir = None;
    let mut data = Vec::new();
    for option in options {
        if let Some(layers) = option.strip_prefix("lowerdir=") {
            // `<snapshots>/<n>/fs`, all in the same directory.
            let layers: Vec<&Path> = layers.split(':').map(Path::new).collect();
            let common = layers[0].ancestors().nth(2).map(Path::to_owned);
            let relative: Option<Vec<String>> = common.as_deref().and_then(|common| {
                layers
                    .iter()
                    .map(|layer| Some(layer.strip_prefix(common).ok()?.to_str()?.to_owned()))
                    .collect()
            });
            match relative {
                Some(relative) => {
                    dir = common;
                    data.push(format!("lowerdir={}", relative.join(":")));
                }
                None => data.push(option.clone()),
            }
        } else if option.contains('=') || option == "volatile" {
            data.push(option.clone());
        }
    }
    (dir, data.join(","))
}

/// Whom a container's process runs as.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    /// The other groups the image lists the user in.
    pub groups: Vec<u32>,
}

/// The ids of an image's `USER` (`user[:group]`, names or numbers) by the
/// image's own `/etc/passwd` and `/etc/group`, as Docker reads them: a
/// number needs no entry, a name does; without a group it is the user's
/// own, and 0 for a number nobody has.
fn resolve_user(user: Option<&str>, passwd: &str, group: &str) -> anyhow::Result<User> {
    let Some(user) = user.filter(|user| !user.is_empty()) else {
        return Ok(User::default());
    };
    let (user, group_name) = match user.split_once(':') {
        Some((user, group)) => (user, Some(group).filter(|group| !group.is_empty())),
        None => (user, None),
    };
    // name:password:uid:gid:…
    let entries = || {
        passwd.lines().filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            let uid: u32 = fields.nth(1)?.parse().ok()?;
            let gid: u32 = fields.next()?.parse().ok()?;
            Some((name, uid, gid))
        })
    };
    let number = user.parse::<u32>().ok();
    let entry = entries()
        .find(|(name, ..)| *name == user)
        .or_else(|| entries().find(|(_, uid, _)| Some(*uid) == number));
    let (name, uid, own_gid) = match (entry, number) {
        (Some((name, uid, gid)), _) => (Some(name), uid, gid),
        (None, Some(uid)) => (None, uid, 0),
        (None, None) if user == "root" => (None, 0, 0),
        (None, None) => anyhow::bail!("the image has no user `{user}` in its /etc/passwd"),
    };
    // name:password:gid:member,member
    let groups = || {
        group.lines().filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?;
            let gid: u32 = fields.nth(1)?.parse().ok()?;
            Some((name, gid, fields.next().unwrap_or("")))
        })
    };
    let Some(wanted) = group_name else {
        let others = groups()
            .filter(|(_, gid, members)| {
                *gid != own_gid && name.is_some_and(|name| members.split(',').any(|m| m == name))
            })
            .map(|(_, gid, _)| gid)
            .collect();
        return Ok(User {
            uid,
            gid: own_gid,
            groups: others,
        });
    };
    let gid = groups()
        .find(|(name, ..)| *name == wanted)
        .map(|(_, gid, _)| gid)
        .or_else(|| wanted.parse().ok())
        .or_else(|| (wanted == "root").then_some(0))
        .with_context(|| format!("the image has no group `{wanted}` in its /etc/group"))?;
    Ok(User {
        uid,
        gid,
        groups: Vec::new(),
    })
}

/// The path an open file or directory has for this process.
pub fn fd_path(file: &impl AsRawFd) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\nnode:x:1000:1001::/home/node:/bin/sh\n";
    const GROUP: &str = "root:x:0:\nnode:x:1001:\naudio:x:29:other,node\nvideo:x:44:other\n";

    fn user(user: &str) -> anyhow::Result<User> {
        resolve_user(Some(user), PASSWD, GROUP)
    }

    fn ids(uid: u32, gid: u32) -> User {
        User {
            uid,
            gid,
            groups: vec![],
        }
    }

    #[test]
    fn a_named_user_gets_the_ids_and_groups_of_the_image() {
        let node = User {
            groups: vec![29],
            ..ids(1000, 1001)
        };
        assert_eq!(user("node").unwrap(), node);
        assert_eq!(user("1000").unwrap(), node);
        assert_eq!(user("node:video").unwrap(), ids(1000, 44));
        assert_eq!(user("node:7").unwrap(), ids(1000, 7));
        assert_eq!(user("5:node").unwrap(), ids(5, 1001));
    }

    #[test]
    fn numbers_and_root_need_no_entry_and_other_names_do() {
        assert_eq!(resolve_user(None, "", "").unwrap(), ids(0, 0));
        assert_eq!(resolve_user(Some("root"), "", "").unwrap(), ids(0, 0));
        assert_eq!(resolve_user(Some("root:root"), "", "").unwrap(), ids(0, 0));
        assert_eq!(user("65532").unwrap(), ids(65532, 0));
        assert_eq!(user("65532:65533").unwrap(), ids(65532, 65533));
        let error = user("nginx").unwrap_err().to_string();
        assert!(error.contains("no user `nginx`"), "{error}");
        assert!(user("node:nobody").is_err());
    }

    #[test]
    fn a_link_in_an_image_does_not_leave_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(dir.path().join("passwd"), "evil:x:0:0::/:/\n").unwrap();
        std::os::unix::fs::symlink("../../passwd", root.join("etc/passwd")).unwrap();
        std::os::unix::fs::symlink("/etc/shadow", root.join("etc/group")).unwrap();
        let rootfs = Rootfs::at(&root);

        assert!(rootfs.user(Some("evil")).is_err());
        assert!(rootfs.open("etc/group", OFlag::O_RDONLY).unwrap().is_none());
    }

    #[test]
    fn many_layers_are_written_relative_to_their_directory() {
        let options = [
            "index=off".to_owned(),
            "workdir=/c/snapshots/9/work".to_owned(),
            "rw".to_owned(),
            "lowerdir=/c/snapshots/8/fs:/c/snapshots/7/fs".to_owned(),
        ];
        assert_eq!(
            overlay_options(&options),
            (
                Some(PathBuf::from("/c/snapshots")),
                "index=off,workdir=/c/snapshots/9/work,lowerdir=8/fs:7/fs".to_owned()
            )
        );
    }
}
