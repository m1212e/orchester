//! `orchester helper`: the root service that runs containers for the
//! daemon (§16), how it is installed, and how the daemon's user checks it.

use anyhow::Context;
use clap::{Args, Subcommand};
use helper::protocol::{HelperContainerId, HelperContainerSpec};
use helper::{HelperConfig, HelperRequest, HelperResponse};
use std::path::{Path, PathBuf};
use std::process::Command;

const UNIT_PATH: &str = "/etc/systemd/system/orchester-helper.service";
/// Where the helper's own copy of the binary goes. The binary the daemon
/// runs from belongs to the daemon's user (an upgrade replaces it), so root
/// must never run that one.
const BINARY_PATH: &str = "/usr/local/libexec/orchester-helper";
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
# The processes that serve replicated volumes outlive the helper.
KillMode=process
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
    /// let containers mount a directory of this machine, and what is below
    /// it, with `host_path` (run as root).
    AllowHostPath {
        #[arg(help = "The directory, e.g. /srv/media")]
        path: PathBuf,
    },
    /// check that the helper answers the daemon's user.
    Check {
        #[arg(
            long,
            value_name = "REF",
            help = "Also pull this image, run it for 2 s and remove it again"
        )]
        image: Option<String>,
        #[arg(
            long,
            help = "Also list the containers the helper runs for orchester, one `<space>/<name>/<replica> <status>` per line"
        )]
        list: bool,
    },
}

pub async fn handle(args: &HelperArgs) -> anyhow::Result<()> {
    match &args.command {
        None => run().await,
        Some(HelperCommand::Install { user }) => {
            install(user, String::new())?;
            println!("Installed the orchester helper for {user}");
            Ok(())
        }
        Some(HelperCommand::AllowHostPath { path }) => {
            let path = allow_host_path(path, Path::new(helper::config::CONFIG_PATH))?;
            run_systemctl(&["restart", SERVICE_NAME])?;
            println!("Containers on this node may now use {}", path.display());
            Ok(())
        }
        Some(HelperCommand::Check { image, list }) => {
            check(image.as_deref()).await?;
            if *list {
                print!("{}", list_containers().await?);
            }
            Ok(())
        }
    }
}

#[cfg(not(target_os = "linux"))]
async fn run() -> anyhow::Result<()> {
    anyhow::bail!("The helper runs on Linux only")
}

