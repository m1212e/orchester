mod approve;
mod blob;
mod cluster;
mod connection;
mod daemon;
mod deploy;
mod deployments;
mod discover;
mod exec;
mod helper;
mod id;
mod image;
mod init;
mod install;
mod iroh_client;
mod join;
mod keys;
mod logs;
// Shared by the commands run from the admin's machine.
mod known_nodes;
mod node;
mod node_api;
mod node_user;
mod nodes;
mod op;
mod ops;
#[cfg(target_os = "linux")]
mod os;
mod output;
mod pin;
mod ps;
mod redeploy;
mod registry;
mod remote;
mod rollout;
mod root_key;
mod root_key_cmd;
mod secrets;
mod status;
mod token;
mod undeploy;
mod validate;
#[cfg(target_os = "linux")]
mod volume_server;
mod volumes;

use clap::{Args, CommandFactory, Parser, Subcommand};
use db::Db;
use std::io::IsTerminal;
use std::path::PathBuf;

use crate::cluster::ClusterCommand;
use crate::daemon::DaemonArgs;
use crate::deploy::DeployArgs;
use crate::deployments::DeploymentsArgs;
use crate::discover::DiscoverArgs;
use crate::exec::ExecArgs;
use crate::helper::HelperArgs;
use crate::image::ImageCommand;
use crate::init::InitArgs;
use crate::join::JoinArgs;
use crate::keys::KeysCommand;
use crate::logs::LogsArgs;
use crate::node::NodeCommand;
use crate::nodes::NodesArgs;
use crate::op::OpCommand;
#[cfg(target_os = "linux")]
use crate::os::OsCommand;
use crate::pin::PinCommand;
use crate::ps::PsArgs;
use crate::redeploy::RedeployArgs;
use crate::registry::RegistryCommand;
use crate::root_key_cmd::RootKeyCommand;
use crate::secrets::SecretsCommand;
use crate::status::StatusArgs;
use crate::token::TokenCommand;
use crate::undeploy::UndeployArgs;
use crate::validate::ValidateArgs;
use crate::volumes::VolumesCommand;

#[derive(Parser)]
#[command(name = "orchester", version = ::daemon::VERSION, about = "Peer-to-peer container orchestrator")]
struct Cli {
    #[command(flatten)]
    config: ConfigArgs,
    #[arg(short, long, global = true, help = "Print debug logs")]
    verbose: bool,
    #[command(subcommand)]
    command: Commands,
}

impl Cli {
    /// Whether the command asks or runs the node on this machine. `init`
    /// and `join` do so too, but read files of whoever runs them first.
    fn acts_on_this_node(&self, args: impl IntoIterator<Item = std::ffi::OsString>) -> bool {
        matches!(
            self.command,
            Commands::Daemon { .. } | Commands::Id | Commands::SelfCheck | Commands::Session
        ) || args.into_iter().any(|arg| arg == "--local")
    }

    /// What is logged unless `RUST_LOG` says otherwise. The libraries report
    /// every connection, and as errors what is none, such as an endpoint
    /// that a short command closes.
    fn log_filter(&self) -> String {
        let level = self.default_log_filter();
        let libraries = match (self.verbose, &self.command) {
            (true, _) => return level.to_owned(),
            (false, Commands::Daemon { .. }) => "warn",
            (false, _) => "off",
        };
        let names = [
            "iroh",
            "iroh_blobs",
            "iroh_docs",
            "iroh_gossip",
            "iroh_relay",
            "iroh_util",
            "noq",
            "noq_proto",
            // Says each query it answers.
            "hickory_server",
        ];
        // They repeat for as long as a node has no way to the internet, or
        // another node is off, which the daemon says itself.
        let repeated = "iroh::net_report=error,iroh::address_lookup=error,\
                        iroh::socket::remote_map=error,iroh_docs::engine::live=error";
        names
            .iter()
            .fold(format!("{level},{repeated}"), |all, name| {
                format!("{all},{name}={libraries}")
            })
    }

    /// The log level used unless `RUST_LOG` says otherwise: the daemon
    /// reports what it does, other commands only what went wrong.
    fn default_log_filter(&self) -> &'static str {
        match (self.verbose, &self.command) {
            (true, _) => "debug",
            (false, Commands::Daemon { .. }) => "info",
            (
                false,
                Commands::Helper {
                    helper_args: HelperArgs { command: None },
                },
            ) => "info",
            #[cfg(target_os = "linux")]
            (false, Commands::Os { .. }) => "info",
            (false, _) => "warn",
        }
    }
}

