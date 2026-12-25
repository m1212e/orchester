//! The encrypted partition behind `/var`.

use anyhow::Context;
use std::fs::File;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;

use super::{SetupInput, call};
use helper::system::{disk, efi, luks};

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

/// Whether the image is signed. Without the policy the TPM could not tell
/// the next version from any other system.
pub(super) fn has_policy() -> bool {
    Path::new(POLICY_KEY).exists() && Path::new(POLICY_SIGNATURE).exists()
}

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
    let sealed = luks::sealed_to_a_tpm(device)?;
    let options = if sealed {
        format!("tpm2-device=auto,tpm2-signature={POLICY_SIGNATURE},headless=1")
    } else {
        "try-empty-password=1,headless=1".into()
    };
    if !Path::new(OPENED).exists() {
        call(
            Command::new("systemd-cryptsetup")
                .args(["attach", disk::STATE])
                .arg(device)
                .args(["-", &options]),
        )
        .context("The disk's key could not be had")?;
    }
    Ok(if sealed {
        Protection::Tpm {
            secure_boot: efi::secure_boot(),
        }
    } else {
        Protection::None
    })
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
