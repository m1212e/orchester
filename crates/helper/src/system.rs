//! orchester-os itself (§27): which version runs, and writing the next one
//! to the slot that is not in use (D19.7).

pub mod disk;
pub mod efi;
mod journal;
pub mod luks;
mod slots;

use anyhow::Context;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};

use crate::protocol::HelperResponse;
use crate::release::{OsFile, OsManifest, SignedManifest, release_key};
use nix::fcntl::OFlag;
use nix::sys::stat::Mode;

const NOT_OURS: &str = "This machine does not run orchester-os";
/// The Rust target of the images there are.
const TARGET: &str = "x86_64-unknown-linux-gnu";

/// The kernel images on the ESP, `orchester-os_<version>[+<tries>].efi`.
const UKI_DIR: &str = "EFI/Linux";
const UKI_PREFIX: &str = "orchester-os_";
/// How often systemd-boot starts a new version before it goes back.
const TRIES: u32 = 3;
/// More than any UKI has.
const MAX_UKI_BYTES: u64 = 256 * 1024 * 1024;

/// The version of orchester-os this machine runs.
pub fn running_version() -> anyhow::Result<String> {
    let release = std::fs::read_to_string("/etc/os-release").context(NOT_OURS)?;
    image_version(&release).context(NOT_OURS)
}

fn image_version(os_release: &str) -> Option<String> {
    let value = |key: &str| {
        os_release.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            Some(value.trim_matches('"').to_owned())
        })
    };
    (value("IMAGE_ID")? == "orchester-os").then(|| value("IMAGE_VERSION"))?
}

/// Writes the release `manifest` names from the files in `dir` to the
/// inactive slot; it starts with the next restart.
pub fn install(manifest: &[u8], dir: &Path) -> anyhow::Result<()> {
    let running = running_version()?;
    let manifest = SignedManifest::from_bytes(manifest)?.verify(&release_key())?;
    check_release(&manifest, &running)?;
    let slots = slots::Slots::find()?;
    let esp = disk::MountedEsp::new(&slots.disk)?;
    let [store_uuid, verity_uuid] = slot_uuids(&manifest.roothash);
    write_release(
        &manifest,
        &running,
        dir,
        &slots.inactive.paths(),
        esp.path(),
        || slots.rename_inactive(&store_uuid, &verity_uuid),
    )?;
    esp.close()?;
    tracing::info!(version = manifest.version, "installed a new system");
    Ok(())
}

fn check_release(manifest: &OsManifest, running: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        manifest.target == TARGET,
        "The release is for {}, this machine is {TARGET}",
        manifest.target
    );
    let version = |text: &str| {
        semver::Version::parse(text).with_context(|| format!("{text} is not a valid version"))
    };
    anyhow::ensure!(
        version(&manifest.version)? > version(running)?,
        "Version {} is not newer than {running}, which runs",
        manifest.version
    );
    Ok(())
}

/// The partition UUIDs by which the initrd finds a slot: the two halves of
/// the root hash, first the store's, then that of its hashes.
pub fn slot_uuids(root_hash: &[u8; 32]) -> [String; 2] {
    let uuid = |half: &[u8]| {
        let hex: String = half.iter().map(|byte| format!("{byte:02x}")).collect();
        [
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..],
        ]
        .join("-")
    };
    [uuid(&root_hash[..16]), uuid(&root_hash[16..])]
}

/// The devices of one slot.
struct SlotPaths {
    store: PathBuf,
    verity: PathBuf,
}

/// Writes the slot, then `rename`s its partitions, then adds the kernel
/// image. In this order a failure leaves the ESP as it was, and with it what
/// the machine starts.
fn write_release(
    manifest: &OsManifest,
    running: &str,
    dir: &Path,
    slot: &SlotPaths,
    esp: &Path,
    rename: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let files = Files::open(dir)?;
    // Small enough for memory, so what was checked is what is written.
    anyhow::ensure!(
        manifest.uki.size <= MAX_UKI_BYTES,
        "The kernel image is too large"
    );
    let mut uki = Vec::new();
    files
        .file(&manifest.uki.name)?
        .take(manifest.uki.size + 1)
        .read_to_end(&mut uki)?;
    manifest.uki.check(&uki[..])?;

    copy_checked(
        files.file(&manifest.store.name)?,
        &manifest.store,
        &slot.store,
    )?;
    copy_checked(
        files.file(&manifest.verity.name)?,
        &manifest.verity,
        &slot.verity,
    )?;
    rename()?;
    add_uki(esp, &uki, &manifest.version, running)
}

