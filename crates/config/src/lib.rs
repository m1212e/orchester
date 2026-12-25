use config::{Config, ConfigError, Environment, File};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

/// The container runtime a node runs its containers with.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    #[default]
    Containerd,
    Podman,
}

impl FromStr for Runtime {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "containerd" => Ok(Self::Containerd),
            "podman" => Ok(Self::Podman),
            _ => Err(format!(
                "unknown runtime `{text}`, expected `containerd` or `podman`"
            )),
        }
    }
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Containerd => "containerd",
            Self::Podman => "podman",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub iroh_port: u16,
    pub data_dir: String,
    /// Where the CLI keeps what it knows about clusters it manages remotely.
    pub client_dir: String,
    /// The cluster file to use instead of the one found by default; see
    /// [`AppConfig::cluster_file_path`].
    pub cluster_file: Option<String>,
    /// Whether nodes use number 0's public relays and address lookup, which
    /// help them reach each other behind NAT but publish their ids and
    /// addresses to n0's servers.
    pub n0_services: bool,
    /// Whether `n0_services` was set (config file, environment or flag)
    /// rather than left at its default: with a member relay, the daemon
    /// uses n0's services only when they were asked for (D2.5).
    #[serde(skip)]
    pub n0_services_given: bool,
    /// Run the member relay even if no other member confirmed that this
    /// node is reachable from outside (D2.5).
    pub relay: bool,
    /// The system this node runs on brings orchester's services and its
    /// updates (orchester-os, §27): orchester sets up no service and does
    /// not replace its own binary.
    pub managed: bool,
    /// The container runtime of this node.
    pub runtime: Runtime,
    /// An OpenSSH private key file the CLI signs with instead of the SSH
    /// agent (D0.3, for CI).
    pub identity: Option<String>,
    /// Where the daemon serves metrics for Prometheus over HTTP, without
    /// a password, e.g. `127.0.0.1:9464`. Not at all if not given.
    pub metrics_listen: Option<std::net::SocketAddr>,
    /// The node's own power settings (§19, D14.3).
    #[serde(default)]
    pub power: PowerConfig,
}

/// `[power]` in `config.toml`: what only the node's own config may set.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PowerConfig {
    /// A command this node runs to wake another node instead of sending
    /// the magic packet (smart plug, Home Assistant). Never read from the
    /// cluster file: setting it there would be remote command execution.
    #[serde(default)]
    pub wake_hook: Option<String>,
}

const CLUSTER_FILE_NAME: &str = "cluster.toml";

impl Default for AppConfig {
    fn default() -> Self {
        let data_dir = dirs::data_dir()
            .expect("could not determine user data directory")
            .join("orchester");
        let home_dir = dirs::home_dir()
            .expect("could not determine home directory")
            .join(".orchester");

        Self {
            iroh_port: 11204,
            data_dir: data_dir.to_string_lossy().into_owned(),
            client_dir: home_dir.to_string_lossy().into_owned(),
            cluster_file: None,
            n0_services: true,
            n0_services_given: false,
            relay: false,
            managed: false,
            runtime: Runtime::default(),
            identity: None,
            metrics_listen: None,
            power: PowerConfig::default(),
        }
    }
}

/// The config file read when none is given: `~/.orchester/config.toml`, next
/// to the default cluster file. Not the client directory, which the file can
/// itself change.
pub fn default_config_file() -> PathBuf {
    dirs::home_dir()
        .expect("could not determine home directory")
        .join(".orchester")
        .join("config.toml")
}

/// Read before the user's config file, on every machine: where root sets up
/// a node.
const SYSTEM_CONFIG_FILE: &str = "/etc/orchester/config.toml";

impl AppConfig {
    /// Loads the config. Later sources win: defaults, the system's config
    /// file, the config file, the environment. A `config_file` that was asked for must exist; the
    /// default one is optional.
    pub fn load(config_file: Option<&Path>) -> Result<Self, ConfigError> {
        let default_config = AppConfig::default();

        let file = || match config_file {
            Some(path) => File::from(path),
            None => File::from(default_config_file()).required(false),
        };
        let builder = Config::builder()
            .add_source(Config::try_from(&default_config)?)
            .add_source(File::from(Path::new(SYSTEM_CONFIG_FILE)).required(false))
            .add_source(file())
            .add_source(Environment::with_prefix("ORCHESTER"));

        let mut config: Self = builder.build()?.try_deserialize()?;
        // Read again without the defaults, to tell a value that was given
        // from the default.
        config.n0_services_given = Config::builder()
            .add_source(File::from(Path::new(SYSTEM_CONFIG_FILE)).required(false))
            .add_source(file())
            .add_source(Environment::with_prefix("ORCHESTER"))
            .build()?
            .get_bool("n0_services")
            .is_ok();
        Ok(config)
    }

