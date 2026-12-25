//! The files of one copy of a volume, in a directory of their own: `disk`
//! (as large as the volume, sparse), `epoch` (the latest primary that wrote
//! to it) and `position` (up to which write it has everything on disk).

use anyhow::Context;
use nix::fcntl::{Flock, FlockArg};
use std::fs::File;
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use crate::Position;
use crate::wire::CHUNK;

#[cfg(target_os = "linux")]
fn punch_hole(file: &File, offset: u64, len: u64) -> nix::Result<()> {
    use nix::fcntl::{FallocateFlags, fallocate};
    let mode = FallocateFlags::FALLOC_FL_PUNCH_HOLE | FallocateFlags::FALLOC_FL_KEEP_SIZE;
    fallocate(file, mode, offset as i64, len as i64)
}

#[cfg(not(target_os = "linux"))]
fn punch_hole(_: &File, _: u64, _: u64) -> nix::Result<()> {
    Err(nix::errno::Errno::EOPNOTSUPP)
}

pub struct Store {
    dir: PathBuf,
    /// Locked: one process writes to a copy at a time.
    disk: Flock<File>,
    position: File,
}

/// Whether a part of the disk holds anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// Nothing up to this offset.
    Hole {
        until: u64,
    },
    Data,
}

impl Store {
    /// Opens the copy in `dir`, or makes an empty one. Fails if another
    /// process has it open.
    pub fn open(dir: &Path) -> anyhow::Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Could not make {}", dir.display()))?;
        let open = |name: &str| {
            let path = dir.join(name);
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .with_context(|| format!("Could not open {}", path.display()))
        };
        let disk = Flock::lock(open("disk")?, FlockArg::LockExclusiveNonblock)
            .map_err(|(_, e)| e)
            .with_context(|| format!("The copy in {} is in use", dir.display()))?;
        let position = open("position")?;
        File::open(dir)?.sync_all()?;
        Ok(Self {
            dir: dir.to_owned(),
            disk,
            position,
        })
    }

    pub fn size(&self) -> std::io::Result<u64> {
        Ok(self.disk.metadata()?.len())
    }

    /// Makes the disk at least `size_bytes` large.
    pub fn grow(&self, size_bytes: u64) -> std::io::Result<()> {
        if self.size()? < size_bytes {
            self.disk.set_len(size_bytes)?;
            self.disk.sync_all()?;
        }
        Ok(())
    }

    pub fn read(&self, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let mut data = vec![0; len];
        self.disk.read_exact_at(&mut data, offset)?;
        Ok(data)
    }

    pub fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        let end = offset.checked_add(data.len() as u64);
        if end.is_none_or(|end| self.size().is_ok_and(|size| end > size)) {
            return Err(std::io::Error::other("a write beyond the end of the disk"));
        }
        self.disk.write_all_at(data, offset)
    }

    /// Empties a part and gives its space back.
    pub fn clear(&self, offset: u64, len: u64) -> std::io::Result<()> {
        match punch_hole(&self.disk, offset, len) {
            Ok(()) => Ok(()),
            // Not every file system has holes.
            Err(nix::errno::Errno::EOPNOTSUPP) => {
                let zeros = vec![0; CHUNK as usize];
                let mut at = offset;
                while at < offset + len {
                    let part = (offset + len - at).min(CHUNK) as usize;
                    self.write(at, &zeros[..part])?;
                    at += part as u64;
                }
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Whether there is data at `offset`, or how far there is none.
    pub fn part_at(&self, offset: u64) -> std::io::Result<Part> {
        use nix::unistd::{Whence, lseek};
        match lseek(&*self.disk, offset as i64, Whence::SeekData) {
            Ok(data) if data as u64 > offset => Ok(Part::Hole { until: data as u64 }),
            Ok(_) => Ok(Part::Data),
            Err(nix::errno::Errno::ENXIO) => Ok(Part::Hole {
                until: self.size()?,
            }),
            Err(nix::errno::Errno::EINVAL) => Ok(Part::Data),
            Err(e) => Err(e.into()),
        }
    }

    /// Puts what was written on disk.
    pub fn flush(&self) -> std::io::Result<()> {
        self.disk.sync_data()
    }

    /// The epoch of the latest primary that wrote here.
    pub fn epoch(&self) -> anyhow::Result<u64> {
        read_epoch(&self.dir)
    }

    /// Takes writes only from the primary of `epoch` and later ones; on
    /// disk when it returns. `false` if there was a later one already.
    pub fn fence(&self, epoch: u64) -> anyhow::Result<bool> {
        fence(&self.dir, epoch)
    }

    /// Up to where everything is on disk, if the copy is whole.
    pub fn position(&self) -> Option<Position> {
        let mut record = [0; RECORD];
        self.position.read_exact_at(&mut record, 0).ok()?;
        decode(&record)
    }

    /// Notes the position after a flush. Not flushed itself: after a crash
    /// of the machine an earlier one is there, which only repeats writes.
    pub fn set_position(&self, position: Position) -> std::io::Result<()> {
        self.position.write_all_at(&encode(position), 0)
    }

    /// Notes that the copy is not whole; on disk when it returns.
    pub fn forget_position(&self) -> std::io::Result<()> {
        self.position.write_all_at(&[0; RECORD], 0)?;
        self.position.sync_data()
    }

    /// [`Store::set_position`], on disk when it returns.
    pub fn finish(&self, position: Position) -> std::io::Result<()> {
        self.set_position(position)?;
        self.position.sync_data()
    }
}

/// See [`Store::fence`]; also possible while another process has the copy
/// open.
pub fn fence(dir: &Path, epoch: u64) -> anyhow::Result<bool> {
    let known = read_epoch(dir)?;
    if epoch <= known {
        return Ok(epoch == known);
    }
    std::fs::create_dir_all(dir)?;
    let new = dir.join("epoch.new");
    let mut file = File::create(&new)?;
    write!(file, "{epoch}")?;
    file.sync_all()?;
    std::fs::rename(&new, dir.join("epoch"))?;
    File::open(dir)?.sync_all()?;
    Ok(true)
}

fn read_epoch(dir: &Path) -> anyhow::Result<u64> {
    match std::fs::read_to_string(dir.join("epoch")) {
        Ok(text) => text
            .trim()
            .parse()
            .with_context(|| format!("The epoch in {} is damaged", dir.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

/// Epoch, seq and a checksum over both.
const RECORD: usize = 32;

fn encode(position: Position) -> [u8; RECORD] {
    let mut record = [0; RECORD];
    record[..8].copy_from_slice(&position.epoch.to_le_bytes());
    record[8..16].copy_from_slice(&position.seq.to_le_bytes());
    let sum = blake3::hash(&record[..16]);
    record[16..].copy_from_slice(&sum.as_bytes()[..16]);
    record
}

fn decode(record: &[u8; RECORD]) -> Option<Position> {
    let number = |at: usize| u64::from_le_bytes(record[at..at + 8].try_into().expect("8 bytes"));
    let position = Position {
        epoch: number(0),
        seq: number(8),
    };
    (encode(position) == *record).then_some(position)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_keeps_its_position_and_refuses_earlier_primaries() {
        let dir = tempfile::tempdir().unwrap();
        let position = Position { epoch: 3, seq: 7 };
        {
            let store = Store::open(dir.path()).unwrap();
            assert_eq!(store.position(), None);
            assert!(Store::open(dir.path()).is_err(), "one at a time");
            store.finish(position).unwrap();
            assert!(store.fence(3).unwrap());
        }
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.position(), Some(position));
        assert_eq!(store.epoch().unwrap(), 3);
        assert!(store.fence(3).unwrap());
        assert!(!store.fence(2).unwrap());
        store.forget_position().unwrap();
        assert_eq!(store.position(), None);
    }

    #[test]
    fn a_disk_grows_and_keeps_to_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.grow(4 * CHUNK).unwrap();
        store.grow(CHUNK).unwrap();
        assert_eq!(store.size().unwrap(), 4 * CHUNK);

        store.write(CHUNK, b"x").unwrap();
        assert!(store.write(4 * CHUNK, b"x").is_err());
        assert_eq!(store.read(CHUNK, 2).unwrap(), b"x\0");
        store.clear(CHUNK, CHUNK).unwrap();
        assert_eq!(store.read(CHUNK, 2).unwrap(), b"\0\0");
    }
}
