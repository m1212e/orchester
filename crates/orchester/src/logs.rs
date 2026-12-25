//! `orchester logs <container>` (D8.9): the last lines its replicas wrote,
//! from the nodes they run on, and with `--follow` what they write next.

use clap::Args;
use orchester_config::AppConfig;
use std::io::Write;
use std::time::Duration;
use tokio::sync::mpsc;
use types::{ContainerEntry, ContainerPath, FromSession, SessionKind, SessionRequest};
use volume::wire;

use crate::connection::{Connection, Session};
use crate::node_api::NodeApi;
use crate::remote::TargetArgs;
use crate::root_key::RootKeyArgs;

/// How long to wait before looking for a replica again that moved or was
/// lost.
const AGAIN: Duration = Duration::from_secs(2);

#[derive(Args, Debug, Clone)]
pub struct LogsArgs {
    #[arg(help = "The container whose logs to show, as <space>/<name>")]
    pub container: ContainerPath,
    #[arg(long, help = "Only the logs of this replica [default: all replicas]")]
    pub replica: Option<u32>,
    #[arg(
        long,
        short = 'n',
        default_value_t = 100,
        help = "How many of the last lines of each replica to show"
    )]
    pub lines: u32,
    #[arg(
        long,
        short,
        help = "Go on with what the container writes, also after an update or on another node"
    )]
    pub follow: bool,
    #[command(flatten)]
    pub target: TargetArgs,
    /// Signs the session with --iroh.
    #[command(flatten)]
    pub root_key: RootKeyArgs,
}

pub async fn handle(args: &LogsArgs, config: &AppConfig) -> anyhow::Result<()> {
    let (print, mut printed) = mpsc::channel::<Vec<u8>>(64);
    let printer = tokio::task::spawn_blocking(move || {
        let mut stdout = std::io::stdout();
        while let Some(bytes) = printed.blocking_recv() {
            // Whoever read it may have gone, such as `head`.
            if stdout
                .write_all(&bytes)
                .and_then(|()| stdout.flush())
                .is_err()
            {
                std::process::exit(0);
            }
        }
    });

    if args.follow {
        follow_all(args, config, print).await?;
    } else {
        show_all(args, config, print).await?;
    }
    printer.await?;
    Ok(())
}

/// Passes on the last lines of the replicas, one after the other.
async fn show_all(
    args: &LogsArgs,
    config: &AppConfig,
    print: mpsc::Sender<Vec<u8>>,
) -> anyhow::Result<()> {
    let replicas = replicas(args, config).await?;
    let several = replicas.len() > 1;
    for entry in &replicas {
        let mut lines = Lines::new(several.then(|| prefix(entry)), print.clone());
        let shown = show(args, config, entry, args.lines, &mut lines).await;
        lines.end().await;
        match shown {
            // The others may still have something to say.
            Err(e) if several => eprintln!("{}: {e:#}", prefix(entry).trim_end()),
            shown => shown?,
        }
    }
    Ok(())
}

/// Passes on what the replicas write, until they are gone for good.
pub(crate) async fn follow_all(
    args: &LogsArgs,
    config: &AppConfig,
    print: mpsc::Sender<Vec<u8>>,
) -> anyhow::Result<()> {
    let replicas = replicas(args, config).await?;
    let several = replicas.len() > 1;
    let mut following = tokio::task::JoinSet::new();
    for entry in replicas {
        let (args, config) = (args.clone(), config.clone());
        let lines = Lines::new(several.then(|| prefix(&entry)), print.clone());
        following.spawn(async move { follow(&args, &config, entry, lines).await });
    }
    drop(print);
    while let Some(ended) = following.join_next().await {
        ended??;
    }
    Ok(())
}

/// The replicas whose logs are asked for, on the nodes they are placed on.
async fn replicas(args: &LogsArgs, config: &AppConfig) -> anyhow::Result<Vec<ContainerEntry>> {
    let connection = Connection::open(&args.target, &args.root_key, config).await?;
    let containers = connection
        .containers(Some(args.container.space.clone()))
        .await;
    connection.close().await;
    let mut found = of_container(containers?, &args.container, args.replica)?;
    let placed = |entry: &ContainerEntry| entry.node.is_some();
    if !found.iter().any(placed) {
        anyhow::bail!(
            "Replica {} of {} is not placed on any node",
            found[0].replica,
            args.container
        );
    }
    if !args.follow {
        found.retain(placed);
    }
    Ok(found)
}

/// The entries of a container, or of one replica of it. Never none.
pub(crate) fn of_container(
    mut containers: Vec<ContainerEntry>,
    container: &ContainerPath,
    replica: Option<u32>,
) -> anyhow::Result<Vec<ContainerEntry>> {
    containers.retain(|entry| {
        entry.container == *container && replica.is_none_or(|replica| entry.replica == replica)
    });
    if containers.is_empty() {
        match replica {
            Some(replica) => anyhow::bail!("No replica {replica} of {container} is deployed"),
            None => {
                anyhow::bail!("No container {container} is deployed. `orchester ps` lists what is.")
            }
        }
    }
    Ok(containers)
}

