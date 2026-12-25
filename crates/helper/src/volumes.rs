//! What a container sees besides its image: the directories that keep its
//! data on the node, directories of the node itself, and files it was
//! given.
//!
//! The daemon only names a volume. Where its data lies is the helper's to
//! say, and a directory of the node is mounted only if root allowed it in
//! `helper.toml`: whoever takes over the daemon must not get at the rest of
//! the machine.

use crate::protocol::{HelperContainerId, HelperMounts, StoredVolume, VolumeSource};
use crate::rootfs::{Rootfs, User, fd_path};
use anyhow::Context;
use nix::fcntl::OFlag;
use oci_spec::runtime::{Mount, MountBuilder};
use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, lchown, symlink};
use std::path::{Path, PathBuf};

/// Where the data of volumes lies:
/// `<namespace>/<container>-<replica>/<volume>`.
pub const VOLUMES_DIR: &str = "/var/lib/orchester-volumes";
/// Where the files of containers lie: `<hash of the container>/<n>`.
const FILES_DIR: &str = "/var/lib/orchester-helper/files";
/// Where the files lie that the daemon rewrites: `<hash of the container>/`.
const CONFIG_DIR: &str = "/var/lib/orchester-helper/config";
/// The most volumes, and the most files, of one container.
const MAX_MOUNTS: usize = 64;

/// Checks what a container is to see, before anything is made.
pub fn validate(mounts: &HelperMounts) -> anyhow::Result<()> {
    anyhow::ensure!(
        mounts.volumes.len() <= MAX_MOUNTS && mounts.files.len() <= MAX_MOUNTS,
        "a container has at most {MAX_MOUNTS} volumes and {MAX_MOUNTS} files"
    );
    let mut targets = std::collections::BTreeSet::new();
    for volume in &mounts.volumes {
        anyhow::ensure!(
            types::is_valid_segment(&volume.name),
            "{:?} is not a valid volume name",
            volume.name
        );
        types::check_mount_target(&volume.target).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(
            targets.insert(&volume.target),
            "two mounts at {}",
            volume.target
        );
    }
    for (path, _) in &mounts.files {
        types::check_mount_target(path).map_err(anyhow::Error::msg)?;
        anyhow::ensure!(targets.insert(path), "two mounts at {path}");
    }
    Ok(())
}

/// The directory with the volumes of a container.
fn container_dir(base: &Path, id: &HelperContainerId) -> PathBuf {
    base.join(id.namespace()).join(id.containerd_id())
}

/// Makes what is missing of the container's volumes and files, and returns
/// the mounts for its runtime spec.
pub fn prepare(
    id: &HelperContainerId,
    mounts: &HelperMounts,
    rootfs: &Rootfs,
    user: &User,
    allowed_host_paths: &[PathBuf],
) -> anyhow::Result<Vec<Mount>> {
    let mut made = Vec::new();
    for volume in &mounts.volumes {
        let source = match &volume.source {
            VolumeSource::Managed => managed(
                Path::new(VOLUMES_DIR),
                &container_dir(Path::new(VOLUMES_DIR), id),
                &volume.name,
                &volume.target,
                rootfs,
                user,
            )
            .with_context(|| format!("Could not make the volume {}", volume.name))?,
            VolumeSource::Replicated(_) => {
                // In a directory of its own, as a new file system is not
                // empty.
                let files = crate::attach::files(id, &volume.name)?;
                managed(&files, &files, "data", &volume.target, rootfs, user)?
            }
            VolumeSource::HostPath(path) => allowed(path, allowed_host_paths)?,
            VolumeSource::Config(files) => {
                let dir = config_dir(id);
                // The container before may still have it mounted: the same
                // directory stays, with other files.
                std::fs::create_dir_all(&dir)?;
                std::fs::set_permissions(
                    Path::new(CONFIG_DIR),
                    std::fs::Permissions::from_mode(0o700),
                )?;
                for (file, contents) in files {
                    write_config(id, file, contents)?;
                }
                dir
            }
        };
        made.push(bind(
            &source,
            &volume.target,
            volume.read_only,
            &["nosuid", "nodev"],
        )?);
    }
    let dir = files_dir(id);
    remove_dir(&dir)?;
    if !mounts.files.is_empty() {
        // They may hold secrets: on the node only root gets at them.
        for dir in [Path::new(FILES_DIR), &dir] {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    for (n, (path, contents)) in mounts.files.iter().enumerate() {
        let source = dir.join(n.to_string());
        std::fs::write(&source, contents)?;
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o444))?;
        made.push(bind(&source, path, true, &["nosuid", "nodev"])?);
    }
    // A mount inside another one comes after it.
    made.sort_by_key(|mount| mount.destination().components().count());
    Ok(made)
}

