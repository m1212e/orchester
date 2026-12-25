//! What the header of the encrypted partition says.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::path::Path;

/// The first header of LUKS2: 4 KiB binary, then JSON padded with zeros, by
/// default 16 KiB together.
const HEADER_BYTES: usize = 16 * 1024;
const BINARY_HEADER_BYTES: usize = 4096;

/// Whether a TPM holds a key of the LUKS2 partition at `device`. If not, its
/// key is empty and protects nothing (D19.6).
pub fn sealed_to_a_tpm(device: &Path) -> anyhow::Result<bool> {
    let mut header = vec![0; HEADER_BYTES];
    File::open(device)?.read_exact(&mut header)?;
    sealed(&header)
}

/// Both headers and every key slot lie before the data, by default in the
/// first 16 MiB; a larger header would still lose all its keys' metadata.
const KEY_AREA_BYTES: usize = 16 * 1024 * 1024;

/// Overwrites the headers and the keys of the LUKS2 partition at `device`.
/// Nobody can read the data any more, whatever keys they have.
pub fn destroy_header(device: &Path) -> anyhow::Result<()> {
    let mut device = File::options().read(true).write(true).open(device)?;
    let mut magic = [0; 4];
    device.read_exact(&mut magic)?;
    anyhow::ensure!(magic == *b"LUKS", "This is not a LUKS partition");
    device.rewind()?;
    device.write_all(&vec![0; KEY_AREA_BYTES])?;
    device.sync_all()?;
    Ok(())
}

fn sealed(header: &[u8]) -> anyhow::Result<bool> {
    anyhow::ensure!(
        header.starts_with(b"LUKS\xba\xbe\x00\x02"),
        "The state partition is not encrypted with LUKS2"
    );
    let json = header.get(BINARY_HEADER_BYTES..).unwrap_or_default();
    let text = json.split(|byte| *byte == 0).next().unwrap_or_default();
    Ok(String::from_utf8_lossy(text).contains("\"systemd-tpm2\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_destroyed_header_leaves_no_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state");
        let mut content = vec![7; KEY_AREA_BYTES + 512];
        assert!(std::fs::write(&path, &content).is_ok() && destroy_header(&path).is_err());
        content[..4].copy_from_slice(b"LUKS");
        std::fs::write(&path, &content).unwrap();

        destroy_header(&path).unwrap();
        let left = std::fs::read(&path).unwrap();
        assert_eq!(left.len(), content.len());
        assert!(left[..KEY_AREA_BYTES].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn the_header_says_whether_a_tpm_holds_the_key() {
        let header = |json: &str| {
            let mut header = vec![0; HEADER_BYTES];
            header[..8].copy_from_slice(b"LUKS\xba\xbe\x00\x02");
            header[BINARY_HEADER_BYTES..][..json.len()].copy_from_slice(json.as_bytes());
            header
        };
        let with_tpm = r#"{"tokens":{"0":{"type":"systemd-tpm2","keyslots":["0"]}}}"#;
        assert!(sealed(&header(with_tpm)).unwrap());
        assert!(!sealed(&header(r#"{"tokens":{}}"#)).unwrap());
        assert!(sealed(&[0; HEADER_BYTES]).is_err());
    }
}