/// Shows the logs of a replica until it is gone for good.
async fn follow(
    args: &LogsArgs,
    config: &AppConfig,
    mut entry: ContainerEntry,
    mut lines: Lines,
) -> anyhow::Result<()> {
    let mut last = args.lines;
    let mut told = false;
    loop {
        if entry.node.is_some() {
            match show(args, config, &entry, last, &mut lines).await {
                // Its container is gone, and a new one starts a new log.
                Ok(()) => last = u32::MAX,
                Err(e) if last == args.lines && !told => return Err(e),
                Err(e) => tracing::debug!("lost the logs: {e:#}"),
            }
            lines.end().await;
            told = true;
        }
        loop {
            tokio::time::sleep(AGAIN).await;
            let again = LogsArgs {
                replica: Some(entry.replica),
                ..args.clone()
            };
            match replicas(&again, config).await {
                Ok(found) => {
                    entry = found.into_iter().next().expect("one replica");
                    break;
                }
                Err(e) => tracing::debug!("cannot find the replica: {e:#}"),
            }
        }
    }
}

async fn show(
    args: &LogsArgs,
    config: &AppConfig,
    entry: &ContainerEntry,
    last: u32,
    lines: &mut Lines,
) -> anyhow::Result<()> {
    let Some(node) = &entry.node else {
        return Ok(());
    };
    let request = SessionRequest {
        container: entry.container.clone(),
        replica: entry.replica,
        kind: SessionKind::Logs {
            lines: last,
            follow: args.follow,
        },
    };
    let mut session = Session::open(node, &request, &args.target, &args.root_key, config).await?;
    let ended = loop {
        match wire::receive(&mut session.from).await {
            Ok(FromSession::Output(bytes) | FromSession::ErrorOutput(bytes)) => {
                lines.write(&bytes).await;
            }
            Ok(FromSession::Ended { .. }) => break Ok(()),
            Ok(FromSession::Failed { message }) => break Err(anyhow::anyhow!(message)),
            Err(e) => break Err(e.context("The connection to the node broke")),
        }
    };
    session.close().await;
    ended
}

fn prefix(entry: &ContainerEntry) -> String {
    format!("{}/{} | ", entry.container.name, entry.replica)
}

/// Passes on what a replica writes: as it is, or line by line behind a
/// prefix if there are others.
struct Lines {
    prefix: Option<String>,
    begun: Vec<u8>,
    print: mpsc::Sender<Vec<u8>>,
}

impl Lines {
    fn new(prefix: Option<String>, print: mpsc::Sender<Vec<u8>>) -> Self {
        Self {
            prefix,
            begun: Vec::new(),
            print,
        }
    }

    async fn write(&mut self, bytes: &[u8]) {
        let _ = match &self.prefix {
            None => self.print.send(bytes.to_vec()).await,
            Some(prefix) => {
                let whole = whole_lines(prefix, &mut self.begun, bytes);
                self.print.send(whole).await
            }
        };
    }

    /// Prints a last line without an end.
    async fn end(&mut self) {
        if !self.begun.is_empty() {
            self.write(b"\n").await;
        }
    }
}

/// The lines that `bytes` complete, each behind `prefix`. The rest stays in
/// `begun`.
fn whole_lines(prefix: &str, begun: &mut Vec<u8>, bytes: &[u8]) -> Vec<u8> {
    begun.extend_from_slice(bytes);
    let mut whole = Vec::new();
    let end = begun.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    for line in begun[..end].split_inclusive(|b| *b == b'\n') {
        whole.extend_from_slice(prefix.as_bytes());
        whole.extend_from_slice(line);
    }
    begun.drain(..end);
    whole
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_of_several_replicas_are_never_mixed() {
        let mut begun = Vec::new();

        assert_eq!(whole_lines("web/0 | ", &mut begun, b"on"), b"");
        assert_eq!(
            whole_lines("web/0 | ", &mut begun, b"e\ntwo\nthr"),
            b"web/0 | one\nweb/0 | two\n"
        );
        assert_eq!(begun, b"thr");
    }

    #[test]
    fn a_container_that_is_not_deployed_is_named() {
        let web: ContainerPath = "my-app/web".parse().unwrap();

        let error = of_container(Vec::new(), &web, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("No container my-app/web"), "{error}");
        let error = of_container(Vec::new(), &web, Some(3))
            .unwrap_err()
            .to_string();
        assert!(error.contains("No replica 3 of my-app/web"), "{error}");
    }
}
