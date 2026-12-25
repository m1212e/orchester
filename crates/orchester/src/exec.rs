//! `orchester exec <container> [-- <command>…]`: runs a command in a
//! container, or a shell to look around in it.

use clap::Args;
use orchester_config::AppConfig;
use ratatui::crossterm::terminal;
use std::io::{IsTerminal, Read, Write};
use tokio::sync::mpsc;
use types::{
    ContainerPath, FromSession, SessionKind, SessionRequest, Terminal, TerminalSize, ToSession,
};
use volume::wire;

use crate::connection::{Connection, Session};
use crate::node_api::NodeApi;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

/// The best shell the image has.
const SHELL: [&str; 3] = [
    "sh",
    "-c",
    "command -v bash >/dev/null && exec bash; exec sh",
];

#[derive(Args, Debug)]
pub struct ExecArgs {
    #[arg(help = "The container to run the command in, as <space>/<name>")]
    pub container: ContainerPath,
    #[arg(
        last = true,
        help = "The command and its arguments, after `--` [default: a shell]"
    )]
    pub command: Vec<String>,
    #[arg(long, help = "The replica to run it in [default: the first that runs]")]
    pub replica: Option<u32>,
    #[arg(
        long,
        short = 'n',
        help = "Give the command no input, as in a loop that reads its own"
    )]
    pub no_input: bool,
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

/// Runs the command and ends with its exit status.
pub async fn handle(args: &ExecArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (node, replica) = find(args, config).await?;
    let terminal =
        (!args.no_input && std::io::stdin().is_terminal() && std::io::stdout().is_terminal())
            .then(size)
            .flatten()
            .map(|size| Terminal {
                name: std::env::var("TERM").unwrap_or_else(|_| "xterm".to_owned()),
                size,
            });
    let command = match args.command.is_empty() {
        true => SHELL.map(str::to_owned).to_vec(),
        false => args.command.clone(),
    };
    let request = SessionRequest {
        container: args.container.clone(),
        replica,
        kind: SessionKind::Exec {
            command,
            terminal: terminal.clone(),
        },
    };
    let session = Session::open(&node, &request, &args.target, &args.root_key, config).await?;
    let ended = run(session, terminal.is_some(), args.no_input).await;
    // The thread that reads the input may still wait for some.
    match ended {
        Ok(code) => std::process::exit(i32::try_from(code).unwrap_or(1)),
        Err(e) => {
            eprintln!("Error: {e:#}");
            std::process::exit(1);
        }
    }
}

/// The node and number of the replica to run the command in.
async fn find(args: &ExecArgs, config: &AppConfig) -> anyhow::Result<([u8; 32], u32)> {
    let connection = Connection::open(&args.target, &args.root_key, config).await?;
    let containers = connection
        .containers(Some(args.container.space.clone()))
        .await;
    connection.close().await;
    let found = crate::logs::of_container(containers?, &args.container, args.replica)?;
    let runs = |status| {
        use types::ContainerStatus::{Running, Starting, Unhealthy};
        matches!(status, Some(Running | Starting | Unhealthy))
    };
    found
        .iter()
        .find(|entry| runs(entry.status))
        .and_then(|entry| Some((entry.node?, entry.replica)))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} does not run. `orchester ps {}` says why.",
                args.container,
                args.container.space
            )
        })
}

fn size() -> Option<TerminalSize> {
    let (columns, rows) = terminal::size().ok()?;
    Some(TerminalSize { columns, rows })
}

/// The terminal passes every key on, until this is dropped.
struct RawMode;

impl RawMode {
    fn new() -> anyhow::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

async fn run(mut session: Session, in_terminal: bool, no_input: bool) -> anyhow::Result<u32> {
    let (send, mut to_send) = mpsc::channel::<ToSession>(16);
    if no_input {
        send.send(ToSession::EndOfInput).await?;
    } else if !in_terminal {
        read_input(send.clone());
    }
    let mut raw = None;
    let mut resized =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
    let mut from = session.from;
    let (received, mut messages) = mpsc::channel(16);
    tokio::spawn(async move {
        loop {
            let message = wire::receive::<FromSession>(&mut from).await;
            let last = message.is_err();
            if received.send(message).await.is_err() || last {
                return;
            }
        }
    });
    loop {
        tokio::select! {
            message = messages.recv() => match message {
                Some(Ok(FromSession::Output(bytes))) => {
                    // Only once it runs: until then, ssh may ask something.
                    if in_terminal && raw.is_none() {
                        raw = Some(RawMode::new()?);
                        read_input(send.clone());
                    }
                    print(std::io::stdout(), &bytes)?;
                }
                Some(Ok(FromSession::ErrorOutput(bytes))) => print(std::io::stderr(), &bytes)?,
                Some(Ok(FromSession::Ended { code })) => return Ok(code),
                Some(Ok(FromSession::Failed { message })) => anyhow::bail!(message),
                Some(Err(_)) | None => anyhow::bail!("The connection to the node broke"),
            },
            Some(message) = to_send.recv() => {
                wire::send(&mut session.to, &message).await?;
            }
            _ = resized.recv(), if in_terminal => {
                if let Some(size) = size() {
                    wire::send(&mut session.to, &ToSession::Resize(size)).await?;
                }
            }
        }
    }
}

fn print(mut to: impl Write, bytes: &[u8]) -> anyhow::Result<()> {
    to.write_all(bytes)?;
    to.flush()?;
    Ok(())
}

/// Passes the input on from a thread of its own, as reading it blocks.
fn read_input(send: mpsc::Sender<ToSession>) {
    std::thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        loop {
            let message = match std::io::stdin().read(&mut buffer) {
                Ok(0) | Err(_) => ToSession::EndOfInput,
                Ok(read) => ToSession::Input(buffer[..read].to_vec()),
            };
            let last = message == ToSession::EndOfInput;
            if send.blocking_send(message).is_err() || last {
                return;
            }
        }
    });
}

/// `orchester session`: carries a session on this machine's daemon over its
/// input and output, for `logs` and `exec` over SSH.
pub async fn carry(config: &AppConfig) -> anyhow::Result<()> {
    let (mut from, mut to) = crate::connection::connect_here(config).await?.into_split();
    let (mut stdin, mut stdout) = (tokio::io::stdin(), tokio::io::stdout());
    tokio::select! {
        copied = tokio::io::copy(&mut from, &mut stdout) => {
            copied?;
        }
        // The admin's side is gone.
        _ = tokio::io::copy(&mut stdin, &mut to) => {}
    }
    use tokio::io::AsyncWriteExt;
    stdout.flush().await?;
    // The read from the input may still wait, which would keep the process.
    std::process::exit(0)
}