/// The directory with what is in a volume of this container, if it is here.
pub(crate) fn data_dir(id: &HelperContainerId, name: &str) -> anyhow::Result<PathBuf> {
    anyhow::ensure!(
        types::is_valid_segment(name),
        "{name:?} is not the name of a volume"
    );
    let dir = match crate::attach::is_replicated(id, name)? {
        true => crate::attach::files(id, name)?.join("data"),
        false => container_dir(Path::new(VOLUMES_DIR), id).join(name),
    };
    anyhow::ensure!(
        dir.is_dir(),
        "There is no data of the volume {name} of {id} on this node"
    );
    Ok(dir)
}

/// Copies the data of a volume that was on this node only until now into its
/// new, replicated place, which is empty. The old copy stays, for `orchester
/// volumes remove`.
pub(crate) fn adopt(id: &HelperContainerId, name: &str, files: &Path) -> anyhow::Result<()> {
    let before = container_dir(Path::new(VOLUMES_DIR), id).join(name);
    if !before.is_dir() {
        return Ok(());
    }
    let data = files.join("data");
    std::fs::create_dir(&data)?;
    copy_dir(&before, &data)?;
    nix::unistd::syncfs(std::fs::File::open(files)?)?;
    Ok(())
}

fn bind(source: &Path, target: &str, read_only: bool, options: &[&str]) -> anyhow::Result<Mount> {
    let mut all = vec!["rbind".to_owned(), "rprivate".to_owned()];
    all.push(if read_only { "ro" } else { "rw" }.to_owned());
    all.extend(options.iter().map(|option| (*option).to_owned()));
    Ok(MountBuilder::default()
        .destination(target)
        .typ("bind")
        .source(source)
        .options(all)
        .build()?)
}

fn config_dir(id: &HelperContainerId) -> PathBuf {
    Path::new(CONFIG_DIR).join(id.hash())
}

/// Replaces a file in the container's configuration: whoever reads it sees
/// either the old or the new one.
pub fn write_config(id: &HelperContainerId, file: &str, contents: &str) -> anyhow::Result<()> {
    write_whole(&config_dir(id), file, contents)
}

fn write_whole(dir: &Path, file: &str, contents: &str) -> anyhow::Result<()> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
    anyhow::ensure!(
        !file.is_empty() && file.len() <= 64 && !file.starts_with('.') && file.bytes().all(plain),
        "{file:?} is not a plain file name"
    );
    let new = dir.join(format!(".{file}.new"));
    std::fs::write(&new, contents).with_context(|| format!("Could not write {}", new.display()))?;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o444))?;
    std::fs::rename(&new, dir.join(file))?;
    Ok(())
}

fn files_dir(id: &HelperContainerId) -> PathBuf {
    Path::new(FILES_DIR).join(id.hash())
}

/// Removes the files a container was given.
pub fn forget_files(id: &HelperContainerId) -> anyhow::Result<()> {
    remove_dir(&files_dir(id))?;
    remove_dir(&config_dir(id))
}

pub(crate) fn remove_dir(dir: &Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("Could not remove {}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// The directory of a volume. A new one starts with what the image has at
/// that place, owner included, as Docker's named volumes do; where the
/// image has nothing, it belongs to the user the container runs as.
fn managed(
    base: &Path,
    parent: &Path,
    name: &str,
    target: &str,
    rootfs: &Rootfs,
    user: &User,
) -> anyhow::Result<PathBuf> {
    let dir = parent.join(name);
    if dir.is_dir() {
        return Ok(dir);
    }
    std::fs::create_dir_all(parent)?;
    std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700))?;
    // Filled under another name, which no volume can have, so a half-made
    // one is never taken for the data.
    let new = parent.join(format!("{name}.new"));
    remove_dir(&new)?;
    std::fs::create_dir(&new)?;
    let flags = OFlag::O_RDONLY | OFlag::O_DIRECTORY;
    match rootfs.open(target.trim_start_matches('/'), flags)? {
        Some(image) => copy_dir(&fd_path(&image), &new)?,
        None => chown(&new, Some(user.uid), Some(user.gid))?,
    }
    std::fs::rename(&new, &dir)?;
    std::fs::File::open(parent)?.sync_all()?;
    Ok(dir)
}

