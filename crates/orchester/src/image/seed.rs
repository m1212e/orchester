//! The partition of an image that holds its seed.
// Only the node image reads seeds, and it is Linux.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use anyhow::Context;
use daemon::enroll::Seed;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};

/// The label of the partition and the file on it.
const PARTITION: &str = "seed";
const FILE: &str = "seed.toml";

/// More than any image has; keeps a broken partition table from asking for
/// all memory.
const MAX_PARTITION_BYTES: u64 = 256 * 1024 * 1024;

/// Where the seed partition of `disk` starts, and its length, in bytes.
pub(super) fn partition(
    disk: &mut (impl Read + Write + Seek + std::fmt::Debug),
) -> anyhow::Result<(u64, u64)> {
    let block = gpt::disk::LogicalBlockSize::Lb512;
    disk.rewind()?;
    let table = gpt::GptConfig::new()
        .writable(false)
        .logical_block_size(block)
        .open_from_device(&mut *disk)
        .context("The image has no partition table")?;
    let partition = table
        .partitions()
        .values()
        .find(|partition| partition.name == PARTITION)
        .context("The image has no seed partition")?;
    let (start, length) = (partition.bytes_start(block)?, partition.bytes_len(block)?);
    anyhow::ensure!(
        length <= MAX_PARTITION_BYTES,
        "The seed partition is too large"
    );
    Ok((start, length))
}

/// The seed partition's content.
fn read_partition(
    disk: &mut (impl Read + Write + Seek + std::fmt::Debug),
) -> anyhow::Result<(u64, Vec<u8>)> {
    let (start, length) = partition(disk)?;
    let mut content = vec![0; length.try_into()?];
    disk.seek(SeekFrom::Start(start))?;
    disk.read_exact(&mut content)?;
    Ok((start, content))
}

/// Puts `seed` on the image in `disk`. The partition gets a new file system:
/// the image's own is a FAT32 smaller than the standard allows, which the
/// crate does not open.
pub(super) fn write(
    disk: &mut (impl Read + Write + Seek + std::fmt::Debug),
    seed: &Seed,
) -> anyhow::Result<()> {
    let (start, length) = partition(disk)?;
    let mut content = vec![0; length.try_into()?];
    fatfs::format_volume(
        Cursor::new(&mut content),
        fatfs::FormatVolumeOptions::new().volume_label(*b"SEED       "),
    )?;
    {
        let files = fatfs::FileSystem::new(Cursor::new(&mut content), fatfs::FsOptions::new())?;
        let mut file = files.root_dir().create_file(FILE)?;
        file.write_all(seed.render()?.as_bytes())?;
        file.flush()?;
    }
    disk.seek(SeekFrom::Start(start))?;
    disk.write_all(&content)?;
    Ok(())
}

/// The seed on the image in `disk`; none if [`write`] put none there, or if
/// it was wiped.
pub(crate) fn read(
    disk: &mut (impl Read + Write + Seek + std::fmt::Debug),
) -> anyhow::Result<Option<Seed>> {
    let (_, mut content) = read_partition(disk)?;
    let Ok(files) = fatfs::FileSystem::new(Cursor::new(&mut content), fatfs::FsOptions::new())
    else {
        return Ok(None);
    };
    let Ok(mut file) = files.root_dir().open_file(FILE) else {
        return Ok(None);
    };
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // Without toml's own message: it quotes the line, maybe the key.
    let seed = toml::from_str(&text).map_err(|_| anyhow::anyhow!("The seed is not valid"))?;
    Ok(Some(seed))
}

/// Overwrites the whole seed partition with zeros.
pub(crate) fn wipe(disk: &mut (impl Read + Write + Seek + std::fmt::Debug)) -> anyhow::Result<()> {
    let (start, length) = partition(disk)?;
    disk.seek(SeekFrom::Start(start))?;
    std::io::copy(&mut std::io::repeat(0).take(length), disk)?;
    disk.flush()?;
    Ok(())
}
