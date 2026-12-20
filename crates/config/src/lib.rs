use config::{Config, ConfigError, Environment};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize)]
pub struct AppConfig {
    pub redb_path: String,
    pub iroh_port: u16,
    pub data_dir: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        let data_dir = dirs::data_dir()
            .expect("could not determine user data directory")
            .join("orchester");

        Self {
            redb_path: data_dir.join("data.db").to_string_lossy().into_owned(),
            iroh_port: 11204,
            data_dir: data_dir.to_string_lossy().into_owned(),
        }
    }
}

impl AppConfig {
    pub fn load() -> Result<Self, ConfigError> {
        let default_config = AppConfig::default();

        let builder = Config::builder()
            .add_source(Config::try_from(&default_config)?)
            // .add_source(File::with_name("config/default.toml").required(false))
            .add_source(Environment::with_prefix("ORCHESTER"));

        builder.build()?.try_deserialize()
    }

    /// Where `iroh-docs` stores its replicated documents, per the data
    /// directory layout in orchester.md §4.
    pub fn iroh_docs_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("iroh")
    }
}

#[cfg(test)]
mod tests {
    use super::AppConfig;
    use std::sync::Mutex;

    // `AppConfig::load` reads process-wide env vars, so tests that touch
    // them must not run concurrently with each other.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn clear_env() {
        unsafe {
            std::env::remove_var("ORCHESTER_REDB_PATH");
            std::env::remove_var("ORCHESTER_IROH_PORT");
        }
    }

    #[test]
    fn default_has_expected_iroh_port() {
        let _guard = ENV_LOCK.lock().unwrap();
        assert_eq!(AppConfig::default().iroh_port, 11204);
        assert!(AppConfig::default().redb_path.ends_with("data.db"));
    }

    #[test]
    fn load_without_env_matches_defaults() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();

        let loaded = AppConfig::load().unwrap();
        let default = AppConfig::default();

        assert_eq!(loaded.redb_path, default.redb_path);
        assert_eq!(loaded.iroh_port, default.iroh_port);
    }

    #[test]
    fn load_applies_env_overrides() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();

        unsafe {
            std::env::set_var("ORCHESTER_REDB_PATH", "/tmp/custom.db");
            std::env::set_var("ORCHESTER_IROH_PORT", "4242");
        }

        let loaded = AppConfig::load().unwrap();

        assert_eq!(loaded.redb_path, "/tmp/custom.db");
        assert_eq!(loaded.iroh_port, 4242);

        clear_env();
    }
}