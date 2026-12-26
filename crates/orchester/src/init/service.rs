use anyhow::Context;
use std::path::Path;
use std::process::Command;

const SERVICE_NAME: &str = "orchester.service";
const SYSTEM_UNIT_PATH: &str = "/etc/systemd/system/orchester.service";

const UNIT_TEMPLATE: &str = "[Unit]
Description=Orchester peer daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
{user}ExecStart={exec_start}
Restart=on-failure
RestartSec=2

[Install]
WantedBy={target}
";

pub fn register_daemon_user_service() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;

    let unit_dir = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine user config directory"))?
        .join("systemd")
        .join("user");
    std::fs::create_dir_all(&unit_dir)?;

    let unit_path = unit_dir.join(SERVICE_NAME);
    std::fs::write(&unit_path, render_unit(&exe, None))?;

    run_systemctl(&["--user", "daemon-reload"])?;
    run_systemctl(&["--user", "enable", "--now", SERVICE_NAME])?;

    if let Ok(user) = std::env::var("USER")
        // The installer did it already, as root.
        && !std::path::Path::new("/var/lib/systemd/linger").join(&user).exists()
    {
        // Lets the user service keep running after logout/reboot without an
        // active session. Requires the systemd-logind linger permission.
        let _ = Command::new("loginctl")
            .args(["enable-linger", &user])
            .status();
    }

    tracing::info!(
        unit_path = %unit_path.display(),
        "registered and started {} as a systemd user service",
        SERVICE_NAME
    );

    Ok(())
}

/// Starts the daemon as `user`, now and with the machine. Root does this
/// where the node has a user of its own (`node_user`).
pub fn register_daemon_system_service(user: &str) -> anyhow::Result<()> {
    let unit = render_unit(&std::env::current_exe()?, Some(user));
    std::fs::write(SYSTEM_UNIT_PATH, unit)
        .with_context(|| format!("Failed to write {SYSTEM_UNIT_PATH}"))?;
    run_systemctl(&["daemon-reload"])?;
    run_systemctl(&["enable", "--now", SERVICE_NAME])
}

fn run_systemctl(args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new("systemctl")
        .arg("--quiet")
        .args(args)
        .status()?;
    if !status.success() {
        anyhow::bail!("systemctl {} failed with {}", args.join(" "), status);
    }
    Ok(())
}

/// The unit of a user's own systemd, or the system's that runs it as `user`.
fn render_unit(exe: &Path, user: Option<&str>) -> String {
    let directory = exe.parent().unwrap_or(Path::new("/")).display();
    let as_user = user.map(|user| {
        // An upgrade replaces the binary.
        format!(
            "User={user}\nNoNewPrivileges=true\nProtectSystem=full\nReadWritePaths={directory}\n"
        )
    });
    let target = match user {
        Some(_) => "multi-user.target",
        None => "default.target",
    };
    UNIT_TEMPLATE
        .replace("{user}", as_user.as_deref().unwrap_or_default())
        .replace("{exec_start}", &format!("{} daemon", exe.display()))
        .replace("{target}", target)
}

#[cfg(test)]
mod tests {
    use super::render_unit;
    use std::path::Path;

    const EXE: &str = "/usr/local/bin/orchester";

    #[test]
    fn render_unit_sets_exec_start_to_daemon_subcommand() {
        let unit = render_unit(Path::new(EXE), None);

        assert!(unit.contains("ExecStart=/usr/local/bin/orchester daemon\n"));
        assert!(!unit.contains("User="));
        assert!(unit.ends_with("WantedBy=default.target\n"));
    }

    #[test]
    fn the_systems_unit_runs_the_daemon_as_its_user() {
        let unit = render_unit(Path::new(EXE), Some("orchester"));

        assert!(unit.contains("\nUser=orchester\n"));
        assert!(unit.contains("\nReadWritePaths=/usr/local/bin\n"));
        assert!(unit.ends_with("WantedBy=multi-user.target\n"));
    }

    #[test]
    fn render_unit_has_no_leftover_placeholder() {
        for user in [None, Some("orchester")] {
            assert!(!render_unit(Path::new(EXE), user).contains('{'));
        }
    }
}
