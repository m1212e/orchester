use redb::{Database, WriteTransaction};

mod admin_pubkey;
mod node_key;
mod table;
pub use admin_pubkey::SshPubKeyStore;
pub use node_key::NodeKeyStore;

pub struct Db {
    inner: Database,
}

const TABLE_INITS: &[fn(&WriteTransaction) -> Result<(), redb::TableError>] =
    &[admin_pubkey::init_table, node_key::init_table];

impl Db {
    pub fn open(config: &config::AppConfig) -> anyhow::Result<Self> {
        let path = &config.redb_path;

        if !std::path::Path::new(path).exists() {
            std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap())?;
        }

        let inner = Database::create(path)?;

        let txn = inner.begin_write()?;
        for init in TABLE_INITS {
            init(&txn)?;
        }
        txn.commit()?;

        Ok(Self { inner })
    }

    pub fn ssh_pubkey(&self) -> SshPubKeyStore<'_> {
        SshPubKeyStore::new(&self.inner)
    }

    pub fn node_key(&self) -> NodeKeyStore<'_> {
        NodeKeyStore::new(&self.inner)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::Db;

    pub fn temp_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let config = config::AppConfig {
            redb_path: dir.path().join("data.db").to_string_lossy().into_owned(),
            iroh_port: 0,
            data_dir: dir.path().to_string_lossy().into_owned(),
        };
        let db = Db::open(&config).unwrap();
        (dir, db)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::temp_db;

    #[test]
    fn open_creates_all_tables() {
        let (dir, db) = temp_db();
        drop(db);
        let config = config::AppConfig {
            redb_path: dir.path().join("data.db").to_string_lossy().into_owned(),
            iroh_port: 0,
            data_dir: dir.path().to_string_lossy().into_owned(),
        };
        super::Db::open(&config).unwrap();
    }
}
