mod daemon;
mod init;
mod node_registry;
mod service;

use clap::{Args, Parser, Subcommand};
use db::Db;

use crate::daemon::DaemonArgs;
use crate::init::InitArgs;

#[derive(Parser)]
#[command(name = "orchester", about = "Peer-to-peer container orchestrator")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Args, Debug)]
struct GlobalArgs {
    #[arg(name = "peer", long, short, help = "The peer to connect to", value_parser = parse_host)]
    peer: Option<url::Host<String>>,
}

fn parse_host(s: &str) -> Result<url::Host<String>, String> {
    url::Host::parse(s).map_err(|e| e.to_string())
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// initialize a new cluster. This should be run on the first node of the cluster.
    Init {
        // #[command(flatten)]
        // global: GlobalArgs,

        #[command(flatten)]
        init_args: InitArgs,
    },
    /// run the orchester daemon, which listens for connections from peers.
    Daemon {
        #[command(flatten)]
        daemon_args: DaemonArgs,
    },
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use clap::Parser;

    #[test]
    fn parses_init_with_pubkey_flag() {
        let cli = Cli::parse_from(["orchester", "init", "--pubkey", "/tmp/key.pub"]);
        match cli.command {
            super::Commands::Init { init_args } => {
                assert_eq!(
                    init_args.pubkey,
                    Some(std::path::PathBuf::from("/tmp/key.pub"))
                );
            }
            _ => panic!("expected Init command"),
        }
    }

    #[test]
    fn parses_daemon_with_default_wg_backend() {
        let cli = Cli::parse_from(["orchester", "daemon"]);
        match cli.command {
            super::Commands::Daemon { daemon_args } => {
                assert!(matches!(
                    daemon_args.wg_backend,
                    crate::daemon::WgBackend::Boringtun
                ));
            }
            _ => panic!("expected Daemon command"),
        }
    }

    #[test]
    fn parses_daemon_with_explicit_wg_backend() {
        let cli = Cli::parse_from(["orchester", "daemon", "--wg-backend", "kernel"]);
        match cli.command {
            super::Commands::Daemon { daemon_args } => {
                assert!(matches!(daemon_args.wg_backend, crate::daemon::WgBackend::Kernel));
            }
            _ => panic!("expected Daemon command"),
        }
    }

    #[test]
    fn rejects_unknown_command() {
        assert!(Cli::try_parse_from(["orchester", "bogus"]).is_err());
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let cli = Cli::parse();

    let config = config::AppConfig::load()?;
    let db = Db::open(&config)?;

    match &cli.command {
        Commands::Init { init_args } => init::handle(init_args, &db).await?,
        Commands::Daemon { daemon_args } => daemon::handle(daemon_args, &db, &config).await?,
    }

    Ok(())
}