/// Settings every command shares. Each can be given as a flag or as an
/// environment variable; the flag wins.
#[derive(Args, Debug)]
#[command(next_help_heading = "Configuration")]
struct ConfigArgs {
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_CONFIG",
        value_name = "FILE",
        help = "The config file to read [default: ~/.orchester/config.toml, if it exists]"
    )]
    config: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_DATA_DIR",
        help = "Where this node keeps its state [default: the user data directory]"
    )]
    data_dir: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_IROH_PORT",
        help = "The port this node listens on for other nodes and clients [default: 11204]"
    )]
    iroh_port: Option<u16>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_CLIENT_DIR",
        help = "Where this machine keeps what it knows about clusters it manages [default: ~/.orchester]"
    )]
    client_dir: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_CLUSTER_FILE",
        help = "The cluster file to use [default: cluster.toml in the client directory]"
    )]
    cluster_file: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_N0_SERVICES",
        value_name = "BOOL",
        action = clap::ArgAction::Set,
        help = "Use number 0's public relays and address lookup, which help nodes reach each other behind NAT but publish node ids and addresses to n0's servers [default: true, or false once a member runs a relay]"
    )]
    n0_services: Option<bool>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_RUNTIME",
        help = "The container runtime of this node: containerd or podman [default: containerd]"
    )]
    runtime: Option<orchester_config::Runtime>,
    #[arg(
        long,
        global = true,
        env = "ORCHESTER_IDENTITY",
        value_name = "FILE",
        help = "Sign with this OpenSSH private key file instead of the SSH agent (for CI)"
    )]
    identity: Option<PathBuf>,
}

