//! Which disk the firmware starts next.

use anyhow::Context;
use std::process::Command;

use super::call;
use helper::system::disk;

/// The name of our entry in the firmware's boot menu.
const LABEL: &str = "orchester-os";
const BOOT_LOADER: &str = r"\EFI\systemd\systemd-bootx64.efi";

/// Makes the firmware start `disk` from now on, also while a stick is plugged
/// in that comes first in its order.
pub(super) fn start_next(name: &str) -> anyhow::Result<()> {
    // Entries of an installation before this one may name a disk that is gone.
    for entry in our_entries(&menu()?) {
        call(Command::new("efibootmgr").args([
            "--quiet",
            "--delete-bootnum",
            "--bootnum",
            &entry,
        ]))?;
    }
    let esp = disk::partition_number(name, disk::ESP)?.context("The disk has no ESP")?;
    call(Command::new("efibootmgr").args([
        "--quiet",
        "--create",
        "--disk",
        &format!("/dev/{name}"),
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
    fn finds_only_our_boot_entries() {
        let menu = "BootCurrent: 0001\nBootOrder: 0001,0005\n\
            Boot0001* UEFI QEMU USB\tPciRoot(0x0)\n\
            Boot0005* orchester-os\tHD(1,GPT,b2aa6f20)/\\EFI\\systemd\\systemd-bootx64.efi\n\
            Boot000A  orchester-os\tHD(1,GPT,00000000)\n\
            Boot000B* orchester-os old\tHD(1,GPT,00000000)\n";
        assert_eq!(our_entries(menu), ["0005", "000A"]);
    }
}
