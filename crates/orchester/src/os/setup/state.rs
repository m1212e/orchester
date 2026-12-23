//! The encrypted partition behind `/var`.

use anyhow::Context;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

use super::{SetupInput, call};

/// The opened partition; `/var` is mounted from it.
const OPENED: &str = "/dev/mapper/state";
/// Where the setup looks into it before that.
const MOUNT_POINT: &str = "/run/orchester-os/state";
const EMPTY_KEY: &str = "/run/orchester-os/empty-key";

/// What the image's stub put there: the policy by which the TPM gives out
/// the key to every version signed with the policy's key, and only until
/// `sysinit.target`.
const POLICY_KEY: &str = "/run/systemd/tpm2-pcr-public-key.pem";
const POLICY_SIGNATURE: &str = "/run/systemd/tpm2-pcr-signature.json";

/// What keeps the key of `state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Protection {
    /// The TPM, bound to the state of Secure Boot if that is on.
    Tpm { secure_boot: bool },
    /// Nothing: the key is empty, to keep one layout.
    None,
}

impl Protection {
    pub(super) fn choose(input: &SetupInput) -> Self {
        if input.tpm {
            Self::Tpm {
                secure_boot: input.secure_boot,
            }
        } else {
            Self::None
        }
    }

    /// `Encrypt=` in `systemd-repart`'s definition.
    pub(super) fn encrypt(self) -> &'static str {
        match self {
            Self::Tpm { .. } => "tpm2",
            Self::None => "key-file",
        }
    }

    pub(super) fn repart_arguments(self) -> anyhow::Result<Vec<String>> {
        Ok(match self {
            Self::Tpm { secure_boot } => vec![
                "--tpm2-device=auto".into(),
                // PCR 7 says nothing without Secure Boot, and would change
                // when somebody turns it on.
                format!("--tpm2-pcrs={}", if secure_boot { "7" } else { "" }),
                format!("--tpm2-public-key={POLICY_KEY}"),
                "--tpm2-public-key-pcrs=11".into(),
            ],
            Self::None => {
                std::fs::create_dir_all(Path::new(EMPTY_KEY).parent().unwrap_or(Path::new("/")))?;
                File::options()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(0o600)
                    .open(EMPTY_KEY)?;
                vec![format!("--key-file={EMPTY_KEY}")]
            }
        })
    }
}

/// Opens the partition at `device` as [`OPENED`], by what its header says,
/// and returns what protects it.
pub(super) fn attach(device: &Path) -> anyhow::Result<Protection> {
    let mut header = vec![0; HEADER_BYTES];
    File::open(device)?.read_exact(&mut header)?;
    let sealed = sealed_to_a_tpm(&header)?;
    let options = if sealed {
        format!("tpm2-device=auto,tpm2-signature={POLICY_SIGNATURE},headless=1")
    } else {
        "try-empty-password=1,headless=1".into()
    };
    if !Path::new(OPENED).exists() {
        call(
            Command::new("systemd-cryptsetup")
                .args(["attach", STATE_NAME])
                .arg(device)
                .args(["-", &options]),
        )
        .context("The disk's key could not be had")?;
    }
    Ok(if sealed {
        Protection::Tpm {
            secure_boot: super::efi::secure_boot(),
        }
    } else {
        Protection::None
    })
}

const STATE_NAME: &str = "state";

/// The first header of LUKS2: 4 KiB binary, then JSON padded with zeros, by
/// default 16 KiB together.
const HEADER_BYTES: usize = 16 * 1024;
const BINARY_HEADER_BYTES: usize = 4096;

/// Whether a TPM holds a key of the LUKS2 partition that starts with
/// `header`.
fn sealed_to_a_tpm(header: &[u8]) -> anyhow::Result<bool> {
    anyhow::ensure!(
        header.starts_with(b"LUKS\xba\xbe\x00\x02"),
        "The state partition is not encrypted with LUKS2"
    );
    let json = header.get(BINARY_HEADER_BYTES..).unwrap_or_default();
    let text = json.split(|byte| *byte == 0).next().unwrap_or_default();
    Ok(String::from_utf8_lossy(text).contains("\"systemd-tpm2\""))
}

/// `state`, mounted for the setup alone.
pub(super) struct Mounted;

impl Mounted {
    pub(super) fn new() -> anyhow::Result<Self> {
        std::fs::create_dir_all(MOUNT_POINT)?;
        call(Command::new("mount").args(["-t", "ext4", OPENED, MOUNT_POINT]))?;
        Ok(Self)
    }

    pub(super) fn path(&self) -> &Path {
        Path::new(MOUNT_POINT)
    }

    /// Writes everything to the disk and takes it away again.
    pub(super) fn close(self) -> anyhow::Result<()> {
        call(Command::new("umount").arg(MOUNT_POINT))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_header_says_whether_a_tpm_holds_the_key() {
        let header = |json: &str| {
            let mut header = vec![0; HEADER_BYTES];
            header[..8].copy_from_slice(b"LUKS\xba\xbe\x00\x02");
            header[BINARY_HEADER_BYTES..][..json.len()].copy_from_slice(json.as_bytes());
            header
        };
        let sealed = r#"{"tokens":{"0":{"type":"systemd-tpm2","keyslots":["0"]}}}"#;
        assert!(sealed_to_a_tpm(&header(sealed)).unwrap());
        assert!(!sealed_to_a_tpm(&header(r#"{"tokens":{}}"#)).unwrap());
        assert!(sealed_to_a_tpm(&[0; HEADER_BYTES]).is_err());
    }
}