/// Copies what `source` holds, its owner and its permissions into the empty
/// directory `target`. Links stay links; sockets, pipes and devices are
/// left out.
fn copy_dir(source: &Path, target: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let (from, to) = (entry.path(), target.join(entry.file_name()));
        let metadata = entry.metadata()?;
        let owner = (Some(metadata.uid()), Some(metadata.gid()));
        if metadata.is_dir() {
            std::fs::create_dir(&to)?;
            copy_dir(&from, &to)?;
        } else if metadata.is_symlink() {
            symlink(std::fs::read_link(&from)?, &to)?;
            lchown(&to, owner.0, owner.1)?;
        } else if metadata.is_file() {
            std::fs::copy(&from, &to)?;
            chown(&to, owner.0, owner.1)?;
            std::fs::set_permissions(&to, metadata.permissions())?;
        }
    }
    let metadata = std::fs::metadata(source)?;
    chown(target, Some(metadata.uid()), Some(metadata.gid()))?;
    std::fs::set_permissions(target, metadata.permissions())?;
    Ok(())
}

/// The directory of the node a volume names, with every link followed, if
/// root allowed it or a directory above it.
fn allowed(path: &str, allowed: &[PathBuf]) -> anyhow::Result<PathBuf> {
    types::check_host_path(path).map_err(anyhow::Error::msg)?;
    let hint = |path: &Path| {
        format!(
            "This node does not let containers use {0}. To allow it, run `sudo orchester helper allow-host-path {0}` on the node",
            path.display()
        )
    };
    let real =
        std::fs::canonicalize(path).with_context(|| format!("There is no {path} on this node"))?;
    let within = allowed
        .iter()
        .filter_map(|allowed| std::fs::canonicalize(allowed).ok())
        .any(|allowed| real.starts_with(allowed));
    anyhow::ensure!(within, hint(&real));
    Ok(real)
}

/// Every volume whose data lies on this node.
pub fn list() -> anyhow::Result<Vec<StoredVolume>> {
    list_in(Path::new(VOLUMES_DIR))
}

fn list_in(base: &Path) -> anyhow::Result<Vec<StoredVolume>> {
    let mut volumes = Vec::new();
    for (namespace, dir) in children(base)? {
        for (container, dir) in children(&dir)? {
            let Some(id) = HelperContainerId::from_containerd(&namespace, &container) else {
                continue;
            };
            for (name, dir) in children(&dir)? {
                if !types::is_valid_segment(&name) {
                    continue;
                }
                volumes.push(StoredVolume {
                    id: id.clone(),
                    name,
                    modified_ms: modified_ms(&dir),
                });
            }
        }
    }
    volumes.sort_by_key(|volume| (volume.id.to_string(), volume.name.clone()));
    Ok(volumes)
}

fn modified_ms(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_millis() as u64)
}

/// The directories in `dir`, by name; none if it does not exist.
fn children(dir: &Path) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("Could not read {}", dir.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
        {
            found.push((name, entry.path()));
        }
    }
    Ok(found)
}

/// Deletes the data of a volume for good.
pub fn delete(id: &HelperContainerId, name: &str) -> anyhow::Result<()> {
    delete_in(Path::new(VOLUMES_DIR), id, name)
}

