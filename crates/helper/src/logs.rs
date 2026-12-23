//! Keeps the containers' output files small. containerd's shim appends to
//! them, so the helper copies the end of a file that grew too large to
//! `<file>.1` and empties it in place.

use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The size a file may reach, and how much of it is kept in `<file>.1`.
const MAX_BYTES: u64 = 10 << 20;

/// How often the files are looked at.
const EVERY: Duration = Duration::from_secs(15);

/// Where the older part of the output in `log` is.
pub fn rotated(log: &Path) -> PathBuf {
    let mut name = log.as_os_str().to_owned();
    name.push(".1");
    name.into()
}

/// Rotates the files under `dir` (`<namespace>/<container>.log`) forever.
pub async fn keep_small(dir: PathBuf) {
    let mut interval = tokio::time::interval(EVERY);
    loop {
        interval.tick().await;
        let dir = dir.clone();
        let _ = tokio::task::spawn_blocking(move || rotate_all(&dir, MAX_BYTES)).await;
    }
}

fn rotate_all(dir: &Path, max: u64) {
    let entries = |dir: &Path| {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
    };
    for file in entries(dir).flat_map(|namespace| entries(&namespace).collect::<Vec<_>>()) {
        if file.extension().is_none_or(|extension| extension != "log") {
            continue;
        }
        if let Err(e) = rotate(&file, max) {
            tracing::warn!(file = %file.display(), error = %e, "could not shorten a container's log");
        }
    }
}

/// Moves the last `max` bytes of `log` to `<log>.1` if it is larger. What
/// the container writes in between is lost.
fn rotate(log: &Path, max: u64) -> std::io::Result<()> {
    if std::fs::metadata(log)?.len() <= max {
        return Ok(());
    }
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(log)?;
    file.seek(SeekFrom::End(-(max as i64)))?;
    let mut older = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(rotated(log))?;
    // Bounded, as the container may write faster than this reads.
    std::io::copy(&mut (&mut file).take(2 * max), &mut older)?;
    file.set_len(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn a_large_log_is_emptied_and_its_end_kept() {
        let dir = tempfile::tempdir().unwrap();
        let namespace = dir.path().join("orchester-app");
        std::fs::create_dir(&namespace).unwrap();
        let log = namespace.join("web.log");
        // As the shim does: one descriptor, appending.
        let mut shim = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(&log)
            .unwrap();
        shim.write_all(b"0123456789").unwrap();

        rotate_all(dir.path(), 10);
        assert!(!rotated(&log).exists());

        shim.write_all(b"abcde").unwrap();
        rotate_all(dir.path(), 10);
        assert_eq!(std::fs::read(rotated(&log)).unwrap(), b"56789abcde");
        shim.write_all(b"new").unwrap();
        assert_eq!(std::fs::read(&log).unwrap(), b"new");
    }
}
