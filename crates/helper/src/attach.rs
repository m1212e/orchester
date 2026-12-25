//! Replicated volumes on this machine (§15): a process of the daemon's user
//! serves the disk as a file over FUSE and sends what is written to the
//! other nodes (`volume::serve`). A loop device makes a block device of it,
//! and its file system is what containers mount.
//!
//! The process outlives this one: an upgrade of the helper does not touch
//! the containers.

use anyhow::Context;
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sys::stat::{Mode, SFlag};
use nix::unistd::{Gid, Uid};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;
use volume::serve::{Progress, Task};
use volume::{VolumeId, wire};

use crate::programs;
use crate::protocol::{AttachedVolume, HelperContainerId, ReplicatedVolume};

/// Where volumes are mounted:
/// `<namespace>/<container>-<replica>/<volume>/{disk,files,process}`. It is
/// empty after the machine starts.
const ATTACHED_DIR: &str = "/run/orchester-volumes";

/// How long the process may take to get hold of the volume.
const START: Duration = Duration::from_secs(60);
/// How long something may keep a mount busy after its container ended.
const BUSY: Duration = Duration::from_secs(10);
/// How long the process may take to send the last writes.
const END: Duration = Duration::from_secs(25);
/// How long the disk may take to answer at all.
const ALIVE: Duration = Duration::from_secs(10);

struct Paths {
    dir: PathBuf,
    /// The file that is the disk.
    disk: PathBuf,
    /// Its file system.
    files: PathBuf,
    /// Locked as long as the process runs.
    process: PathBuf,
}

impl Paths {
    fn of(id: &HelperContainerId, name: &str) -> Self {
        let dir = Path::new(ATTACHED_DIR)
            .join(id.namespace())
            .join(id.containerd_id())
            .join(name);
        Self {
            disk: dir.join("disk"),
            files: dir.join("files"),
            process: dir.join("process"),
            dir,
        }
    }
}

/// The directory with the volume's files, if it is attached.
pub(crate) fn files(id: &HelperContainerId, name: &str) -> anyhow::Result<PathBuf> {
    let files = Paths::of(id, name).files;
    anyhow::ensure!(is_mounted(&files)?, "The volume {name} is not attached");
    Ok(files)
}

/// Mounts a volume, unless it is already.
pub async fn attach(volume: ReplicatedVolume, uid: u32) -> anyhow::Result<()> {
    let ReplicatedVolume { id, name, .. } = &volume;
    anyhow::ensure!(
        types::is_valid_segment(name),
        "{name:?} is not a valid volume name"
    );
    let paths = Paths::of(id, name);
    if is_mounted(&paths.files)? && is_alive(&paths.disk).await {
        return Ok(());
    }
    // What a process that died left, or an attempt that was cut short.
    take_down(&paths, MntFlags::MNT_DETACH).await?;
    let attached = set_up(&volume, &paths, uid)
        .await
        .with_context(|| format!("Could not attach the volume {name}"));
    if attached.is_err() {
        take_down(&paths, MntFlags::MNT_DETACH).await?;
    }
    attached
}