fn delete_in(base: &Path, id: &HelperContainerId, name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        types::is_valid_segment(name) && types::is_valid_segment(&id.name),
        "{name:?} is not a valid volume name"
    );
    let parent = container_dir(base, id);
    let dir = parent.join(name);
    anyhow::ensure!(dir.is_dir(), "There is no volume {name} of {id} here");
    // First out of sight, so what is left of it is never mounted again.
    let gone = parent.join(format!("{name}.gone"));
    remove_dir(&gone)?;
    std::fs::rename(&dir, &gone)?;
    remove_dir(&gone)?;
    // Only if nothing else is in them.
    let _ = std::fs::remove_dir(&parent);
    let _ = parent.parent().map(std::fs::remove_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::HelperVolume;

    fn id(replica: u32) -> HelperContainerId {
        HelperContainerId {
            space: "my-app/api".parse().unwrap(),
            name: "db".into(),
            replica,
        }
    }

    fn me() -> User {
        User {
            uid: nix::unistd::geteuid().as_raw(),
            gid: nix::unistd::getegid().as_raw(),
            groups: vec![],
        }
    }

    /// An image with a filled `/data`, and a directory for volumes.
    fn image() -> (tempfile::TempDir, PathBuf, Rootfs) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("data/sub")).unwrap();
        std::fs::write(root.join("data/sub/seed"), "from the image").unwrap();
        symlink("sub/seed", root.join("data/link")).unwrap();
        std::fs::set_permissions(root.join("data"), std::fs::Permissions::from_mode(0o750))
            .unwrap();
        let base = dir.path().join("volumes");
        std::fs::create_dir(&base).unwrap();
        let rootfs = Rootfs::at(&root);
        (dir, base, rootfs)
    }

    #[test]
    fn a_new_volume_starts_with_what_the_image_has_there_and_then_keeps_its_own() {
        let (_dir, base, rootfs) = image();
        let make = || {
            managed(
                &base,
                &container_dir(&base, &id(0)),
                "data",
                "/data",
                &rootfs,
                &me(),
            )
            .unwrap()
        };

        let volume = make();
        assert_eq!(
            std::fs::read_to_string(volume.join("link")).unwrap(),
            "from the image"
        );
        let mode = std::fs::metadata(&volume).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);

        std::fs::write(volume.join("sub/seed"), "written later").unwrap();
        assert_eq!(make(), volume);
        assert_eq!(
            std::fs::read_to_string(volume.join("sub/seed")).unwrap(),
            "written later"
        );
        // Another replica has data of its own, also where the image has none.
        let other = managed(
            &base,
            &container_dir(&base, &id(1)),
            "new",
            "/not/there",
            &rootfs,
            &me(),
        )
        .unwrap();
        assert!(children(&other).unwrap().is_empty());
    }

    #[test]
    fn volumes_are_listed_and_deleted_by_container_and_name() {
        let (_dir, base, rootfs) = image();
        managed(
            &base,
            &container_dir(&base, &id(0)),
            "data",
            "/data",
            &rootfs,
            &me(),
        )
        .unwrap();
        managed(
            &base,
            &container_dir(&base, &id(1)),
            "data",
            "/data",
            &rootfs,
            &me(),
        )
        .unwrap();
        // What an interrupted start left.
        std::fs::create_dir(container_dir(&base, &id(0)).join("half.new")).unwrap();

        let names = || -> Vec<String> {
            let listed = list_in(&base).unwrap();
            listed
                .iter()
                .map(|v| format!("{}:{}", v.id, v.name))
                .collect()
        };
        assert_eq!(names(), ["my-app/api/db/0:data", "my-app/api/db/1:data"]);

        assert!(delete_in(&base, &id(0), "../data").is_err());
        assert!(delete_in(&base, &id(0), "other").is_err());
        delete_in(&base, &id(0), "data").unwrap();
        assert_eq!(names(), ["my-app/api/db/1:data"]);
    }

    #[test]
    fn a_directory_of_the_node_is_only_used_where_root_allowed_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(base.join("srv/data")).unwrap();
        std::fs::create_dir_all(base.join("srv-other")).unwrap();
        symlink(base.join("srv-other"), base.join("srv/way-out")).unwrap();
        let path = |name: &str| base.join(name).to_str().unwrap().to_owned();
        let list = [base.join("srv")];

        assert_eq!(
            allowed(&path("srv/data"), &list).unwrap(),
            base.join("srv/data")
        );
        assert_eq!(allowed(&path("srv"), &list).unwrap(), base.join("srv"));
        for refused in ["srv-other", "srv/way-out"] {
            let error = allowed(&path(refused), &list).unwrap_err().to_string();
            assert!(error.contains("allow-host-path"), "{error}");
        }
        assert!(allowed(&path("srv/data"), &[]).is_err());
        assert!(allowed(&path("srv/none"), &list).is_err());
        assert!(allowed(&path("srv/../srv"), &list).is_err());
    }

    #[test]
    fn a_configuration_is_replaced_whole_and_stays_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        for contents in ["one", "two"] {
            write_whole(dir.path(), "Caddyfile", contents).unwrap();
            let read = std::fs::read_to_string(dir.path().join("Caddyfile")).unwrap();
            assert_eq!(read, contents);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        for bad in ["", "../x", "a/b", ".hidden"] {
            assert!(write_whole(dir.path(), bad, "x").is_err(), "{bad}");
        }
    }

    #[test]
    fn mounts_that_hide_the_system_or_each_other_are_refused() {
        let volume = |name: &str, target: &str| HelperVolume {
            name: name.into(),
            target: target.into(),
            read_only: false,
            source: VolumeSource::Managed,
        };
        let mounts = |volumes: Vec<HelperVolume>| HelperMounts {
            volumes,
            files: vec![("/etc/app.conf".into(), "x".into())],
        };
        validate(&mounts(vec![volume("a", "/a")])).unwrap();
        for (name, target) in [
            ("a", "/proc"),
            ("a", "/"),
            ("a", "a"),
            ("a", "/a/../../b"),
            ("../a", "/a"),
            ("a", "/etc/app.conf"),
            ("a", "/etc/resolv.conf"),
        ] {
            assert!(
                validate(&mounts(vec![volume(name, target)])).is_err(),
                "{name} at {target}"
            );
        }
    }
}
