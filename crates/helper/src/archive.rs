//! What is in a volume as a tar archive, out of it and back into it.
//!
//! Containers decide what is in their volumes, links included, and it is
//! root who reads and writes here. So that happens in a thread for which the
//! volume is the whole file system: nothing in it leads out of it.

use anyhow::Context;
use nix::sched::{CloneFlags, unshare};
use rustix::fs::{CWD, RenameFlags};
use std::collections::HashMap;
use std::fs::{File, Permissions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, lchown};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tar::{Archive, Builder, EntryType, Header};
use tokio::sync::mpsc;
use types::{FromSession, ToSession};

use crate::containerd::Containerd;
use crate::protocol::HelperContainerId;
use crate::volumes;

/// How much is sent at once.
const CHUNK: usize = 64 * 1024;
/// How long a container may take to end before its volume is replaced.
const STOP: Duration = Duration::from_secs(30);

/// Sends what is in a volume.
pub(crate) async fn save(
    containerd: &Containerd,
    id: &HelperContainerId,
    name: &str,
    pause: bool,
    output: mpsc::Sender<FromSession>,
) -> anyhow::Result<u32> {
    let dir = volumes::data_dir(id, name)?;
    let paused = pause && containerd.pause(id).await?;
    let saved = inside(dir, move || {
        write_archive(
            Path::new("/"),
            BufWriter::with_capacity(CHUNK, Output(output)),
        )
    })
    .await;
    // Its health check may have ended it meanwhile.
    if paused && let Err(e) = containerd.resume(id).await {
        tracing::warn!("{e:#}");
    }
    saved?;
    Ok(0)
}

/// The new data of a volume next to what is in it now.
pub(crate) struct Received {
    current: PathBuf,
    new: PathBuf,
}

impl Drop for Received {
    fn drop(&mut self) {
        if let Err(e) = volumes::remove_dir(&self.new) {
            tracing::warn!("{e:#}");
        }
    }
}

/// Unpacks what arrives next to the volume's data. Until all of it is here
/// nothing changes for the container.
pub(crate) async fn receive(
    id: &HelperContainerId,
    name: &str,
    input: mpsc::Receiver<ToSession>,
) -> anyhow::Result<Received> {
    let current = volumes::data_dir(id, name)?;
    // No volume can have this name.
    let mut new = current.clone().into_os_string();
    new.push(".restored");
    let received = Received {
        current,
        new: new.into(),
    };
    volumes::remove_dir(&received.new)?;
    std::fs::create_dir(&received.new)?;
    let input = Input {
        input,
        chunk: Vec::new(),
        read: 0,
        ended: false,
    };
    inside(received.new.clone(), move || {
        read_archive(Path::new("/"), input)?;
        nix::unistd::syncfs(File::open("/")?)?;
        Ok(())
    })
    .await?;
    Ok(received)
}

/// Ends the container and puts the new data in the place of the old.
pub(crate) async fn replace(
    containerd: &Containerd,
    id: &HelperContainerId,
    received: Received,
) -> anyhow::Result<()> {
    if containerd.exists(id).await? {
        containerd.stop(id, STOP).await?;
    }
    // In one step: the volume always has one or the other. The old data goes
    // when `received` does.
    let (new, current) = (&received.new, &received.current);
    rustix::fs::renameat_with(CWD, new, CWD, current, RenameFlags::EXCHANGE)
        .context("Could not put the new data in place")?;
    let parent = received.current.parent().context("a volume has a parent")?;
    nix::unistd::syncfs(File::open(parent)?)?;
    Ok(())
}

/// Runs `work` in a thread that sees `dir` as `/`.
async fn inside<T: Send + 'static>(
    dir: PathBuf,
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let enter = || {
            unshare(CloneFlags::CLONE_FS)?;
            nix::unistd::chroot(&dir)?;
            nix::unistd::chdir("/")
        };
        let worked = enter()
            .context("Could not enter the volume")
            .and_then(|()| work());
        let _ = done.send(worked);
    });
    result
        .await
        .context("The thread in the volume ended unexpectedly")?
}