async fn set_up(volume: &ReplicatedVolume, paths: &Paths, uid: u32) -> anyhow::Result<()> {
    std::fs::create_dir_all(&paths.files)?;
    std::fs::set_permissions(ATTACHED_DIR, std::fs::Permissions::from_mode(0o700))?;
    File::create(&paths.disk)?;
    let lock = wait_for_process(paths, START).await?;

    let user = nix::unistd::User::from_uid(Uid::from_raw(uid))?
        .with_context(|| format!("There is no user with uid {uid}"))?;
    let fuse = File::options()
        .read(true)
        .write(true)
        .open("/dev/fuse")
        .context("This kernel has no FUSE, which replicated volumes need")?;
    let options = format!(
        "fd={},rootmode=100000,user_id={},group_id={},allow_other",
        fuse.as_raw_fd(),
        user.uid,
        user.gid
    );
    mount(
        Some("orchester"),
        &paths.disk,
        Some("fuse.orchester"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some(options.as_str()),
    )
    .context("Could not mount the disk")?;
    let (own, other) = std::os::unix::net::UnixStream::pair()?;
    spawn(other, fuse.into(), lock, user.uid, user.gid)?;

    own.set_nonblocking(true)?;
    let mut process = UnixStream::from_std(own)?;
    let task = Task {
        volume: VolumeId(format!("{}/{}", volume.id, volume.name)),
        socket: volume.socket.clone().into(),
        dir: volume.dir.clone().into(),
        size_bytes: volume.size_bytes,
    };
    wire::send(&mut process, &task).await?;
    let formatted = match answer(&mut process).await? {
        Progress::Ready { formatted } => formatted,
        other => anyhow::bail!("unexpected answer: {other:?}"),
    };
    let disk = paths.disk.clone();
    // The kernel lets go of the device once nobody has it open or mounted.
    let (device, _open) = tokio::task::spawn_blocking(move || loop_device(&disk)).await??;
    if !formatted {
        let mut mkfs = tokio::process::Command::new(programs::mkfs_ext4()?);
        // Initialized at once: what is written later costs all nodes.
        mkfs.args(["-q", "-F", "-m", "0", "-E", "lazy_itable_init=0"]);
        run(mkfs.arg(&device)).await?;
    }
    mount(
        Some(&device),
        &paths.files,
        Some("ext4"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOATIME,
        // Gives the space of deleted files back on all nodes.
        Some("discard,errors=remount-ro"),
    )
    .context("Could not mount the volume's file system")?;
    if formatted {
        // It may be meant to be larger now.
        let mut resize = tokio::process::Command::new(programs::resize2fs()?);
        if let Err(e) = run(resize.arg(&device)).await {
            tracing::warn!("the volume {} keeps its size: {e:#}", volume.name);
        }
    } else {
        wire::send(&mut process, &()).await?;
        answer(&mut process).await?;
    }
    Ok(())
}

async fn answer(process: &mut UnixStream) -> anyhow::Result<Progress> {
    let answer = tokio::time::timeout(START, wire::receive(process))
        .await
        .context("The volume is not ready in time")?
        .context("The process that serves the volume ended")?;
    match answer {
        Progress::Failed { message } => anyhow::bail!(message),
        answer => Ok(answer),
    }
}

async fn run(command: &mut tokio::process::Command) -> anyhow::Result<()> {
    let output = command
        .env_clear()
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("Could not run {:?}", command.as_std().get_program()))?;
    anyhow::ensure!(
        output.status.success(),
        "{:?} failed: {}",
        command.as_std().get_program(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Starts the process that serves a volume, as the daemon's user.
fn spawn(
    control: std::os::unix::net::UnixStream,
    fuse: OwnedFd,
    lock: File,
    uid: Uid,
    gid: Gid,
) -> anyhow::Result<()> {
    // Not a path: after an upgrade another version may lie there.
    let mut command = std::process::Command::new("/proc/self/exe");
    command
        .arg("volume-server")
        .arg(fuse.as_raw_fd().to_string())
        .current_dir("/")
        .env_clear()
        .stdin(Stdio::from(OwnedFd::from(control)));
    if let Some(level) = std::env::var_os("RUST_LOG") {
        command.env("RUST_LOG", level);
    }
    /// From `linux/prctl.h`.
    const PR_SET_IO_FLUSHER: libc::c_int = 57;
    let kept = [fuse.as_raw_fd(), lock.as_raw_fd()];
    let prepare = move || {
        for fd in kept {
            // SAFETY: both are open until after the process was started.
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
            fcntl(fd, FcntlArg::F_SETFD(FdFlag::empty()))?;
        }
        // The kernel may need this process to free memory, so it must not
        // wait for that itself. Not allowed in every container.
        // SAFETY: takes a number.
        unsafe { libc::prctl(PR_SET_IO_FLUSHER, 1, 0, 0, 0) };
        nix::unistd::setsid()?;
        nix::unistd::setgroups(&[gid])?;
        nix::unistd::setgid(gid)?;
        nix::unistd::setuid(uid)?;
        nix::sys::prctl::set_no_new_privs()?;
        Ok(())
    };
    // SAFETY: only system calls.
    unsafe { command.pre_exec(prepare) };
    let mut child = command
        .spawn()
        .context("Could not start the process that serves the volume")?;
    // Containers lose their files without it.
    let _ = std::fs::write(format!("/proc/{}/oom_score_adj", child.id()), "-900");
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// A free loop device for the file, open.
fn loop_device(file: &Path) -> anyhow::Result<(PathBuf, File)> {
    const GET_FREE: libc::c_ulong = 0x4c82;
    const CONFIGURE: libc::c_ulong = 0x4c0a;
    const AUTOCLEAR: u32 = 4;
    const DIRECT_IO: u32 = 16;
    const MAJOR: u64 = 7;

    /// `struct loop_config` of `linux/loop.h`.
    #[repr(C)]
    struct LoopConfig {
        fd: u32,
        block_size: u32,
        /// Device, inode, rdevice, offset and size limit.
        numbers: [u64; 5],
        /// Number, encryption type and key size.
        more: [u32; 3],
        flags: u32,
        /// Names, key and initial values.
        rest: [u64; 22],
        reserved: [u64; 8],
    }

    let read_write = |path: &Path, flags: OFlag| {
        std::os::unix::fs::OpenOptionsExt::custom_flags(
            File::options().read(true).write(true),
            flags.bits(),
        )
        .open(path)
        .with_context(|| format!("Could not open {}", path.display()))
    };
    let control = read_write(Path::new("/dev/loop-control"), OFlag::empty())
        .context("This kernel has no loop devices, which replicated volumes need")?;
    let backing = read_write(file, OFlag::O_DIRECT)?;
    loop {
        // SAFETY: takes no argument.
        let number = unsafe { libc::ioctl(control.as_raw_fd(), GET_FREE as _) };
        let number = nix::errno::Errno::result(number).context("There is no free loop device")?;
        let path = PathBuf::from(format!("/dev/loop{number}"));
        if !std::fs::metadata(&path).is_ok_and(|m| m.file_type().is_block_device()) {
            // Without udev nobody makes it.
            let device = nix::sys::stat::makedev(MAJOR, number as u64);
            match nix::sys::stat::mknod(&path, SFlag::S_IFBLK, Mode::from_bits_truncate(0o600), device)
            {
                Ok(()) | Err(nix::errno::Errno::EEXIST) => {}
                Err(e) => return Err(e).with_context(|| format!("Could not make {path:?}")),
            }
        }
        let device = read_write(&path, OFlag::empty())?;
        let config = LoopConfig {
            fd: backing.as_fd().as_raw_fd() as u32,
            block_size: 4096,
            numbers: [0; 5],
            more: [0; 3],
            flags: AUTOCLEAR | DIRECT_IO,
            rest: [0; 22],
            reserved: [0; 8],
        };
        // SAFETY: `config` is what the call reads.
        let configured = unsafe { libc::ioctl(device.as_raw_fd(), CONFIGURE as _, &config) };
        match nix::errno::Errno::result(configured) {
            Ok(_) => return Ok((path, device)),
            // Someone else was faster.
            Err(nix::errno::Errno::EBUSY) => {}
            Err(e) => return Err(e).context("Could not set up the loop device"),
        }
    }
}

/// Unmounts a volume and waits until its last writes are on the other
/// nodes, so that one of them can go on with it.
pub async fn detach(id: &HelperContainerId, name: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        types::is_valid_segment(name),
        "{name:?} is not a valid volume name"
    );
    let paths = Paths::of(id, name);
    if !paths.dir.exists() {
        return Ok(());
    }
    take_down(&paths, MntFlags::empty())
        .await
        .with_context(|| format!("Could not detach the volume {name}"))?;
    wait_for_process(&paths, END)
        .await
        .with_context(|| format!("The volume {name} still sends its last changes"))?;
    std::fs::remove_dir_all(&paths.dir)?;
    for dir in paths.dir.ancestors().skip(1).take(2) {
        // Only if nothing else is in it.
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

async fn take_down(paths: &Paths, flags: MntFlags) -> anyhow::Result<()> {
    for path in [&paths.files, &paths.disk] {
        let begin = Instant::now();
        while is_mounted(path)? {
            match umount2(path, flags) {
                Ok(()) => {}
                Err(nix::errno::Errno::EBUSY) if begin.elapsed() < BUSY => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Could not unmount {}", path.display()));
                }
            }
        }
    }
    Ok(())
}

/// Waits until no process serves the volume, and keeps others from it until
/// the file is closed everywhere.
async fn wait_for_process(paths: &Paths, most: Duration) -> anyhow::Result<File> {
    let begin = Instant::now();
    let file = File::create(&paths.process)?;
    while let Err(e) = file.try_lock() {
        anyhow::ensure!(
            begin.elapsed() < most,
            "An earlier process still serves it ({e})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(file)
}

/// Whether something is mounted at `path`. Does not ask what is mounted.
fn is_mounted(path: &Path) -> anyhow::Result<bool> {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo")?;
    let path = path.to_str().context("not a path in UTF-8")?;
    Ok(mounts
        .lines()
        .any(|line| line.split(' ').nth(4) == Some(path)))
}

/// Whether the process that serves the disk answers.
async fn is_alive(disk: &Path) -> bool {
    let disk = disk.to_owned();
    let asked = tokio::task::spawn_blocking(move || File::open(disk).is_ok());
    matches!(tokio::time::timeout(ALIVE, asked).await, Ok(Ok(true)))
}

/// The volumes that are attached.
pub async fn list() -> anyhow::Result<Vec<AttachedVolume>> {
    let mut attached = Vec::new();
    for (namespace, dir) in crate::volumes::children(Path::new(ATTACHED_DIR))? {
        for (container, dir) in crate::volumes::children(&dir)? {
            let Some(id) = HelperContainerId::from_containerd(&namespace, &container) else {
                continue;
            };
            for (name, _) in crate::volumes::children(&dir)? {
                let paths = Paths::of(&id, &name);
                attached.push(AttachedVolume {
                    usable: is_mounted(&paths.files)? && is_alive(&paths.disk).await,
                    id: id.clone(),
                    name,
                });
            }
        }
    }
    Ok(attached)
}