    /// Where the node-local `redb` database lives inside the data directory.
    pub fn redb_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("data.db")
    }

    /// Where `iroh-docs` stores its replicated documents, per the data
    /// directory layout in orchester.md §4.
    pub fn iroh_docs_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("iroh")
    }

    /// Where the content of the `iroh-docs` entries is stored.
    pub fn iroh_blobs_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("blobs")
    }

    /// Where files wait to be imported into the blob store (D12.2).
    pub fn incoming_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("incoming")
    }

    /// Where a node keeps what it needs for an update of orchester-os
    /// (D19.8).
    pub fn os_update_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("os-update")
    }

    /// The marker a node writes before it restarts into a new binary
    /// (D12.4).
    pub fn upgrade_attempt_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("upgrade-attempt")
    }

    /// The socket the daemon listens on for CLI commands run on the same
    /// machine.
    pub fn control_socket_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("daemon.sock")
    }

    /// Where the daemon serves sessions with containers: logs that are
    /// followed, and commands.
    pub fn session_socket_path(&self) -> PathBuf {
        Path::new(&self.data_dir).join("sessions.sock")
    }

    /// The nodes the CLI on this machine knows how to reach: the configured
    /// `cluster_file`, else `cluster.toml` in the client directory. A
    /// `cluster.toml` in the working directory is only used when passed with
    /// `--cluster-file`, so a file planted in a directory cannot redirect
    /// the CLI to other nodes.
    pub fn cluster_file_path(&self) -> PathBuf {
        self.cluster_file_path_from(std::env::current_dir().ok().as_deref())
    }

    /// Whether `./cluster.toml` exists but is not used, because no cluster
    /// file is configured.
    pub fn ignores_working_dir_cluster_file(&self) -> bool {
        self.cluster_file.is_none()
            && std::env::current_dir()
                .map(|dir| dir.join(CLUSTER_FILE_NAME).is_file())
                .unwrap_or(false)
    }

    /// [`AppConfig::cluster_file_path`], as seen from `working_dir`, which
    /// it ignores on purpose.
    fn cluster_file_path_from(&self, _working_dir: Option<&Path>) -> PathBuf {
        match &self.cluster_file {
            Some(path) => PathBuf::from(path),
            None => Path::new(&self.client_dir).join(CLUSTER_FILE_NAME),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AppConfig, Runtime, default_config_file};
    use std::path::Path;
    use std::sync::Mutex;

    // `AppConfig::load` reads process-wide env vars, so tests that touch
    // them must not run concurrently with each other.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn clear_env() {
        unsafe {
            std::env::remove_var("ORCHESTER_DATA_DIR");
            std::env::remove_var("ORCHESTER_CLIENT_DIR");
            std::env::remove_var("ORCHESTER_CLUSTER_FILE");
            std::env::remove_var("ORCHESTER_IROH_PORT");
            std::env::remove_var("ORCHESTER_N0_SERVICES");
            std::env::remove_var("ORCHESTER_RUNTIME");
            std::env::remove_var("ORCHESTER_RELAY");
            std::env::remove_var("ORCHESTER_MANAGED");
        }
    }

    #[test]
    fn n0_services_count_as_given_only_when_set() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        let dir = tempfile::tempdir().unwrap();
        let plain = write_config(&dir, "iroh_port = 5000\n");

        let loaded = AppConfig::load(Some(&plain)).unwrap();
        assert!(loaded.n0_services && !loaded.n0_services_given);
        assert!(!loaded.relay);

        let set = write_config(&dir, "n0_services = true\nrelay = true\n");
        let loaded = AppConfig::load(Some(&set)).unwrap();
        assert!(loaded.n0_services && loaded.n0_services_given);
        assert!(loaded.relay);

        unsafe {
            std::env::set_var("ORCHESTER_N0_SERVICES", "false");
        }
        let loaded = AppConfig::load(Some(&plain)).unwrap();
        assert!(!loaded.n0_services && loaded.n0_services_given);
        clear_env();
    }

    #[test]
    fn default_has_expected_iroh_port() {
        let _guard = ENV_LOCK.lock().unwrap();
        assert_eq!(AppConfig::default().iroh_port, 11204);
        assert!(AppConfig::default().redb_path().ends_with("data.db"));
    }

    #[test]
    fn load_without_env_matches_defaults() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();

        let loaded = AppConfig::load(None).unwrap();
        let default = AppConfig::default();

        assert_eq!(loaded.redb_path(), default.redb_path());
        assert_eq!(loaded.iroh_port, default.iroh_port);
    }

    #[test]
    fn load_applies_env_overrides() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();

        unsafe {
            std::env::set_var("ORCHESTER_DATA_DIR", "/tmp/custom");
            std::env::set_var("ORCHESTER_CLIENT_DIR", "/tmp/client");
            std::env::set_var("ORCHESTER_IROH_PORT", "4242");
            std::env::set_var("ORCHESTER_N0_SERVICES", "false");
            std::env::set_var("ORCHESTER_RUNTIME", "podman");
            std::env::set_var("ORCHESTER_MANAGED", "true");
        }

        let loaded = AppConfig::load(None).unwrap();

        assert_eq!(loaded.redb_path(), Path::new("/tmp/custom/data.db"));
        assert_eq!(
            loaded.control_socket_path(),
            Path::new("/tmp/custom/daemon.sock")
        );
        assert_eq!(loaded.client_dir, "/tmp/client");
        assert_eq!(loaded.iroh_port, 4242);
        assert!(!loaded.n0_services);
        assert_eq!(loaded.runtime, Runtime::Podman);
        assert!(loaded.managed);

        clear_env();
    }

    #[test]
    fn the_runtime_is_containerd_by_default() {
        assert_eq!(AppConfig::default().runtime, Runtime::Containerd);
    }

    #[test]
    fn a_runtime_is_read_from_its_name() {
        assert_eq!("containerd".parse(), Ok(Runtime::Containerd));
        assert_eq!("podman".parse(), Ok(Runtime::Podman));
        assert_eq!(Runtime::Podman.to_string(), "podman");

        let error = "docker".parse::<Runtime>().unwrap_err();
        assert!(error.contains("containerd") && error.contains("podman"));
    }

    fn client_config(client_dir: &Path, cluster_file: Option<&str>) -> AppConfig {
        AppConfig {
            client_dir: client_dir.to_string_lossy().into_owned(),
            cluster_file: cluster_file.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn cluster_file_defaults_to_the_client_dir() {
        let working_dir = tempfile::tempdir().unwrap();
        let config = client_config(Path::new("/tmp/client"), None);

        assert_eq!(
            config.cluster_file_path_from(Some(working_dir.path())),
            Path::new("/tmp/client/cluster.toml")
        );
    }

    #[test]
    fn cluster_file_in_the_working_dir_is_ignored_without_the_flag() {
        let working_dir = tempfile::tempdir().unwrap();
        let local = working_dir.path().join("cluster.toml");
        std::fs::write(&local, "").unwrap();
        let config = client_config(Path::new("/tmp/client"), None);

        assert_eq!(
            config.cluster_file_path_from(Some(working_dir.path())),
            Path::new("/tmp/client/cluster.toml")
        );
    }

    #[test]
    fn configured_cluster_file_overrides_the_working_dir() {
        let working_dir = tempfile::tempdir().unwrap();
        std::fs::write(working_dir.path().join("cluster.toml"), "").unwrap();
        let config = client_config(Path::new("/tmp/client"), Some("/tmp/other.toml"));

        assert_eq!(
            config.cluster_file_path_from(Some(working_dir.path())),
            Path::new("/tmp/other.toml")
        );
    }

    fn write_config(dir: &tempfile::TempDir, content: &str) -> std::path::PathBuf {
        let path = dir.path().join("config.toml");
        std::fs::write(&path, content).unwrap();
        path
    }

    #[test]
    fn load_reads_the_given_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        let dir = tempfile::tempdir().unwrap();
        let file = write_config(&dir, "iroh_port = 5000\nn0_services = false\n");

        let loaded = AppConfig::load(Some(&file)).unwrap();

        assert_eq!(loaded.iroh_port, 5000);
        assert!(!loaded.n0_services);
        assert_eq!(loaded.data_dir, AppConfig::default().data_dir);
    }

    #[test]
    fn load_reads_the_wake_hook() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        let dir = tempfile::tempdir().unwrap();
        let file = write_config(
            &dir,
            "[power]\nwake_hook = \"curl -X POST http://plug/on\"\n",
        );

        let loaded = AppConfig::load(Some(&file)).unwrap();

        assert_eq!(
            loaded.power.wake_hook.as_deref(),
            Some("curl -X POST http://plug/on")
        );
        assert_eq!(AppConfig::default().power.wake_hook, None);
    }

    #[test]
    fn env_overrides_the_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        let dir = tempfile::tempdir().unwrap();
        let file = write_config(&dir, "iroh_port = 5000\n");
        unsafe {
            std::env::set_var("ORCHESTER_IROH_PORT", "6000");
        }

        let loaded = AppConfig::load(Some(&file)).unwrap();

        assert_eq!(loaded.iroh_port, 6000);

        clear_env();
    }

    #[test]
    fn load_fails_if_the_given_file_is_missing() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();
        let dir = tempfile::tempdir().unwrap();

        assert!(AppConfig::load(Some(&dir.path().join("missing.toml"))).is_err());
    }

    #[test]
    fn the_default_config_file_is_next_to_the_default_cluster_file() {
        assert!(default_config_file().ends_with(".orchester/config.toml"));
    }

    #[test]
    fn load_reads_the_cluster_file_from_env() {
        let _guard = ENV_LOCK.lock().unwrap();
        clear_env();

        unsafe {
            std::env::set_var("ORCHESTER_CLUSTER_FILE", "/tmp/other.toml");
        }

        let loaded = AppConfig::load(None).unwrap();
        assert_eq!(loaded.cluster_file.as_deref(), Some("/tmp/other.toml"));

        clear_env();
    }
}