/// The directory a release was downloaded to. It belongs to the daemon's
/// user, who must not lead the helper to other files with links.
struct Files(std::os::fd::OwnedFd);

impl Files {
    fn open(dir: &Path) -> anyhow::Result<Self> {
        let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
        let dir = nix::fcntl::open(dir, flags, Mode::empty())
            .with_context(|| format!("Could not open {}", dir.display()))?;
        Ok(Self(dir))
    }

    fn file(&self, name: &str) -> anyhow::Result<File> {
        anyhow::ensure!(
            !name.is_empty() && !name.contains('/') && !name.starts_with('.'),
            "{name:?} is not a file name"
        );
        // `O_NONBLOCK`: opening a pipe would wait for its other end.
        let flags = OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
        let file = nix::fcntl::openat(self.0.as_fd(), name, flags, Mode::empty())
            .with_context(|| format!("Could not open {name}"))?;
        let file = File::from(file);
        anyhow::ensure!(file.metadata()?.is_file(), "{name} is not a file");
        Ok(file)
    }
}

/// Copies `from` to the start of the device `to` and checks what was copied.
fn copy_checked(from: File, expected: &OsFile, to: &Path) -> anyhow::Result<()> {
    let mut device = File::options()
        .write(true)
        .open(to)
        .with_context(|| format!("Could not open {}", to.display()))?;
    let copied = Copying {
        // One byte more than expected is enough to tell.
        from: from.take(expected.size.saturating_add(1)),
        to: &mut device,
    };
    expected
        .check(copied)
        .with_context(|| format!("Could not write {}", to.display()))?;
    device.sync_all()?;
    Ok(())
}

/// Reads from `from` and writes everything read to `to`.
struct Copying<'a, R> {
    from: R,
    to: &'a mut File,
}

impl<R: Read> Read for Copying<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.from.read(buffer)?;
        self.to.write_all(&buffer[..read])?;
        Ok(read)
    }
}

/// Adds the kernel image of `version` with its tries, and removes all others
/// but the running one.
fn add_uki(esp: &Path, uki: &[u8], version: &str, running: &str) -> anyhow::Result<()> {
    let dir = esp.join(UKI_DIR);
    let name = format!("{UKI_PREFIX}{version}+{TRIES}.efi");
    // systemd-boot does not look at this name, so a start in between finds
    // no half-written file.
    let new = esp.join("new-version.tmp");
    let mut file = File::create(&new)?;
    file.write_all(uki)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&new, dir.join(&name))?;
    for (other, other_version) in ukis(&dir)? {
        if other != name && other_version != running {
            std::fs::remove_file(dir.join(other))?;
        }
    }
    File::open(&dir)?.sync_all()?;
    Ok(())
}

/// The kernel images in `dir`: file name and version.
fn ukis(dir: &Path) -> anyhow::Result<Vec<(String, String)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some(version) = uki_version(&name) {
            found.push((name.clone(), version.to_owned()));
        }
    }
    Ok(found)
}

/// `1.2.3` of `orchester-os_1.2.3+2-1.efi`.
fn uki_version(name: &str) -> Option<&str> {
    let name = name.strip_prefix(UKI_PREFIX)?.strip_suffix(".efi")?;
    Some(name.split_once('+').map_or(name, |(version, _)| version))
}

/// Whether systemd-boot still counts the starts of `version`: it goes back
/// to the one before if they fail. The file name says so and not the variable
/// `LoaderBootCountPath`, which stays until the next start.
fn is_counted(ukis: &[(String, String)], version: &str) -> bool {
    ukis.iter()
        .any(|(name, of)| of == version && name.contains('+'))
}

