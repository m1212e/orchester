//! The disk of a volume as a file: a FUSE file system that is nothing but
//! this one file, for a loop device to make a block device of it.

use fuser::{
    Errno, FallocateFlags, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, INodeNo,
    LockOwner, OpenFlags, ReplyAttr, ReplyData, ReplyEmpty, ReplyOpen, ReplyWrite, ReplyXattr,
    Request, WriteFlags,
};
use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::sync::{Arc, mpsc};
use std::time::{Duration, UNIX_EPOCH};

use crate::primary::{Cluster, Primary};
use crate::wire::CHUNK;

struct Disk<C> {
    primary: Arc<Primary<C>>,
    /// To the thread that flushes: one flush answers all who asked before
    /// it began.
    flushes: mpsc::Sender<ReplyEmpty>,
}

/// Serves the disk over an open `/dev/fuse` until it is unmounted.
pub fn serve<C: Cluster>(primary: Arc<Primary<C>>, fuse: OwnedFd) -> anyhow::Result<()> {
    let (flushes, waiting) = mpsc::channel::<ReplyEmpty>();
    let flusher = primary.clone();
    std::thread::spawn(move || {
        while let Ok(first) = waiting.recv() {
            let replies: Vec<_> = std::iter::once(first).chain(waiting.try_iter()).collect();
            let result = flusher.flush();
            for reply in replies {
                answer(reply, &result);
            }
        }
    });
    let mut config = fuser::Config::default();
    config.acl = fuser::SessionACL::All;
    config.n_threads = Some(4);
    let session = fuser::Session::from_fd(
        Disk { primary, flushes },
        fuse,
        fuser::SessionACL::All,
        config,
    )?;
    session.run()?;
    Ok(())
}

fn answer(reply: ReplyEmpty, result: &std::io::Result<()>) {
    match result {
        Ok(()) => reply.ok(),
        Err(e) => {
            tracing::error!("the volume's disk failed: {e}");
            reply.error(Errno::EIO);
        }
    }
}

impl<C: Cluster> Filesystem for Disk<C> {
    fn init(&mut self, _: &Request, config: &mut fuser::KernelConfig) -> std::io::Result<()> {
        // The error is the most the kernel takes.
        if let Err(most) = config.set_max_write(CHUNK as u32) {
            let _ = config.set_max_write(most);
        }
        Ok(())
    }

    /// The default does the same with a warning in the log.
    fn getxattr(&self, _: &Request, _: INodeNo, _: &OsStr, _: u32, reply: ReplyXattr) {
        reply.error(Errno::ENOSYS);
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        let attr = FileAttr {
            ino,
            size: self.primary.size(),
            blocks: self.primary.size() / 512,
            atime: UNIX_EPOCH,
            mtime: UNIX_EPOCH,
            ctime: UNIX_EPOCH,
            crtime: UNIX_EPOCH,
            kind: FileType::RegularFile,
            perm: 0o600,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        };
        reply.attr(&Duration::from_secs(1), &attr);
    }

    fn open(&self, _: &Request, _: INodeNo, _: OpenFlags, _: bool, reply: ReplyOpen) {
        // The file system on the disk has a cache already.
        reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
    }

    fn read(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        size: u32,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyData,
    ) {
        match self.primary.read(offset, size as usize) {
            Ok(data) => reply.data(&data),
            Err(e) => {
                tracing::error!("reading the volume's disk failed: {e}");
                reply.error(Errno::EIO);
            }
        }
    }

    fn write(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        data: &[u8],
        _: WriteFlags,
        _: OpenFlags,
        _: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        match self.primary.write(offset, data.to_vec()) {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => {
                tracing::error!("writing the volume's disk failed: {e}");
                reply.error(Errno::EIO);
            }
        }
    }

    fn flush(&self, _: &Request, _: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        // This is what every close does, not a flush to disk.
        reply.ok();
    }

    fn fsync(&self, _: &Request, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        if let Err(mpsc::SendError(reply)) = self.flushes.send(reply) {
            reply.error(Errno::EIO);
        }
    }

    fn fallocate(
        &self,
        _: &Request,
        _: INodeNo,
        _: FileHandle,
        offset: u64,
        length: u64,
        mode: FallocateFlags,
        reply: ReplyEmpty,
    ) {
        let empties = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_ZERO_RANGE;
        if mode.intersects(empties) {
            answer(reply, &self.primary.clear(offset, length));
        } else {
            reply.error(Errno::EOPNOTSUPP);
        }
    }
}
