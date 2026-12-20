use std::process::Command;

const SERVICE_NAME: &str = "orchester.service";

const UNIT_TEMPLATE: &str = "[Unit]
Description=Orchester peer daemon
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
ExecStart={exec_start}
Restart=on-failure
RestartSec=2
Environment=RUST_LOG=info

[Install]
WantedBy=default.target
";

pub fn register_daemon_user_service() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;

    let unit_dir = dirs::config_dir()
        .ok_or_else(|| anyhow::anyhow!("could not determine user config directory"))?
        .join("systemd")
        .join("user");
    std::fs::create_dir_all(&unit_dir)?;

    let unit_path = unit_dir.join(SERVICE_NAME);
    std::fs::write(&unit_path, render_unit(&exe.display().to_string()))?;

    run_systemctl(&["--user", "daemon-reload"])?;
    run_systemctl(&["--user", "enable", "--now", SERVICE_NAME])?;

    if let Ok(user) = std::env::var("USER") {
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

fn run_systemctl(args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new("systemctl").args(args).status()?;
    if !status.success() {
        anyhow::bail!("systemctl {} failed with {}", args.join(" "), status);
    }
    Ok(())
}

fn render_unit(exe_path: &str) -> String {
    UNIT_TEMPLATE.replace("{exec_start}", &format!("{} daemon", exe_path))
}

#[cfg(test)]
mod tests {
    use super::render_unit;

    #[test]
    fn render_unit_sets_exec_start_to_daemon_subcommand() {
        let unit = render_unit("/usr/local/bin/orchester");

        assert!(unit.contains("ExecStart=/usr/local/bin/orchester daemon\n"));
    }

    #[test]
    fn render_unit_has_no_leftover_placeholder() {
        let unit = render_unit("/usr/local/bin/orchester");

        assert!(!unit.contains("{exec_start}"));
    }
}