/// What the node reports about its system.
pub fn status() -> anyhow::Result<HelperResponse> {
    let version = running_version()?;
    let slots = slots::Slots::find()?;
    let esp = disk::MountedEsp::new(&slots.disk)?;
    let ukis = ukis(&esp.path().join(UKI_DIR))?;
    let counting = is_counted(&ukis, &version);
    let other = ukis
        .into_iter()
        .map(|(_, other)| other)
        .find(|other| *other != version);
    esp.close()?;
    let state =
        disk::partition(&slots.disk, disk::STATE)?.context("There is no state partition")?;
    Ok(HelperResponse::SystemStatus {
        version,
        other,
        counting,
        tpm: efi::measured(),
        secure_boot: efi::secure_boot(),
        encrypted: luks::sealed_to_a_tpm(&state)?,
    })
}

/// Restarts the machine in the ordinary way, services first.
pub fn restart() -> anyhow::Result<()> {
    running_version()?;
    // To systemd this is Ctrl+Alt+Del: it starts `reboot.target`.
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(1),
        nix::sys::signal::Signal::SIGINT,
    )?;
    Ok(())
}

/// The last lines of this machine's journal, see [`journal::read`].
pub fn logs(unit: Option<&str>, lines: u32) -> anyhow::Result<Vec<String>> {
    running_version()?;
    journal::read(unit, lines)
}