/// Runs the helper service.
#[cfg(target_os = "linux")]
async fn run() -> anyhow::Result<()> {
    if !helper::running_as_root() {
        anyhow::bail!("orchester helper must run as root");
    }
    let config = HelperConfig::load(Path::new(helper::config::CONFIG_PATH))?;
    helper::programs::configure(&config);
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let service = helper::service::Service::new(&config);
    if let Err(e) = service.resume_paused().await {
        tracing::warn!("could not look for paused containers: {e:#}");
    }
    tokio::spawn(helper::logs::keep_small(helper::containerd::LOG_DIR.into()));
    tokio::select! {
        served = helper::serve(Path::new(helper::SOCKET), config, service) => served,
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
    let mut config = HelperConfig::for_user(user, root_key)?;
    let config_path = Path::new(helper::config::CONFIG_PATH);
    // What root allowed stays allowed when the helper is installed again.
    if let Ok(previous) = HelperConfig::load(config_path) {
        config.host_paths = previous.host_paths;
    }
    if let Some(dir) = config_path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(config_path, config.render()?)
        .with_context(|| format!("Failed to write {}", config_path.display()))?;

    copy_binary(&std::env::current_exe()?, Path::new(BINARY_PATH))?;
    std::fs::write(UNIT_PATH, render_unit(BINARY_PATH))
        .with_context(|| format!("Failed to write {UNIT_PATH}"))?;
    run_systemctl(&["daemon-reload"])?;
    run_systemctl(&["enable", "--now", SERVICE_NAME])?;
    // `enable --now` leaves a running helper as it is; a reinstall
    // (an upgrade, §16) must run the new binary.
    run_systemctl(&["restart", SERVICE_NAME])
}

/// Adds a directory to the ones containers may use, and returns its real
/// path.
fn allow_host_path(path: &Path, config_path: &Path) -> anyhow::Result<PathBuf> {
    let real = std::fs::canonicalize(path)
        .with_context(|| format!("There is no {} on this machine", path.display()))?;
    anyhow::ensure!(real.is_dir(), "{} is not a directory", real.display());
    let text = real.to_string_lossy();
    types::check_host_path(&text).map_err(anyhow::Error::msg)?;
    let mut config = HelperConfig::load(config_path)?;
    if !config.host_paths.contains(&real) {
        config.host_paths.push(real.clone());
        std::fs::write(config_path, config.render()?).with_context(|| {
            format!(
                "Failed to write {} (run this as root)",
                config_path.display()
            )
        })?;
    }
    Ok(real)
}

/// Puts a copy of `source` at `target`, owned by the caller (root) and
/// writable by nobody else, replacing an older one that may be running.
fn copy_binary(source: &Path, target: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if source == target {
        return Ok(());
    }
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let new = target.with_extension("new");
    // A new file: writing to an existing one would keep its owner.
    match std::fs::remove_file(&new) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    std::fs::copy(source, &new)
        .and_then(|_| std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| std::fs::rename(&new, target))
        .with_context(|| format!("Failed to write {}", target.display()))
}

/// Asks the helper for its version, as the daemon's user, and runs an
/// image if one is given.
async fn check(image: Option<&str>) -> anyhow::Result<()> {
    match ask(HelperRequest::Version).await? {
        HelperResponse::Version { version } => println!("Helper {version} is reachable"),
        other => anyhow::bail!("The helper answered {other:?} to Version"),
    }
    let Some(image) = image else {
        return Ok(());
    };

    let id = HelperContainerId {
        space: "helper-check".parse()?,
        name: "check".into(),
        replica: 0,
    };
    // What an interrupted check may have left behind.
    ask_done(HelperRequest::Delete { id: id.clone() }).await?;
    ask_done(HelperRequest::PullImage {
        image: image.into(),
    })
    .await?;
    let spec = HelperContainerSpec {
        image: image.into(),
        ..Default::default()
    };
    ask_done(HelperRequest::CreateContainer {
        id: id.clone(),
        spec,
    })
    .await?;
    let ran = run_for_a_while(&id).await;
    let deleted = ask_done(HelperRequest::Delete { id }).await;
    ran?;
    deleted?;
    println!("ran {image}");
    Ok(())
}

/// The containers the helper runs, one `<space>/<name>/<replica> <status>`
/// per line, sorted.
async fn list_containers() -> anyhow::Result<String> {
    let containers = match ask(HelperRequest::List).await? {
        HelperResponse::Containers { containers } => containers,
        other => anyhow::bail!("The helper answered {other:?} to List"),
    };
    let mut lines: Vec<String> = containers
        .iter()
        .map(|container| {
            let id = &container.id;
            format!(
                "{}/{}/{} {:?}\n",
                id.space, id.name, id.replica, container.status
            )
        })
        .collect();
    lines.sort();
    Ok(lines.concat())
}

/// Starts the check's container, sees it running after 2 s and stops it.
async fn run_for_a_while(id: &HelperContainerId) -> anyhow::Result<()> {
    ask_done(HelperRequest::Start { id: id.clone() }).await?;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let status = match ask(HelperRequest::Status { id: id.clone() }).await? {
        HelperResponse::Status { status } => status,
        other => anyhow::bail!("The helper answered {other:?} to Status"),
    };
    if status != types::ContainerStatus::Running {
        let mut logs = helper::client::Responses::open(
            Path::new(helper::SOCKET),
            &HelperRequest::Logs { id: id.clone() },
        )
        .await?;
        let mut output = String::new();
        while let Some(HelperResponse::LogLine { line }) = logs.next().await? {
            output.push_str(&line);
            output.push('\n');
        }
        anyhow::bail!("The container is {status:?} after 2 s, not running. Its output:\n{output}");
    }
    ask_done(HelperRequest::Stop {
        id: id.clone(),
        timeout_secs: 2,
    })
    .await
}

/// Sends a request to the helper; its `Error` becomes an error.
async fn ask(request: HelperRequest) -> anyhow::Result<HelperResponse> {
    match helper::request(Path::new(helper::SOCKET), &request).await? {
        HelperResponse::Error { message } => anyhow::bail!("The helper refused: {message}"),
        response => Ok(response),
    }
}

async fn ask_done(request: HelperRequest) -> anyhow::Result<()> {
    match ask(request).await? {
        HelperResponse::Done => Ok(()),
        other => anyhow::bail!("The helper answered {other:?}"),
    }
}

/// After `orchester init` or `join` on this machine: install the helper
/// with root rights where they are at hand, else say how.
pub(crate) fn install_for_this_user(root_key: String) {
    let user = current_user();
    if !helper::running_as_root() && answers() {
        // `scripts/install.sh` installed it.
        return;
    }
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

/// Whether a helper of this version serves this user.
fn answers() -> bool {
    let version = tokio::task::block_in_place(|| {
        tokio::runtime::Handle::current().block_on(ask(HelperRequest::Version))
    });
    matches!(version, Ok(HelperResponse::Version { version }) if version == ::daemon::VERSION)
}

fn current_user() -> String {
    helper::config::current_user_name()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "root".into())
}

fn run_systemctl(args: &[&str]) -> anyhow::Result<()> {
    // stdout belongs to what `init` and `join` print for the admin's machine.
    let status = Command::new("systemctl")
        .arg("--quiet")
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
    fn the_helper_gets_its_own_copy_of_the_binary() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("orchester");
        let target = dir.path().join("libexec/orchester-helper");
        std::fs::write(&source, "one").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o777)).unwrap();

        copy_binary(&source, &target).unwrap();
        std::fs::write(&source, "two").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "one");
        copy_binary(&source, &target).unwrap();

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "two");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(!target.with_extension("new").exists());
    }

    #[test]
    fn an_allowed_directory_is_kept_in_the_config_once() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("helper.toml");
        let before = "user = \"felix\"\nuid = 1000\n";
        std::fs::write(&config_path, before).unwrap();
        let media = dir.path().join("media");
        std::fs::create_dir(&media).unwrap();
        let media = media.canonicalize().unwrap();

        for _ in 0..2 {
            assert_eq!(allow_host_path(&media, &config_path).unwrap(), media);
        }
        let config = HelperConfig::load(&config_path).unwrap();
        assert_eq!(config.host_paths, std::slice::from_ref(&media));
        assert_eq!(config.user, "felix");
        assert!(allow_host_path(Path::new("/"), &config_path).is_err());
        assert!(allow_host_path(&config_path, &config_path).is_err());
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
            Some(HelperCommand::Check {
                image: None,
                list: false
            })
        ));
        assert!(matches!(
            Cli::parse_from(["helper", "check", "--image", "busybox"]).args.command,
            Some(HelperCommand::Check { image: Some(image), .. }) if image == "busybox"
        ));
    }
}
