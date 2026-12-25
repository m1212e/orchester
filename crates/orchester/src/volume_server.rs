//! `orchester volume-server`: the process that serves a replicated volume.
//! Only the helper starts it, with a socket to itself as its input and an
//! open `/dev/fuse`.

use std::os::fd::{AsFd, FromRawFd, OwnedFd, RawFd};

pub async fn handle(fuse: RawFd) -> anyhow::Result<()> {
    nix::fcntl::fcntl(
        // SAFETY: the call fails if nothing is open there.
        unsafe { std::os::fd::BorrowedFd::borrow_raw(fuse) },
        nix::fcntl::FcntlArg::F_GETFD,
    )
    .map_err(|_| anyhow::anyhow!("Only the helper runs this command"))?;
    // SAFETY: it is open, and nothing else in this process uses it.
    let fuse = unsafe { OwnedFd::from_raw_fd(fuse) };
    let helper = std::io::stdin().as_fd().try_clone_to_owned()?;
    volume::serve::run(helper.into(), fuse).await
}
