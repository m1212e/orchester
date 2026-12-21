use clap::{Args, ValueEnum};
use db::Db;
use orchester_config::AppConfig;

#[derive(ValueEnum, Clone, Debug)]
pub enum WgBackend {
    Boringtun,
    Kernel,
}

#[derive(Args, Debug)]
pub struct DaemonArgs {
    #[arg(long, env = "ORCHESTER_WG_BACKEND", value_enum, default_value_t = WgBackend::Boringtun, help = "The WireGuard backend to use")]
    pub wg_backend: WgBackend,
}

pub async fn handle(_args: &DaemonArgs, db: &Db, config: &AppConfig) -> anyhow::Result<()> {
    ::daemon::run(db, config).await
}