struct Output(mpsc::Sender<FromSession>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .blocking_send(FromSession::Output(bytes.to_vec()))
            .map_err(|_| std::io::Error::other("nobody receives the archive any more"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Input {
    input: mpsc::Receiver<ToSession>,
    chunk: Vec<u8>,
    read: usize,
    ended: bool,
}

impl Read for Input {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        while self.read == self.chunk.len() && !self.ended {
            match self.input.blocking_recv() {
                Some(ToSession::Input(chunk)) => {
                    self.chunk = chunk;
                    self.read = 0;
                }
                Some(ToSession::EndOfInput) => self.ended = true,
                Some(ToSession::Resize(_)) => {}
                // Without its end, some of it may be missing.
                None => return Err(std::io::Error::other("the archive did not arrive whole")),
            }
        }
        let rest = &self.chunk[self.read..];
        let len = rest.len().min(buffer.len());
        buffer[..len].copy_from_slice(&rest[..len]);
        self.read += len;
        Ok(len)
    }
}

/// Writes all files below `root`. Sockets, pipes and devices are left out:
/// they mean nothing without the process that made them.
fn write_archive(root: &Path, out: impl Write) -> anyhow::Result<()> {
    let mut archive = Builder::new(out);
    let mut linked = HashMap::new();
    let mut left = vec![root.to_owned()];
    while let Some(path) = left.pop() {
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            // Deleted while a container goes on.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let name = match path.strip_prefix(root)? {
            name if name.as_os_str().is_empty() => Path::new("."),
            name => name,
        };
        let mut header = Header::new_gnu();
        header.set_metadata(&metadata);
        if metadata.is_dir() {
            archive.append_data(&mut header, name, std::io::empty())?;
            for entry in std::fs::read_dir(&path)? {
                left.push(entry?.path());
            }
        } else if metadata.is_symlink() {
            header.set_size(0);
            archive.append_link(&mut header, name, std::fs::read_link(&path)?)?;
        } else if metadata.is_file() {
            if metadata.nlink() > 1 {
                let inode = (metadata.dev(), metadata.ino());
                if let Some(first) = linked.get(&inode) {
                    header.set_entry_type(EntryType::Link);
                    header.set_size(0);
                    archive.append_link(&mut header, name, first)?;
                    continue;
                }
                linked.insert(inode, name.to_owned());
            }
            let file = match File::open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            // As long as the header says, also if it changes meanwhile.
            let contents = file.chain(std::io::repeat(0)).take(metadata.len());
            archive.append_data(&mut header, name, contents)?;
        }
    }
    archive.into_inner()?.flush()?;
    Ok(())
}

/// Unpacks an archive into the empty directory `root`, with the owners it
/// names.
fn read_archive(root: &Path, input: impl Read) -> anyhow::Result<()> {
    let mut archive = Archive::new(input);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_preserve_ownerships(true);
    let mut any = false;
    for entry in archive.entries()? {
        let mut entry = entry.context("This is not a tar archive")?;
        any = true;
        let path = entry.path()?.into_owned();
        let header = entry.header();
        if path.components().all(|c| c == std::path::Component::CurDir) {
            lchown(
                root,
                Some(header.uid()?.try_into()?),
                Some(header.gid()?.try_into()?),
            )?;
            std::fs::set_permissions(root, Permissions::from_mode(header.mode()?))?;
            continue;
        }
        let kind = header.entry_type();
        if !(kind.is_file()
            || kind.is_dir()
            || kind.is_symlink()
            || kind.is_hard_link()
            || kind.is_gnu_sparse())
        {
            continue;
        }
        anyhow::ensure!(
            entry.unpack_in(root)?,
            "{} is not a path in the volume",
            path.display()
        );
    }
    anyhow::ensure!(any, "The archive is empty");
    // What follows the archive's end, such as padding.
    std::io::copy(&mut archive.into_inner(), &mut std::io::sink())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn what_was_in_a_volume_is_in_it_again() {
        let from = tempfile::tempdir().unwrap();
        let from = from.path();
        std::fs::create_dir_all(from.join("a/b")).unwrap();
        std::fs::write(from.join("a/b/file"), "contents").unwrap();
        std::fs::set_permissions(from.join("a/b/file"), Permissions::from_mode(0o640)).unwrap();
        std::fs::write(from.join("x".repeat(180)), "a long name").unwrap();
        std::fs::hard_link(from.join("a/b/file"), from.join("same")).unwrap();
        symlink("/etc/passwd", from.join("link")).unwrap();
        nix::unistd::mkfifo(&from.join("pipe"), nix::sys::stat::Mode::S_IRWXU).unwrap();
        std::fs::set_permissions(from, Permissions::from_mode(0o750)).unwrap();

        let mut archive = Vec::new();
        write_archive(from, &mut archive).unwrap();
        let to = tempfile::tempdir().unwrap();
        let to = to.path();
        read_archive(to, archive.as_slice()).unwrap();

        assert_eq!(std::fs::read(to.join("a/b/file")).unwrap(), b"contents");
        assert_eq!(
            std::fs::read(to.join("x".repeat(180))).unwrap(),
            b"a long name"
        );
        let (file, same) = (to.join("a/b/file"), to.join("same"));
        let (file, same) = (file.metadata().unwrap(), same.metadata().unwrap());
        assert_eq!(file.ino(), same.ino());
        assert_eq!(file.mode() & 0o777, 0o640);
        assert_eq!(to.metadata().unwrap().mode() & 0o777, 0o750);
        assert_eq!(
            std::fs::read_link(to.join("link")).unwrap(),
            Path::new("/etc/passwd")
        );
        assert!(!to.join("pipe").exists());
    }

    #[test]
    fn half_an_archive_is_not_taken_for_a_whole_one() {
        let from = tempfile::tempdir().unwrap();
        std::fs::write(from.path().join("file"), vec![7; 100_000]).unwrap();
        let mut archive = Vec::new();
        write_archive(from.path(), &mut archive).unwrap();

        let to = tempfile::tempdir().unwrap();
        assert!(read_archive(to.path(), &archive[..60_000]).is_err());
        let to = tempfile::tempdir().unwrap();
        assert!(read_archive(to.path(), &b""[..]).is_err());
        assert!(read_archive(to.path(), &[7; 2048][..]).is_err());

        let (send, input) = mpsc::channel(4);
        send.try_send(ToSession::Input(vec![1, 2, 3])).unwrap();
        drop(send);
        let mut input = Input {
            input,
            chunk: Vec::new(),
            read: 0,
            ended: false,
        };
        assert!(input.read_to_end(&mut Vec::new()).is_err());
    }
}
