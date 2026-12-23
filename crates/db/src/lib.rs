use redb::{Database, WriteTransaction};
use std::fs::{DirBuilder, OpenOptions};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;

mod cluster_id;
mod node_key;
mod registry;
mod root_key;
mod table;
mod value;
mod wg_key;
pub use cluster_id::ClusterIdStore;
pub use node_key::NodeKeyStore;
pub use registry::RegistryStore;
pub use root_key::RootKeyStore;
pub use wg_key::WgKeyStore;

/// Clones share the open database.
#[derive(Clone)]
pub struct Db {
    inner: Arc<Database>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").finish_non_exhaustive()
    }
}

type TableInit = fn(&WriteTransaction) -> Result<(), redb::TableError>;

const TABLE_INITS: &[TableInit] = &[value::init_table];

impl Db {
    pub fn open(config: &orchester_config::AppConfig) -> anyhow::Result<Self> {
        let path = config.redb_path();
        let dir = path.parent().expect("the database path has a parent");

        // The data directory holds the node secret key and, next to the
        // database, the stores of iroh, which hold the registry's write
        // capability. Only its owner may access any of it.
        match std::fs::metadata(dir) {
            Ok(metadata) => refuse_if_shared(dir, metadata.permissions().mode(), "700")?,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
            }
            Err(e) => return Err(e.into()),
        }

        match std::fs::metadata(&path) {
            Ok(metadata) => refuse_if_shared(&path, metadata.permissions().mode(), "600")?,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                // Create the file up front so it never exists with a looser
                // mode; redb initializes an empty file as a new database.
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)?;
            }
            Err(e) => return Err(e.into()),
        }

        let inner = Database::create(&path)?;

        let txn = inner.begin_write()?;
        for init in TABLE_INITS {
            init(&txn)?;
        }
        txn.commit()?;

        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// [`Db::open`], waiting up to `patience` while another process (a
    /// short CLI command such as `orchester id`) holds the database.
    pub fn open_waiting(
        config: &orchester_config::AppConfig,
        patience: std::time::Duration,
    ) -> anyhow::Result<Self> {
        let deadline = std::time::Instant::now() + patience;
        loop {
            match Self::open(config) {
                Err(e) if is_already_open(&e) && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                opened => return opened,
            }
        }
    }

    pub fn root_key(&self) -> RootKeyStore<'_> {
        RootKeyStore::new(&self.inner)
    }

    pub fn node_key(&self) -> NodeKeyStore<'_> {
        NodeKeyStore::new(&self.inner)
    }

    /// The node's WireGuard private key (D6).
    pub fn wg_key(&self) -> WgKeyStore<'_> {
        WgKeyStore::new(&self.inner)
    }

    pub fn cluster_id(&self) -> ClusterIdStore<'_> {
        ClusterIdStore::new(&self.inner)
    }

    pub fn registry(&self) -> RegistryStore<'_> {
        RegistryStore::new(&self.inner)
    }

    /// Makes this node part of a cluster: stores the root key, the cluster
    /// id and, for a node that joined, the ticket of the cluster's registry.
    /// All in one transaction, so a node is either fully in the cluster or
    /// can still be set up again.
    pub fn enter_cluster(
        &self,
        root_key: &ssh_key::PublicKey,
        cluster_id: &[u8; 16],
        registry_ticket: Option<&str>,
    ) -> anyhow::Result<()> {
        if self.root_key().get()?.is_some() || self.cluster_id().get()?.is_some() {
            anyhow::bail!("This node is already part of a cluster.");
        }

        let root_key = root_key.to_bytes()?;
        let mut values = vec![
            (root_key::NAME, root_key.as_slice()),
            (cluster_id::NAME, cluster_id.as_slice()),
        ];
        if let Some(ticket) = registry_ticket {
            values.push((registry::TICKET_NAME, ticket.as_bytes()));
        }
        value::set_all(&self.inner, &values)
    }
}

