//! `orchester os setup`: gives a machine that started from the node image its
//! disk, its encrypted `/var` and what its seed says (§27, D19.6). Runs as
//! root on every start, before `/var` is mounted.

mod disks;
mod machine;
mod menu;
mod partitions;
mod state;

use anyhow::Context;
use daemon::enroll::Seed;
use disks::{Disk, StartedDisk};
use helper::system::{disk, efi};
use std::io::Write;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// How long a refused setup waits before it looks at the machine again.
const LOOK_AGAIN: Duration = Duration::from_secs(10);

/// Everything the setup decides by.
#[derive(Debug, Clone)]
struct SetupInput {
    /// The disk whose boot loader was started.
    started: StartedDisk,
    /// The seed on that disk.
    seed: Option<Seed>,
    /// The other disks.
    disks: Vec<Disk>,
    /// The firmware measured this start into a TPM.
    tpm: bool,
    secure_boot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Decision {
    /// The started disk is set up: open its `state`.
    Open,
    /// The started disk is the one to stay on: complete its partitions.
    Prepare,
    /// Copy the system from the started stick to this disk. `overwrite`: the
    /// seed names it, so what it holds may go.
    Install { disk: String, overwrite: bool },
    /// Start this disk instead: it holds an installation.
    HandOver { disk: String },
    /// Do nothing and say why.
    Refuse(String),
}

fn decide(input: &SetupInput) -> Decision {
    if input.started.has_state {
        return Decision::Open;
    }
    if let Some(reason) = input.seed.as_ref().and_then(|seed| unmet(seed, input)) {
        return Decision::Refuse(reason);
    }
    if !input.started.removable {
        return Decision::Prepare;
    }
    let Some(seed) = &input.seed else {
        return hand_over(&input.disks);
    };
    // An installation that was interrupted before the stick's seed was wiped.
    // Checked before anything is chosen: this disk may be the named one.
    if let Some(disk) = input.disks.iter().find(|disk| disk.same_seed) {
        return Decision::HandOver {
            disk: disk.name.clone(),
        };
    }
    match target(seed, &input.disks) {
        Ok((disk, overwrite)) => Decision::Install {
            disk: disk.name.clone(),
            overwrite,
        },
        Err(reason) => Decision::Refuse(reason),
    }
}

/// What the seed requires and this machine does not have.
fn unmet(seed: &Seed, input: &SetupInput) -> Option<String> {
    if seed.require_tpm && !input.tpm {
        return Some("This image is for a machine with a TPM, and the firmware offers none".into());
    }
    if seed.require_secure_boot && !input.secure_boot {
        return Some("This image is for a machine with Secure Boot, and it is off".into());
    }
    None
}

fn hand_over(disks: &[Disk]) -> Decision {
    let mut installed = disks.iter().filter(|disk| disk.installed);
    match (installed.next(), installed.next()) {
        (Some(disk), None) => Decision::HandOver {
            disk: disk.name.clone(),
        },
        (None, _) => Decision::Refuse(
            "This stick holds no seed. Write it with `orchester image write`".into(),
        ),
        (Some(_), Some(_)) => Decision::Refuse(
            "Several disks hold orchester-os. Remove the stick and choose one in the firmware"
                .into(),
        ),
    }
}

/// The disk to install to, and whether its content may be overwritten.
fn target<'a>(seed: &Seed, disks: &'a [Disk]) -> Result<(&'a Disk, bool), String> {
    let (disk, overwrite) = match &seed.disk {
        Some(id) => {
            let named = disks.iter().find(|disk| disk.ids.contains(id));
            let disk = named.ok_or_else(|| {
                format!("There is no disk {id}. This machine has: {}", list(disks))
            })?;
            (disk, true)
        }
        None => {
            let empty: Vec<&Disk> = disks
                .iter()
                .filter(|disk| disk.empty && !disk.removable)
                .collect();
            match empty[..] {
                [disk] => (disk, false),
                [] => {
                    return Err(format!(
                        "No internal disk is empty. To overwrite one, name it with \
                         `orchester image write --disk`. This machine has: {}",
                        list(disks)
                    ));
                }
                _ => {
                    return Err(format!(
                        "Several disks are empty. Name one with \
                         `orchester image write --disk`. This machine has: {}",
                        list(disks)
                    ));
                }
            }
        }
    };
    if disk.size < partitions::MIN_DISK_BYTES {
        return Err(format!(
            "The disk {disk} is too small: orchester-os needs {} GB",
            partitions::MIN_DISK_BYTES.div_ceil(1_000_000_000)
        ));
    }
    if disk.block_size != 512 {
        return Err(format!(
            "The disk {disk} has blocks of {} bytes; only 512 are supported yet",
            disk.block_size
        ));
    }
    Ok((disk, overwrite))
}