impl ConfigArgs {
    /// Overrides the loaded config with the settings given on the command
    /// line or in the environment.
    fn apply(&self, config: &mut orchester_config::AppConfig) {
        let text = |path: &PathBuf| path.to_string_lossy().into_owned();

        if let Some(data_dir) = &self.data_dir {
            config.data_dir = text(data_dir);
        }
        if let Some(iroh_port) = self.iroh_port {
            config.iroh_port = iroh_port;
        }
        if let Some(client_dir) = &self.client_dir {
            config.client_dir = text(client_dir);
        }
        if let Some(cluster_file) = &self.cluster_file {
            config.cluster_file = Some(text(cluster_file));
        }
        if let Some(n0_services) = self.n0_services {
            config.n0_services = n0_services;
            config.n0_services_given = true;
        }
        if let Some(runtime) = self.runtime {
            config.runtime = runtime;
        }
        if let Some(identity) = &self.identity {
            config.identity = Some(text(identity));
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// initialize a new cluster on this machine, or on another one over SSH. This should be run for the first node of the cluster.
    Init {
        #[command(flatten)]
        init_args: InitArgs,
    },
    /// run the orchester daemon, which listens for connections from peers.
    Daemon {
        #[command(flatten)]
        daemon_args: DaemonArgs,
    },
    /// print this node's id and port, as needed to reach it from another machine.
    Id,
    /// look up a node's id over SSH and remember how to reach it.
    Discover {
        #[command(flatten)]
        discover_args: DiscoverArgs,
    },
    /// join this machine to a cluster with a join token, or join another machine over SSH.
    Join {
        #[command(flatten)]
        join_args: JoinArgs,
    },
    /// manage join tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// manage the nodes of the cluster.
    Node {
        #[command(subcommand)]
        command: NodeCommand,
    },
    /// list the members of the cluster.
    Nodes {
        #[command(flatten)]
        nodes_args: NodesArgs,
    },
    /// deploy the compose.rhai files in a directory to the cluster.
    Deploy {
        #[command(flatten)]
        deploy_args: DeployArgs,
    },
    /// list the deployments of the cluster.
    Deployments {
        #[command(flatten)]
        deployments_args: DeploymentsArgs,
    },
    /// list where the containers of the deployments run.
    Ps {
        #[command(flatten)]
        ps_args: PsArgs,
    },
    /// check the compose.rhai files in a directory without deploying them.
    Validate {
        #[command(flatten)]
        validate_args: ValidateArgs,
    },
    /// remove a deployment from the cluster.
    Undeploy {
        #[command(flatten)]
        undeploy_args: UndeployArgs,
    },
    /// restart every container of a deployment.
    Redeploy {
        #[command(flatten)]
        redeploy_args: RedeployArgs,
    },
    /// watch the cluster in the terminal: its nodes, containers and logs.
    Status {
        #[command(flatten)]
        status_args: StatusArgs,
    },
    /// show the logs of a container, and follow them with -f.
    Logs {
        #[command(flatten)]
        logs_args: LogsArgs,
    },
    /// run a command or a shell in a container.
    Exec {
        #[command(flatten)]
        exec_args: ExecArgs,
    },
    /// pin containers to nodes.
    Pin {
        #[command(subcommand)]
        command: PinCommand,
    },
    /// manage the data containers keep on nodes.
    Volumes {
        #[command(subcommand)]
        command: VolumesCommand,
    },
    /// manage secrets.
    Secrets {
        #[command(subcommand)]
        command: SecretsCommand,
    },
    /// manage the credentials for private registries.
    Registry {
        #[command(subcommand)]
        command: RegistryCommand,
    },
    /// manage the keys that can manage the cluster.
    Keys {
        #[command(subcommand)]
        command: KeysCommand,
    },
    /// manage the cluster's root key.
    RootKey {
        #[command(subcommand)]
        command: RootKeyCommand,
    },
    /// manage the cluster as a whole.
    Cluster {
        #[command(subcommand)]
        command: ClusterCommand,
    },
    /// make the node image for a new machine.
    Image {
        #[command(subcommand)]
        command: ImageCommand,
    },
    /// the privileged helper that runs containers: `helper install`, `helper check`
    /// (without a subcommand, as root: run the helper service).
    Helper {
        #[command(flatten)]
        helper_args: HelperArgs,
    },
    /// print the completions of a shell, e.g. `orchester completions bash > /etc/bash_completion.d/orchester`.
    Completions { shell: clap_complete::Shell },
    /// signed operations, as the CLI hands them to a node over SSH.
    #[command(hide = true)]
    Op {
        #[command(subcommand)]
        command: OpCommand,
    },
    /// files for the blob store, as the CLI hands them to a node over SSH.
    #[command(hide = true)]
    Blob {
        #[command(subcommand)]
        command: blob::BlobCommand,
    },
    /// what the services of the node image run.
    #[command(hide = true)]
    #[cfg(target_os = "linux")]
    Os {
        #[command(subcommand)]
        command: OsCommand,
    },
    /// check that this binary runs here: print its version and target,
    /// read the config and reach the running daemon (D12.4).
    #[command(hide = true)]
    SelfCheck,
    /// carry a session of `logs` or `exec` over SSH.
    #[command(hide = true)]
    Session,
    /// serve a replicated volume; only the helper runs this.
    #[command(hide = true)]
    #[cfg(target_os = "linux")]
    VolumeServer { fuse: i32 },
}

/// `orchester self-check` (D12.4): opens nothing exclusive (the daemon
/// holds the database); the config was read before.
async fn self_check(config: &orchester_config::AppConfig) -> anyhow::Result<()> {
    println!("orchester {} {}", ::daemon::VERSION, ::daemon::TARGET);
    ::daemon::control::node_info(&config.control_socket_path())
        .await
        .map_err(|e| anyhow::anyhow!("Cannot reach the running daemon: {e:#}"))?;
    Ok(())
}

/// For commands that parse their arguments but do nothing yet.
#[allow(dead_code)] // Every command has its logic now; kept for the next.
pub(crate) fn not_implemented(command: &str) -> anyhow::Result<()> {
    anyhow::bail!("`orchester {command}` is not implemented yet")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    // Logs go to stderr; stdout is for command output that scripts and
    // other orchester instances read.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(cli.log_filter())),
        )
        .init();

    // It runs without a configuration or a home, for the helper.
    #[cfg(target_os = "linux")]
    if let Commands::VolumeServer { fuse } = cli.command {
        return volume_server::handle(fuse).await;
    }

    #[cfg(not(target_os = "linux"))]
    if cli.acts_on_this_node(std::env::args_os())
        || matches!(
            &cli.command,
            Commands::Init { init_args } if init_args.target.is_none()
        )
    {
        anyhow::bail!(
            "Only Linux machines can be nodes. From here, name one: `orchester init root@<server>`."
        );
    }

    if cli.acts_on_this_node(std::env::args_os())
        && let Some(user) = node_user::instead_of_root()?
    {
        return Err(user.become_it());
    }

    if let Commands::Completions { shell } = cli.command {
        let mut command = Cli::command();
        clap_complete::generate(shell, &mut command, "orchester", &mut std::io::stdout());
        return Ok(());
    }

    let mut config = orchester_config::AppConfig::load(cli.config.config.as_deref())?;
    cli.config.apply(&mut config);

    // Only commands that run on the node itself open its database.
    match &cli.command {
        Commands::Init { init_args } => init::handle(init_args, &config).await?,
        Commands::Daemon { daemon_args } => {
            // `orchester init` starts the service while the admin may still
            // run short commands that open the database (`orchester id`).
            let db = Db::open_waiting(&config, std::time::Duration::from_secs(10))?;
            daemon::handle(daemon_args, &db, &config).await?
        }
        Commands::Id => id::handle(&config).await?,
        Commands::Discover { discover_args } => discover::handle(discover_args, &config)?,
        Commands::Join { join_args } => join::handle(join_args, &config).await?,
        Commands::Token { command } => token::handle(command, &config)?,
        Commands::Node { command } => node::handle(command, &config).await?,
        Commands::Nodes { nodes_args } => nodes::handle(nodes_args, &config).await?,
        Commands::Deploy { deploy_args } => deploy::handle(deploy_args, &config).await?,
        Commands::Deployments { deployments_args } => {
            deployments::handle(deployments_args, &config).await?
        }
        Commands::Ps { ps_args } => ps::handle(ps_args, &config).await?,
        Commands::Validate { validate_args } => validate::handle(validate_args)?,
        Commands::Undeploy { undeploy_args } => undeploy::handle(undeploy_args, &config).await?,
        Commands::Redeploy { redeploy_args } => redeploy::handle(redeploy_args, &config).await?,
        Commands::Status { status_args } => status::handle(status_args, &config).await?,
        Commands::Logs { logs_args } => logs::handle(logs_args, &config).await?,
        Commands::Exec { exec_args } => exec::handle(exec_args, &config).await?,
        Commands::Session => exec::carry(&config).await?,
        Commands::Pin { command } => pin::handle(command, &config).await?,
        Commands::Registry { command } => registry::handle(command, &config).await?,
        Commands::Volumes { command } => volumes::handle(command, &config).await?,
        Commands::Secrets { command } => secrets::handle(command, &config).await?,
        Commands::Keys { command } => keys::handle(command, &config).await?,
        Commands::RootKey { command } => root_key_cmd::handle(command, &config).await?,
        Commands::Cluster { command } => cluster::handle(command, &config).await?,
        Commands::Helper { helper_args } => helper::handle(helper_args).await?,
        Commands::Op { command } => op::handle(command, &config).await?,
        Commands::Blob { command } => blob::handle(command, &config).await?,
        Commands::Image { command } => image::handle(command, &config).await?,
        #[cfg(target_os = "linux")]
        Commands::Os { command } => os::handle(command, &config).await?,
        // Both ran before the configuration was read.
        #[cfg(target_os = "linux")]
        Commands::VolumeServer { .. } => {}
        Commands::Completions { .. } => {}
        Commands::SelfCheck => self_check(&config).await?,
    }

    Ok(())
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
    fn parses_init_with_remote_target() {
        let cli = Cli::parse_from(["orchester", "init", "admin@server1"]);
        match cli.command {
            super::Commands::Init { init_args } => {
                assert_eq!(init_args.target.as_deref(), Some("admin@server1"));
                assert_eq!(init_args.remote.remote_bin, "orchester");
            }
            _ => panic!("expected Init command"),
        }
    }

    #[test]
    fn parses_discover_with_remote_bin() {
        let cli = Cli::parse_from([
            "orchester",
            "discover",
            "server1",
            "--remote-bin",
            "/opt/orchester",
        ]);
        match cli.command {
            super::Commands::Discover { discover_args } => {
                assert_eq!(discover_args.target, "server1");
                assert_eq!(discover_args.remote.remote_bin, "/opt/orchester");
            }
            _ => panic!("expected Discover command"),
        }
    }

    #[test]
    fn parses_cluster_file_before_or_after_the_command() {
        for args in [
            ["orchester", "--cluster-file", "/tmp/c.toml", "id"],
            ["orchester", "id", "--cluster-file", "/tmp/c.toml"],
        ] {
            let cli = Cli::parse_from(args);
            assert_eq!(
                cli.config.cluster_file,
                Some(std::path::PathBuf::from("/tmp/c.toml"))
            );
        }
    }

    #[test]
    fn parses_the_config_file_before_or_after_the_command() {
        for args in [
            ["orchester", "--config", "/tmp/c.toml", "id"],
            ["orchester", "id", "--config", "/tmp/c.toml"],
        ] {
            let cli = Cli::parse_from(args);
            assert_eq!(
                cli.config.config,
                Some(std::path::PathBuf::from("/tmp/c.toml"))
            );
        }
    }

    #[test]
    fn parses_verbose_before_or_after_the_command() {
        for args in [
            ["orchester", "--verbose", "id"],
            ["orchester", "id", "--verbose"],
            ["orchester", "id", "-v"],
        ] {
            assert!(Cli::parse_from(args).verbose);
        }
        assert!(!Cli::parse_from(["orchester", "id"]).verbose);
    }

    #[test]
    fn only_the_daemon_logs_info_by_default() {
        let filter = |args: &[&str]| {
            Cli::parse_from(["orchester"].into_iter().chain(args.iter().copied()))
                .default_log_filter()
        };

        assert_eq!(filter(&["daemon"]), "info");
        assert_eq!(filter(&["id"]), "warn");
        assert_eq!(filter(&["daemon", "--verbose"]), "debug");
        assert_eq!(filter(&["id", "-v"]), "debug");
    }

    #[test]
    fn config_flags_override_the_loaded_config() {
        let cli = Cli::parse_from([
            "orchester",
            "id",
            "--data-dir",
            "/tmp/data",
            "--iroh-port",
            "4242",
            "--client-dir",
            "/tmp/client",
            "--n0-services",
            "false",
            "--runtime",
            "podman",
        ]);
        let mut config = orchester_config::AppConfig::default();

        cli.config.apply(&mut config);

        assert_eq!(config.data_dir, "/tmp/data");
        assert_eq!(config.iroh_port, 4242);
        assert_eq!(config.client_dir, "/tmp/client");
        assert_eq!(config.cluster_file, None);
        assert!(!config.n0_services);
        assert!(config.n0_services_given);
        assert_eq!(config.runtime, orchester_config::Runtime::Podman);
    }

    #[test]
    fn rejects_an_unknown_runtime() {
        assert!(Cli::try_parse_from(["orchester", "id", "--runtime", "docker"]).is_err());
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
                assert!(matches!(
                    daemon_args.wg_backend,
                    crate::daemon::WgBackend::Kernel
                ));
            }
            _ => panic!("expected Daemon command"),
        }
    }

    #[test]
    fn parses_remote_join() {
        let cli = Cli::parse_from(["orchester", "join", "admin@server2", "--expires", "30m"]);
        match cli.command {
            super::Commands::Join { join_args } => {
                assert_eq!(join_args.target.as_deref(), Some("admin@server2"));
                assert_eq!(
                    join_args.token.expires,
                    std::time::Duration::from_secs(30 * 60)
                );
            }
            _ => panic!("expected Join command"),
        }
    }

    #[test]
    fn parses_join_with_a_token_file() {
        let cli = Cli::parse_from(["orchester", "join", "--token-file", "/tmp/token"]);
        match cli.command {
            super::Commands::Join { join_args } => {
                assert_eq!(
                    join_args.token_file,
                    Some(std::path::PathBuf::from("/tmp/token"))
                );
            }
            _ => panic!("expected Join command"),
        }
    }

    #[test]
    fn join_takes_no_token_on_the_command_line() {
        assert!(Cli::try_parse_from(["orchester", "join", "--token", "abc"]).is_err());
    }

    #[test]
    fn token_generate_needs_the_node() {
        assert!(Cli::try_parse_from(["orchester", "token", "generate"]).is_err());
    }

    #[test]
    fn join_needs_a_target_or_a_token() {
        assert!(Cli::try_parse_from(["orchester", "join"]).is_err());
    }

    #[test]
    fn join_rejects_a_target_and_a_token_together() {
        assert!(
            Cli::try_parse_from(["orchester", "join", "server2", "--token-file", "/tmp/t"])
                .is_err()
        );
    }

    #[test]
    fn parses_node_remove() {
        let node_id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        let cli = Cli::parse_from([
            "orchester",
            "node",
            "remove",
            &node_id.to_string(),
            "--local",
        ]);
        match cli.command {
            super::Commands::Node {
                command: crate::node::NodeCommand::Remove { remove_args },
            } => {
                assert_eq!(remove_args.node_id, node_id);
                assert!(remove_args.target.local);
            }
            _ => panic!("expected node remove"),
        }
    }

    #[test]
    fn node_remove_rejects_local_and_via_together() {
        let node_id = iroh::SecretKey::from_bytes(&[7; 32]).public().to_string();
        assert!(
            Cli::try_parse_from([
                "orchester",
                "node",
                "remove",
                &node_id,
                "--local",
                "--via",
                "server1"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_the_commands_that_are_not_implemented_yet() {
        let node_id = iroh::SecretKey::from_bytes(&[7; 32]).public().to_string();
        for args in [
            vec!["deploy", "./my-app"],
            vec!["validate", "./my-app"],
            vec!["undeploy", "my-app"],
            vec!["redeploy", "my-app"],
            vec!["status"],
            vec!["logs", "my-app/api"],
            vec!["node", "drain", &node_id],
            vec!["node", "drain", &node_id, "--cancel"],
            vec!["node", "cordon", &node_id],
            vec!["pin", "set", "my-app/api", "node-1"],
            vec!["pin", "set", "my-app/api", "--auto"],
            vec!["pin", "clear", "my-app/api"],
            vec!["pin", "show", "my-app/api"],
            vec!["secrets", "set", "my-app/db_password"],
            vec!["secrets", "list"],
            vec!["secrets", "list", "my-app"],
            vec!["secrets", "delete", "my-app/db_password"],
            vec!["keys", "add", "ci"],
            vec!["keys", "add", "ci", "--pubkey", "/tmp/ci.pub"],
            vec!["keys", "list"],
            vec!["keys", "revoke", "ci"],
            vec!["cluster", "upgrade", "--version", "1.2.0"],
            vec!["cluster", "upgrade", "--status"],
            vec!["cluster", "upgrade", "--rollback"],
        ] {
            let parsed = Cli::try_parse_from(["orchester"].into_iter().chain(args.iter().copied()));
            assert!(
                parsed.is_ok(),
                "`orchester {}` did not parse",
                args.join(" ")
            );
        }
    }

    #[test]
    fn pin_set_needs_a_node_or_auto() {
        assert!(Cli::try_parse_from(["orchester", "pin", "set", "my-app/api"]).is_err());
    }

    #[test]
    fn pin_set_rejects_a_node_and_auto_together() {
        assert!(
            Cli::try_parse_from(["orchester", "pin", "set", "my-app/api", "node-1", "--auto"])
                .is_err()
        );
    }

    #[test]
    fn upgrade_needs_exactly_one_action() {
        assert!(Cli::try_parse_from(["orchester", "cluster", "upgrade"]).is_err());
        assert!(
            Cli::try_parse_from(["orchester", "cluster", "upgrade", "--status", "--rollback"])
                .is_err()
        );
    }

    #[test]
    fn a_command_without_logic_fails_with_not_implemented() {
        let error = super::not_implemented("status").unwrap_err();
        assert_eq!(
            error.to_string(),
            "`orchester status` is not implemented yet"
        );
    }

    #[test]
    fn commands_about_this_node_are_told_from_those_about_the_cluster() {
        let acts = |args: &[&str]| {
            let args = ["orchester"].iter().chain(args);
            Cli::parse_from(args.clone()).acts_on_this_node(args.map(|arg| (*arg).into()))
        };
        assert!(acts(&["id"]) && acts(&["session"]) && acts(&["nodes", "--local"]));
        assert!(!acts(&["nodes"]) && !acts(&["init"]) && !acts(&["helper"]));
    }

    #[test]
    fn parses_nodes_local() {
        let cli = Cli::parse_from(["orchester", "nodes", "--local"]);
        match cli.command {
            super::Commands::Nodes { nodes_args } => assert!(nodes_args.target.local),
            _ => panic!("expected nodes"),
        }
    }

    #[test]
    fn nodes_rejects_local_and_via_together() {
        assert!(
            Cli::try_parse_from(["orchester", "nodes", "--local", "--via", "server1"]).is_err()
        );
    }

    #[test]
    fn rejects_unknown_command() {
        assert!(Cli::try_parse_from(["orchester", "bogus"]).is_err());
    }
}
