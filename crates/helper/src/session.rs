//! Sessions with a container (`types::session`): its output as it writes
//! it, and commands in it. The daemon gets one end of a socket and passes on
//! what goes over it.

use anyhow::Context;
use std::io::{ErrorKind, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::net::unix::pipe;
use tokio::sync::mpsc;
use types::{FromSession, SessionKind, Terminal, ToSession};
use volume::wire;

use crate::containerd::{self, Containerd};
use crate::protocol::HelperContainerId;

/// Where the pipes of running commands are.
const EXEC_DIR: &str = "/run/orchester-exec";
/// How often a followed log is looked at.
const EVERY: Duration = Duration::from_millis(200);
/// How long a log may be gone before following it ends: while a container
/// is replaced, it has none.
const GONE: Duration = Duration::from_secs(10);
/// How long a command that ended may be silent before its output ends.
const SILENT: Duration = Duration::from_millis(500);
/// How much is read and sent at once.
const CHUNK: usize = 32 * 1024;

/// Runs a session and returns the daemon's end of its socket. It ends when
/// the daemon closes that.
pub async fn open(
    containerd: Containerd,
    id: HelperContainerId,
    kind: SessionKind,
) -> anyhow::Result<UnixStream> {
    containerd::validate_id(&id)?;
    let (own, theirs) = UnixStream::pair()?;
    let (mut from_daemon, mut to_daemon) = own.into_split();
    let (input, received) = mpsc::channel(16);
    let (output, mut outgoing) = mpsc::channel::<FromSession>(16);
    let running = async move {
        let ended = match &kind {
            SessionKind::Logs { lines, follow } => {
                let log = containerd::log_path(&id);
                send_log(&log, *lines, *follow, &output).await.map(|()| 0)
            }
            SessionKind::Exec { command, terminal } => {
                exec(
                    &containerd,
                    &id,
                    command,
                    terminal.as_ref(),
                    received,
                    &output,
                )
                .await
            }
        };
        let last = match ended {
            Ok(code) => FromSession::Ended { code },
            Err(e) => FromSession::Failed {
                message: format!("{e:#}"),
            },
        };
        let _ = output.send(last).await;
    };
    tokio::spawn(async move {
        let writer = async {
            while let Some(message) = outgoing.recv().await {
                wire::send(&mut to_daemon, &message).await?;
            }
            anyhow::Ok(())
        };
        tokio::pin!(writer);
        let reader = async {
            while let Ok(message) = wire::receive::<ToSession>(&mut from_daemon).await {
                if input.send(message).await.is_err() {
                    // The command ended; only the end of the socket counts.
                    let mut rest = [0; 1024];
                    while from_daemon.read(&mut rest).await.is_ok_and(|n| n > 0) {}
                    return;
                }
            }
        };
        let running = tokio::spawn(running);
        tokio::select! {
            // All is sent.
            _ = &mut writer => {}
            // Nobody listens any more. Dropping its input ends a command.
            () = reader => {}
        }
        drop(running);
    });
    Ok(theirs)
}

/// Sends the last `lines` lines of a log and then, with `follow`, what is
/// added to it.
async fn send_log(
    path: &Path,
    lines: u32,
    follow: bool,
    output: &mpsc::Sender<FromSession>,
) -> anyhow::Result<()> {
    let mut file = match tokio::fs::File::open(path).await {
        Ok(file) => Some(file),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    let mut tail = Tail::new(lines);
    match tokio::fs::File::open(crate::logs::rotated(path)).await {
        Ok(older) => tail.read(older).await?,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    if let Some(file) = &mut file {
        tail.read(file).await?;
    }
    for chunk in tail.kept.make_contiguous().concat().chunks(CHUNK) {
        if output
            .send(FromSession::Output(chunk.to_vec()))
            .await
            .is_err()
        {
            return Ok(());
        }
    }
    if !follow {
        return Ok(());
    }

    let mut gone_since = None;
    let mut buffer = vec![0; CHUNK];
    while !output.is_closed() {
        let Some(open) = &mut file else {
            file = tokio::fs::File::open(path).await.ok();
            let since = *gone_since.get_or_insert_with(Instant::now);
            if file.is_none() {
                if since.elapsed() > GONE {
                    return Ok(());
                }
                tokio::time::sleep(EVERY).await;
            }
            continue;
        };
        gone_since = None;
        let read = open.read(&mut buffer).await?;
        if read > 0 {
            let chunk = FromSession::Output(buffer[..read].to_vec());
            if output.send(chunk).await.is_err() {
                return Ok(());
            }
            continue;
        }
        // Emptied by the rotation, or a new container's log.
        let own = open.metadata().await?;
        if own.len() < open.stream_position().await? {
            open.seek(SeekFrom::Start(0)).await?;
        }
        match tokio::fs::metadata(path).await {
            Ok(now) if now.ino() == own.ino() => tokio::time::sleep(EVERY).await,
            _ => file = None,
        }
    }
    Ok(())
}

/// The last lines of what it reads, with their ends.
struct Tail {
    lines: usize,
    kept: std::collections::VecDeque<Vec<u8>>,
}

impl Tail {
    fn new(lines: u32) -> Self {
        Self {
            lines: lines as usize,
            kept: Default::default(),
        }
    }

    async fn read(&mut self, file: impl AsyncRead + Unpin) -> anyhow::Result<()> {
        let mut file = tokio::io::BufReader::new(file);
        loop {
            let mut line = Vec::new();
            // Files are at most a few times 10 MiB (`logs::keep_small`).
            if file.read_until(b'\n', &mut line).await? == 0 {
                return Ok(());
            }
            self.kept.push_back(line);
            if self.kept.len() > self.lines {
                self.kept.pop_front();
            }
        }
    }
}

/// The pipes of a command, in a directory only root can read.
struct Pipes(PathBuf);

impl Pipes {
    fn new(exec_id: &str) -> anyhow::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;

        let pipes = Self(Path::new(EXEC_DIR).join(exec_id));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&pipes.0)?;
        for name in ["in", "out", "err"] {
            nix::unistd::mkfifo(&pipes.path(name), nix::sys::stat::Mode::S_IRWXU)?;
        }
        Ok(pipes)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn text(&self, name: &str) -> String {
        self.path(name).display().to_string()
    }
}

impl Drop for Pipes {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs a command in the container until it ends or nobody listens any
/// more, and returns its exit status.
async fn exec(
    containerd: &Containerd,
    id: &HelperContainerId,
    command: &[String],
    terminal: Option<&Terminal>,
    mut input: mpsc::Receiver<ToSession>,
    output: &mpsc::Sender<FromSession>,
) -> anyhow::Result<u32> {
    let exec_id = containerd::new_exec_id();
    let pipes = Pipes::new(&exec_id).context("Could not make the pipes of the command")?;
    // Before the command starts: its side waits for a reader.
    let out = pipe::OpenOptions::new().open_receiver(pipes.path("out"))?;
    let err = pipe::OpenOptions::new().open_receiver(pipes.path("err"))?;
    let stdio = containerd::ExecPipes {
        stdin: pipes.text("in"),
        stdout: pipes.text("out"),
        // A terminal has one output only.
        stderr: match terminal {
            Some(_) => String::new(),
            None => pipes.text("err"),
        },
    };
    let process = containerd
        .start_exec(id, &exec_id, command, terminal, &stdio)
        .await?;
    let mut stdin = Some(pipe::OpenOptions::new().open_sender(pipes.path("in"))?);

    // Says that it runs.
    let _ = output.send(FromSession::Output(Vec::new())).await;

    let wait = process.wait();
    tokio::pin!(wait);
    let (end, ended) = tokio::sync::watch::channel(false);
    let copies = async {
        let errors = async {
            if terminal.is_none() {
                copy(err, output, FromSession::ErrorOutput, ended.clone()).await;
            }
        };
        let out = copy(out, output, FromSession::Output, ended.clone());
        tokio::join!(out, errors)
    };
    tokio::pin!(copies);
    let mut copied = false;
    let code = loop {
        tokio::select! {
            code = &mut wait => break code,
            _ = &mut copies, if !copied => copied = true,
            message = input.recv() => match message {
                Some(ToSession::Input(bytes)) => {
                    if let Some(pipe) = &mut stdin {
                        // Its output must go on, or a command like `cat`
                        // would wait for us and we for it.
                        let write = pipe.write_all(&bytes);
                        tokio::pin!(write);
                        let written = loop {
                            tokio::select! {
                                written = &mut write => break written,
                                _ = &mut copies, if !copied => copied = true,
                                _ = output.closed() => break Ok(()),
                            }
                        };
                        if written.is_err() {
                            stdin = None;
                        }
                    }
                }
                Some(ToSession::EndOfInput) => {
                    stdin = None;
                    process.close_input().await?;
                }
                Some(ToSession::Resize(size)) => process.resize(size).await?,
                None => {
                    process.kill().await;
                    break wait.await;
                }
            }
        }
    };
    let _ = end.send(true);
    if !copied {
        copies.await;
    }
    process.delete().await;
    code
}

/// Sends all that comes out of a pipe. A child that a command left behind
/// may keep it open, so once the command `ended`, silence is its end.
async fn copy(
    mut pipe: pipe::Receiver,
    output: &mpsc::Sender<FromSession>,
    message: impl Fn(Vec<u8>) -> FromSession,
    mut ended: tokio::sync::watch::Receiver<bool>,
) {
    let mut buffer = vec![0; CHUNK];
    loop {
        let silent = async {
            let _ = ended.wait_for(|ended| *ended).await;
            tokio::time::sleep(SILENT).await;
        };
        let read = tokio::select! {
            read = pipe.read(&mut buffer) => read,
            () = silent => return,
        };
        match read {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                if output.send(message(buffer[..read].to_vec())).await.is_err() {
                    return;
                }
            }
        }
    }
}
