//! What the firmware and systemd-boot say in EFI variables.

use anyhow::Context;
use std::path::{Path, PathBuf};

const VARIABLES: &str = "/sys/firmware/efi/efivars";
/// The variables of systemd-boot and its stub.
const LOADER: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
/// The variables of the UEFI specification.
const GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

fn path(name: &str, vendor: &str) -> PathBuf {
    Path::new(VARIABLES).join(format!("{name}-{vendor}"))
}

/// A variable's value, without the attributes in its first four bytes.
fn variable(name: &str, vendor: &str) -> Option<Vec<u8>> {
    Some(std::fs::read(path(name, vendor)).ok()?.get(4..)?.to_vec())
}

/// The UUID of the ESP whose boot loader was started.
pub fn started_esp() -> anyhow::Result<String> {
    let value = variable("LoaderDevicePartUUID", LOADER)
        .context("The boot loader did not say which disk it started from")?;
    decode(&value).context("The boot loader named no valid partition")
}

fn decode(value: &[u8]) -> Option<String> {
    let units: Vec<u16> = value
        .as_chunks()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .take_while(|unit| *unit != 0)
        .collect();
    let text = String::from_utf16(&units).ok()?.to_ascii_lowercase();
    let valid = !text.is_empty() && text.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    valid.then_some(text)
}

/// Whether there is a TPM to bind a key to. The device alone does not say so:
/// with a firmware that does not know its TPM nothing was measured (S5).
pub fn measured() -> bool {
    path("StubPcrKernelImage", LOADER).exists() && Path::new("/dev/tpmrm0").exists()
}

pub fn secure_boot() -> bool {
    variable("SecureBoot", GLOBAL).as_deref() == Some(&[1])
}

/// Whether systemd-boot still counts the starts of the running version: it
/// goes back to the one before if they fail.
pub fn counting() -> bool {
    path("LoaderBootCountPath", LOADER).exists()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_partition_the_loader_names() {
        let value: Vec<u8> = "DAC4058A-2FC0\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode(&value).as_deref(), Some("dac4058a-2fc0"));
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(b".\0.\0/\0"), None);
    }
}