/// Destroys what the key of `/var` is made of, and with it everything on it,
/// then powers off at once: an ordinary shutdown would only write more.
pub fn reset() -> anyhow::Result<()> {
    running_version()?;
    let disk = slots::Slots::find()?.disk;
    let state = disk::partition(&disk, disk::STATE)?.context("There is no state partition")?;
    luks::destroy_header(&state)?;
    tracing::warn!("destroyed the data of this machine");
    match nix::sys::reboot::reboot(nix::sys::reboot::RebootMode::RB_POWER_OFF)? {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_logs_of_other_units() {
        for unit in ["sshd", "orchester.service", "--file=/etc/shadow", ""] {
            let error = journal::arguments(Some(unit), 10).unwrap_err().to_string();
            assert!(error.contains("not for the cluster"), "{error}");
        }

        let last = |unit| journal::arguments(unit, 10).unwrap().pop().unwrap();
        assert_eq!(last(Some("kernel")), "_TRANSPORT=kernel");
        assert_eq!(last(Some("orchester")), "_SYSTEMD_UNIT=orchester.service");
        assert_eq!(last(None), "_SYSTEMD_UNIT=containerd.service");
        assert!(
            journal::arguments(None, 5000)
                .unwrap()
                .contains(&"--lines=1000".to_owned())
        );
    }

    /// A downloaded release, a slot and an ESP, all of them files.
    struct Machine {
        dir: tempfile::TempDir,
        manifest: OsManifest,
        slot: SlotPaths,
    }

    impl Machine {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = |name: &str| dir.path().join(name);
            std::fs::create_dir_all(path("release")).unwrap();
            std::fs::create_dir_all(path("esp").join(UKI_DIR)).unwrap();
            let file = |name: &str| {
                let content = format!("content of {name}");
                std::fs::write(path("release").join(name), &content).unwrap();
                OsFile::describe(name, content.as_bytes()).unwrap()
            };
            let manifest = OsManifest {
                version: "1.1.0".into(),
                target: TARGET.into(),
                released_at: 0,
                security: false,
                image: file("image"),
                store: file("store"),
                verity: file("store-verity"),
                uki: file("uki.efi"),
                roothash: [7; 32],
            };
            let slot = SlotPaths {
                store: path("slot-store"),
                verity: path("slot-verity"),
            };
            // A slot is larger than what is written to it.
            for device in [&slot.store, &slot.verity] {
                std::fs::write(device, [b'.'; 100]).unwrap();
            }
            let machine = Self {
                dir,
                manifest,
                slot,
            };
            for uki in ["orchester-os_0.9.0.efi", "orchester-os_1.0.0.efi"] {
                std::fs::write(machine.esp().join(UKI_DIR).join(uki), "old").unwrap();
            }
            machine
        }

        fn esp(&self) -> PathBuf {
            self.dir.path().join("esp")
        }

        fn release(&self) -> PathBuf {
            self.dir.path().join("release")
        }

        /// Installs, and whether the partitions were renamed.
        fn install(&self) -> (anyhow::Result<()>, bool) {
            let mut renamed = false;
            let result = write_release(
                &self.manifest,
                "1.0.0",
                &self.release(),
                &self.slot,
                &self.esp(),
                || {
                    renamed = true;
                    Ok(())
                },
            );
            (result, renamed)
        }

        fn ukis(&self) -> Vec<String> {
            let entries = std::fs::read_dir(self.esp().join(UKI_DIR)).unwrap();
            let mut names: Vec<String> = entries
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    #[test]
    fn refuses_an_older_version() {
        let mut manifest = Machine::new().manifest;
        check_release(&manifest, "1.0.9").unwrap();
        for running in ["1.1.0", "1.2.0", "1.10.0"] {
            let error = check_release(&manifest, running).unwrap_err().to_string();
            assert!(error.contains("not newer"), "{error}");
        }
        manifest.target = "aarch64-unknown-linux-gnu".into();
        assert!(check_release(&manifest, "1.0.0").is_err());
    }

    #[test]
    fn an_update_keeps_the_running_and_the_new_version() {
        let machine = Machine::new();
        let (result, renamed) = machine.install();
        result.unwrap();
        assert!(renamed);
        assert_eq!(
            machine.ukis(),
            ["orchester-os_1.0.0.efi", "orchester-os_1.1.0+3.efi"]
        );
        let store = std::fs::read(&machine.slot.store).unwrap();
        assert!(store.starts_with(b"content of store."));
        assert_eq!(store.len(), 100);
    }

    #[test]
    fn a_wrong_hash_leaves_the_boot_entries_alone() {
        for name in ["store", "store-verity", "uki.efi"] {
            let machine = Machine::new();
            let before = machine.ukis();
            // Of the same length, so only the hash tells.
            let file = machine.release().join(name);
            let content = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, content.to_uppercase()).unwrap();

            let (result, renamed) = machine.install();
            let error = format!("{:#}", result.unwrap_err());
            assert!(error.contains("not the file the release"), "{error}");
            assert!(!renamed);
            assert_eq!(machine.ukis(), before);
        }
    }

    #[test]
    fn follows_no_link_out_of_the_directory() {
        let machine = Machine::new();
        let store = machine.release().join("store");
        let elsewhere = machine.dir.path().join("elsewhere");
        std::fs::rename(&store, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &store).unwrap();
        assert!(machine.install().0.is_err());

        let files = Files::open(&machine.release()).unwrap();
        for name in ["../elsewhere", "", ".."] {
            assert!(files.file(name).is_err());
        }
    }

    #[test]
    fn only_orchester_os_has_a_version() {
        let ours = "ID=nixos\nIMAGE_ID=\"orchester-os\"\nIMAGE_VERSION=\"0.1.0\"\n";
        assert_eq!(image_version(ours).as_deref(), Some("0.1.0"));
        assert_eq!(image_version("ID=debian\n"), None);
        assert_eq!(image_version("IMAGE_ID=x\nIMAGE_VERSION=1\n"), None);
    }

    #[test]
    fn the_slot_is_found_by_the_halves_of_the_root_hash() {
        let mut hash = [0; 32];
        hash[0] = 0x94;
        hash[16] = 0xb6;
        hash[31] = 0xd2;
        assert_eq!(
            slot_uuids(&hash),
            [
                "94000000-0000-0000-0000-000000000000",
                "b6000000-0000-0000-0000-0000000000d2"
            ]
        );
    }

    #[test]
    fn reads_the_version_of_a_kernel_image() {
        assert_eq!(uki_version("orchester-os_1.2.3+2-1.efi"), Some("1.2.3"));
        assert_eq!(uki_version("orchester-os_1.2.3.efi"), Some("1.2.3"));
        assert_eq!(uki_version("windows.efi"), None);
    }

    #[test]
    fn a_version_is_counted_until_it_is_marked_good() {
        let ukis = |names: &[&str]| -> Vec<(String, String)> {
            names
                .iter()
                .map(|name| ((*name).to_owned(), uki_version(name).unwrap().to_owned()))
                .collect()
        };
        let trial = ukis(&["orchester-os_1.0.0.efi", "orchester-os_2.0.0+2-1.efi"]);
        assert!(is_counted(&trial, "2.0.0"));
        assert!(!is_counted(&trial, "1.0.0"));
        let good = ukis(&["orchester-os_1.0.0.efi", "orchester-os_2.0.0.efi"]);
        assert!(!is_counted(&good, "2.0.0"));
    }
}
