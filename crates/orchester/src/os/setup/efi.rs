//! What the firmware and systemd-boot say in EFI variables, and which disk
//! the firmware starts next.

use anyhow::Context;
use std::path::Path;
use std::process::Command;

use super::{call, disks};

const VARIABLES: &str = "/sys/firmware/efi/efivars";
/// The variables of systemd-boot and its stub.
const LOADER: &str = "4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
/// The variables of the UEFI specification.
const GLOBAL: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";

/// The name of our entry in the firmware's boot menu.
const LABEL: &str = "orchester-os";
const BOOT_LOADER: &str = r"\EFI\systemd\systemd-bootx64.efi";

/// A variable's value, without the attributes in its first four bytes.
fn variable(name: &str, vendor: &str) -> Option<Vec<u8>> {
    let path = Path::new(VARIABLES).join(format!("{name}-{vendor}"));
    Some(std::fs::read(path).ok()?.get(4..)?.to_vec())
}

/// The UUID of the ESP whose boot loader was started.
pub(super) fn started_esp() -> anyhow::Result<String> {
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
pub(super) fn measured() -> bool {
    variable("StubPcrKernelImage", LOADER).is_some() && Path::new("/dev/tpmrm0").exists()
}

pub(super) fn secure_boot() -> bool {
    variable("SecureBoot", GLOBAL).as_deref() == Some(&[1])
}

/// Makes the firmware start `disk` from now on, also while a stick is plugged
/// in that comes first in its order.
pub(super) fn start_next(disk: &str) -> anyhow::Result<()> {
    // Entries of an installation before this one may name a disk that is gone.
    for entry in our_entries(&menu()?) {
        call(Command::new("efibootmgr").args([
            "--quiet",
            "--delete-bootnum",
            "--bootnum",
            &entry,
        ]))?;
    }
    let esp = disks::partition_number(disk, "esp")?.context("The disk has no ESP")?;
    call(Command::new("efibootmgr").args([
        "--quiet",
        "--create",
        "--disk",
        &format!("/dev/{disk}"),
        "--part",
        &esp.to_string(),
        "--label",
        LABEL,
        "--loader",
        BOOT_LOADER,
    ]))?;
    let entry = our_entries(&menu()?)
        .pop()
        .context("The firmware did not keep the boot entry")?;
    call(Command::new("efibootmgr").args(["--quiet", "--bootnext", &entry]))
}

fn menu() -> anyhow::Result<String> {
    let output = Command::new("efibootmgr")
        .output()
        .context("Could not run efibootmgr")?;
    anyhow::ensure!(output.status.success(), "efibootmgr failed");
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// The numbers of our entries in `efibootmgr`'s output, whose lines look like
/// `Boot0005* orchester-os<tab>HD(1,GPT,…)`.
fn our_entries(menu: &str) -> Vec<String> {
    menu.lines()
        .filter_map(|line| {
            let (number, rest) = line.strip_prefix("Boot")?.split_at_checked(4)?;
            let label = rest.strip_prefix('*').unwrap_or(rest).trim_start();
            let ours = label.split('\t').next()? == LABEL;
            let valid = number.bytes().all(|b| b.is_ascii_hexdigit());
            (ours && valid).then(|| number.to_owned())
        })
        .collect()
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

    #[test]
    fn finds_only_our_boot_entries() {
        let menu = "BootCurrent: 0001\nBootOrder: 0001,0005\n\
            Boot0001* UEFI QEMU USB\tPciRoot(0x0)\n\
            Boot0005* orchester-os\tHD(1,GPT,b2aa6f20)/\\EFI\\systemd\\systemd-bootx64.efi\n\
            Boot000A  orchester-os\tHD(1,GPT,00000000)\n\
            Boot000B* orchester-os old\tHD(1,GPT,00000000)\n";
        assert_eq!(our_entries(menu), ["0005", "000A"]);
    }
}