fn list(disks: &[Disk]) -> String {
    if disks.is_empty() {
        return "no other disk".into();
    }
    let disks: Vec<String> = disks.iter().map(Disk::to_string).collect();
    disks.join(", ")
}

/// Does what [`decide`] says. Returns once `/dev/mapper/state` is there; an
/// installation or a refusal ends with a restart instead.
pub fn run() -> anyhow::Result<()> {
    let result = set_up();
    if let Err(e) = &result {
        // The machine restarts right after this and tries again.
        say(&format!("The setup failed: {e:#}"));
        std::thread::sleep(LOOK_AGAIN);
    }
    result
}

fn set_up() -> anyhow::Result<()> {
    let mut refused = None;
    loop {
        settle()?;
        let input = look()?;
        match decide(&input) {
            Decision::Open => return open(&input),
            Decision::Prepare => {
                say("Preparing this disk");
                partitions::complete(&input.started, state::Protection::choose(&input))?;
                settle()?;
                return open(&input);
            }
            Decision::Install { disk, overwrite } => {
                say(&format!("Installing orchester-os to {disk}"));
                partitions::install(&input.started, &disk, overwrite)?;
                settle()?;
                // In this order: once the machine can start from the disk, the
                // stick must not ask for an installation any more.
                disks::wipe_seed(&input.started.name)?;
                return start_from(&disk);
            }
            Decision::HandOver { disk } => {
                if input.seed.is_some() {
                    disks::wipe_seed(&input.started.name)?;
                }
                return start_from(&disk);
            }
            Decision::Refuse(reason) => {
                // Looks again instead of failing, which would restart the
                // machine before anybody read this.
                if refused.as_ref() != Some(&reason) {
                    say(&reason);
                    refused = Some(reason);
                }
                std::thread::sleep(LOOK_AGAIN);
            }
        }
    }
}

fn look() -> anyhow::Result<SetupInput> {
    let started = disks::started()?;
    let seed = disks::seed_on(&started.name)?;
    Ok(SetupInput {
        disks: disks::others(&started.name, seed.as_ref())?,
        started,
        seed,
        tpm: efi::measured() && state::has_policy(),
        secure_boot: efi::secure_boot(),
    })
}

/// Opens `state` and applies the seed, or what was kept of it.
fn open(input: &SetupInput) -> anyhow::Result<()> {
    let device = disk::partition(&input.started.name, disk::STATE)?
        .context("The disk has no state partition")?;
    if state::attach(&device)? == state::Protection::None {
        say("This node has no usable TPM: its data is not encrypted");
    }
    let mounted = state::Mounted::new()?;
    if let Some(seed) = &input.seed {
        machine::keep(mounted.path(), seed)?;
    }
    machine::apply(mounted.path())?;
    mounted.close()?;
    if input.seed.is_some() {
        // Its content is safe on `state` by now.
        disks::wipe_seed(&input.started.name)?;
    }
    Ok(())
}

fn start_from(disk: &str) -> anyhow::Result<()> {
    menu::start_next(disk)?;
    say(&format!("Restarting from {disk}"));
    call(Command::new("systemctl").args(["reboot", "--force"]))?;
    // The restart ends this process.
    loop {
        std::thread::park();
    }
}

/// Waits until udev knows all disks and partitions.
fn settle() -> anyhow::Result<()> {
    call(Command::new("udevadm").args(["settle", "--timeout=120"]))
}

/// Runs a program of the system; its output goes to the journal.
fn call(command: &mut Command) -> anyhow::Result<()> {
    let name = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .with_context(|| format!("Could not run {name}"))?;
    anyhow::ensure!(status.success(), "{name} failed ({status})");
    Ok(())
}