/// Fails if others than the owner can access `path`.
fn refuse_if_shared(path: &Path, mode: u32, restricted: &str) -> anyhow::Result<()> {
    let mode = mode & 0o777;
    if mode & 0o077 != 0 {
        anyhow::bail!(
            "{} is accessible by other users (mode {:04o}). Restrict it with `chmod {restricted} {}`.",
            path.display(),
            mode,
            path.display()
        );
    }
    Ok(())
}

/// Whether [`Db::open`] failed because another process (normally the
/// daemon) holds the database.
pub fn is_already_open(e: &anyhow::Error) -> bool {
    matches!(
        e.downcast_ref::<redb::DatabaseError>(),
        Some(redb::DatabaseError::DatabaseAlreadyOpen)
    )
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::Db;

    /// A config whose data dir is a new directory inside `dir`, so `Db::open`
    /// creates it with the right mode.
    pub fn config_in(dir: &tempfile::TempDir) -> orchester_config::AppConfig {
        orchester_config::AppConfig {
            data_dir: dir.path().join("data").to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    pub fn temp_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&config_in(&dir)).unwrap();
        (dir, db)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{config_in, temp_db};
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn open_waiting_waits_until_the_database_is_closed() {
        let (dir, db) = temp_db();
        let config = config_in(&dir);
        assert!(super::Db::open(&config).is_err());

        let closer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(db);
        });
        super::Db::open_waiting(&config, std::time::Duration::from_secs(5)).unwrap();
        closer.join().unwrap();
    }

    #[test]
    fn open_waiting_gives_up() {
        let (dir, _db) = temp_db();
        let config = config_in(&dir);
        assert!(super::Db::open_waiting(&config, std::time::Duration::from_millis(300)).is_err());
    }

    #[test]
    fn open_creates_all_tables() {
        let (dir, db) = temp_db();
        drop(db);
        super::Db::open(&config_in(&dir)).unwrap();
    }

    #[test]
    fn open_creates_database_only_accessible_by_owner() {
        let (dir, _db) = temp_db();

        let mode = std::fs::metadata(config_in(&dir).redb_path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn open_rejects_database_accessible_by_others() {
        let (dir, db) = temp_db();
        drop(db);
        let config = config_in(&dir);
        std::fs::set_permissions(config.redb_path(), Permissions::from_mode(0o644)).unwrap();

        let error = super::Db::open(&config).err().unwrap();

        assert!(error.to_string().contains("accessible by other users"));
    }

    #[test]
    fn open_rejects_a_data_dir_accessible_by_others() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(&dir);
        std::fs::create_dir(&config.data_dir).unwrap();
        std::fs::set_permissions(&config.data_dir, Permissions::from_mode(0o755)).unwrap();

        let error = super::Db::open(&config).err().unwrap();

        assert!(error.to_string().contains("chmod 700"));
    }

    #[test]
    fn open_creates_the_data_dir_only_accessible_by_owner() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(&dir);

        super::Db::open(&config).unwrap();

        let mode = std::fs::metadata(&config.data_dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    fn test_key() -> ssh_key::PublicKey {
        use ssh_key::public::{Ed25519PublicKey, KeyData};
        ssh_key::PublicKey::new(KeyData::Ed25519(Ed25519PublicKey([1; 32])), "test")
    }

    #[test]
    fn enter_cluster_stores_everything() {
        let (_dir, db) = temp_db();

        db.enter_cluster(&test_key(), &[3; 16], Some("docabc"))
            .unwrap();

        assert!(db.root_key().get().unwrap().is_some());
        assert_eq!(db.cluster_id().get().unwrap(), Some([3; 16]));
        assert_eq!(db.registry().ticket().unwrap().as_deref(), Some("docabc"));
    }

    #[test]
    fn enter_cluster_fails_for_a_node_in_a_cluster() {
        let (_dir, db) = temp_db();
        db.enter_cluster(&test_key(), &[3; 16], None).unwrap();

        assert!(db.enter_cluster(&test_key(), &[4; 16], None).is_err());
        assert_eq!(db.cluster_id().get().unwrap(), Some([3; 16]));
    }
}
