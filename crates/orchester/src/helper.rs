//! `orchester helper`: the root service that runs containers for the
//! daemon (§16), how it is installed, and how the daemon's user checks it.

use anyhow::Context;
use clap::{Args, Subcommand};
use helper::{HelperConfig, HelperRequest, HelperResponse};
use std::path::Path;
use std::process::Command;

const UNIT_PATH: &str = "/etc/systemd/system/orchester-helper.service";
const SERVICE_NAME: &str = "orchester-helper";

const UNIT_TEMPLATE: &str = "[Unit]
Description=Orchester privileged helper
After=network-online.target containerd.service
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec_start}
Restart=always
RestartSec=2
Environment=RUST_LOG=info

[Install]
WantedBy=multi-user.target
";

#[derive(Args, Debug)]
#[command(args_conflicts_with_subcommands = true)]
pub struct HelperArgs {
    #[command(subcommand)]
    pub(crate) command: Option<HelperCommand>,
}

#[derive(Subcommand, Debug)]
pub enum HelperCommand {
    /// install the helper as a system service (run as root).
    Install {
        #[arg(long, help = "The user the orchester daemon runs as")]
        user: String,
    },
    /// check that the helper answers the daemon's user.
    Check,
}

pub async fn handle(args: &HelperArgs) -> anyhow::Result<()> {
    match &args.command {
        None => run().await,
        Some(HelperCommand::Install { user }) => {
            install(user, String::new())?;
            println!("Installed the orchester helper for {user}");
            Ok(())
        }
        Some(HelperCommand::Check) => check().await,
    }
}

/// Runs the helper service.
async fn run() -> anyhow::Result<()> {
    if !helper::running_as_root() {
        anyhow::bail!("orchester helper must run as root");
    }
    let config = HelperConfig::load(Path::new(helper::config::CONFIG_PATH))?;
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        served = helper::serve(Path::new(helper::SOCKET), config, helper::service::Service) => served,
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = terminate.recv() => Ok(()),
    }
}

/// Writes the helper's config and system unit and starts it. `root_key` is
/// the cluster's root key when the caller knows it, else empty.
pub(crate) fn install(user: &str, root_key: String) -> anyhow::Result<()> {
    if !helper::running_as_root() {
        anyhow::bail!("orchester helper install must run as root");
    }
    let config = HelperConfig::for_user(user, root_key)?;
    let config_path = Path::new(helper::config::CONFIG_PATH);
    if let Some(dir) = config_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(config_path, config.render()?)
        .with_context(|| format!("Failed to write {}", config_path.display()))?;

    let exe = std::env::current_exe()?;
    std::fs::write(UNIT_PATH, render_unit(&exe.display().to_string()))
        .with_context(|| format!("Failed to write {UNIT_PATH}"))?;
    run_systemctl(&["daemon-reload"])?;
    run_systemctl(&["enable", "--now", SERVICE_NAME])?;
    // `enable --now` leaves a running helper as it is; a reinstall
    // (an upgrade, §16) must run the new binary.
    run_systemctl(&["restart", SERVICE_NAME])
}

/// Asks the helper for its version, as the daemon's user.
async fn check() -> anyhow::Result<()> {
    match helper::request(Path::new(helper::SOCKET), &HelperRequest::Version).await? {
        HelperResponse::Version { version } => {
            println!("Helper {version} is reachable");
            Ok(())
        }
        HelperResponse::Error { message } => anyhow::bail!("The helper refused: {message}"),
    }
}

/// After `orchester init` or `join` on this machine: install the helper
/// with root rights where they are at hand, else say how.
pub(crate) fn install_for_this_user(root_key: String) {
    let user = current_user();
    let installed = if helper::running_as_root() {
        install(&user, root_key).map_err(|e| format!("{e:#}"))
    } else {
        std::env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|exe| {
                // stdout belongs to what the init or join prints for the
                // admin's machine.
                let status = Command::new("sudo")
                    .arg("-n")
                    .arg(exe)
                    .args(["helper", "install", "--user", &user])
                    .stdout(std::process::Stdio::null())
                    .status()
                    .map_err(|e| e.to_string())?;
                if status.success() {
                    Ok(())
                } else {
                    Err(format!("sudo -n failed with {status}"))
                }
            })
    };
    if let Err(e) = installed {
        tracing::debug!(error = %e, "could not install the helper");
        eprintln!(
            "Run `sudo orchester helper install --user {user}` on this machine to let orchester run containers."
        );
    }
}

fn current_user() -> String {
    helper::config::current_user_name()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "root".into())
}

fn run_systemctl(args: &[&str]) -> anyhow::Result<()> {
    // stdout belongs to what `init` and `join` print for the admin's machine.
    let status = Command::new("systemctl")
        .args(args)
        .stdout(std::io::stderr())
        .status()?;
    if !status.success() {
        anyhow::bail!("systemctl {} failed with {}", args.join(" "), status);
    }
    Ok(())
}

fn render_unit(exe_path: &str) -> String {
    UNIT_TEMPLATE.replace("{exec_start}", &format!("{exe_path} helper"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn the_unit_runs_the_helper_and_restarts_always() {
        let unit = render_unit("/usr/local/bin/orchester");
        assert!(unit.contains("ExecStart=/usr/local/bin/orchester helper\n"));
        assert!(unit.contains("Restart=always\n"));
    }

    #[test]
    fn bare_helper_runs_the_service_and_subcommands_parse() {
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            args: HelperArgs,
        }
        assert!(Cli::parse_from(["helper"]).args.command.is_none());
        assert!(matches!(
            Cli::parse_from(["helper", "install", "--user", "felix"]).args.command,
            Some(HelperCommand::Install { user }) if user == "felix"
        ));
        assert!(matches!(
            Cli::parse_from(["helper", "check"]).args.command,
            Some(HelperCommand::Check)
        ));
    }
}