/// Shows `text` to whoever stands before the machine, on its screen and on
/// its serial console.
fn say(text: &str) {
    println!("{text}");
    for console in ["/dev/tty0", "/dev/ttyS0"] {
        if Path::new(console).exists()
            && let Ok(mut console) = std::fs::File::options().write(true).open(console)
        {
            let _ = write!(console, "\r\norchester-os: {text}\r\n");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> Seed {
        Seed {
            cluster_id: String::new(),
            root_key: String::new(),
            name: "web1".into(),
            peers: Vec::new(),
            enrol_secret: String::new(),
            statement: String::new(),
            disk: None,
            require_tpm: false,
            require_secure_boot: false,
            network: None,
        }
    }

    fn disk(name: &str) -> Disk {
        Disk {
            name: name.into(),
            ids: vec![format!("virtio-{name}")],
            size: 100_000_000_000,
            block_size: 512,
            removable: false,
            empty: true,
            installed: false,
            same_seed: false,
        }
    }

    fn with_data(name: &str) -> Disk {
        Disk {
            empty: false,
            ..disk(name)
        }
    }

    /// Started from a stick with a seed.
    fn stick(disks: Vec<Disk>) -> SetupInput {
        SetupInput {
            started: StartedDisk {
                name: "sda".into(),
                removable: true,
                has_state: false,
            },
            seed: Some(seed()),
            disks,
            tpm: true,
            secure_boot: true,
        }
    }

    fn install(disk: &str, overwrite: bool) -> Decision {
        Decision::Install {
            disk: disk.into(),
            overwrite,
        }
    }

    fn refusal(input: &SetupInput) -> String {
        match decide(input) {
            Decision::Refuse(reason) => reason,
            other => panic!("not refused: {other:?}"),
        }
    }

    #[test]
    fn a_disk_with_data_is_never_chosen() {
        let input = stick(vec![with_data("vda"), disk("vdb")]);
        assert_eq!(decide(&input), install("vdb", false));

        assert!(refusal(&stick(vec![with_data("vda")])).contains("No internal disk is empty"));
        // Nor is another stick, although it is empty.
        let other_stick = Disk {
            removable: true,
            ..disk("sdb")
        };
        assert!(refusal(&stick(vec![other_stick])).contains("No internal disk is empty"));
    }

    #[test]
    fn two_empty_disks_need_a_name() {
        let mut input = stick(vec![disk("vda"), disk("vdb"), with_data("vdc")]);
        assert!(refusal(&input).contains("Several disks are empty"));

        // Naming a disk is the approval to overwrite it.
        for name in ["vdb", "vdc"] {
            input.seed.as_mut().unwrap().disk = Some(format!("virtio-{name}"));
            assert_eq!(decide(&input), install(name, true));
        }
        input.seed.as_mut().unwrap().disk = Some("virtio-gone".into());
        assert!(refusal(&input).contains("no disk virtio-gone"));
    }

    #[test]
    fn a_stick_without_a_seed_hands_over() {
        let installed = |name| Disk {
            installed: true,
            ..with_data(name)
        };
        let mut input = stick(vec![with_data("vda"), installed("vdb"), disk("vdc")]);
        input.seed = None;
        let hand_over = Decision::HandOver { disk: "vdb".into() };
        assert_eq!(decide(&input), hand_over);

        input.disks.push(installed("vdd"));
        assert!(refusal(&input).contains("Several disks hold orchester-os"));
        input.disks.retain(|disk| !disk.installed);
        assert!(refusal(&input).contains("holds no seed"));
    }

    #[test]
    fn an_interrupted_installation_is_continued() {
        let copied = Disk {
            installed: true,
            same_seed: true,
            ..with_data("vda")
        };
        let mut input = stick(vec![copied, disk("vdb")]);
        input.seed.as_mut().unwrap().disk = Some("virtio-vda".into());
        assert_eq!(decide(&input), Decision::HandOver { disk: "vda".into() });
    }

    #[test]
    fn a_missing_tpm_refuses_when_it_is_required() {
        let mut input = stick(vec![disk("vda")]);
        input.tpm = false;
        input.secure_boot = false;
        assert_eq!(decide(&input), install("vda", false));

        input.seed.as_mut().unwrap().require_tpm = true;
        assert!(refusal(&input).contains("with a TPM"));
        input.tpm = true;
        input.seed.as_mut().unwrap().require_secure_boot = true;
        assert!(refusal(&input).contains("with Secure Boot"));

        // The same on a disk that was flashed directly.
        input.started.removable = false;
        assert!(refusal(&input).contains("with Secure Boot"));
        input.secure_boot = true;
        assert_eq!(decide(&input), Decision::Prepare);
    }

    #[test]
    fn a_machine_that_is_set_up_only_opens_its_disk() {
        let mut input = stick(vec![disk("vdb")]);
        input.started.removable = false;
        input.started.has_state = true;
        assert_eq!(decide(&input), Decision::Open);
        // A TPM that is gone shows when `state` is opened, not here.
        input.tpm = false;
        input.seed.as_mut().unwrap().require_tpm = true;
        assert_eq!(decide(&input), Decision::Open);
    }

    #[test]
    fn a_disk_it_cannot_use_is_refused() {
        let small = Disk {
            size: 2_000_000_000,
            ..disk("vda")
        };
        assert!(refusal(&stick(vec![small])).contains("too small"));
        let native_4k = Disk {
            block_size: 4096,
            ..disk("vda")
        };
        assert!(refusal(&stick(vec![native_4k])).contains("4096 bytes"));
    }
}
