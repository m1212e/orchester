use redb::{Database, ReadableDatabase, WriteTransaction};

use crate::table::Table;

const ADMIN_KEY: &str = "admin_pubkey";

struct AdminPubKeyTable;

impl Table for AdminPubKeyTable {
    type Key = &'static str;
    type Value = &'static [u8];

    const NAME: &'static str = "admin_pubkey";
}

pub(crate) fn init_table(txn: &WriteTransaction) -> Result<(), redb::TableError> {
    AdminPubKeyTable::init(txn)
}

pub struct SshPubKeyStore<'db> {
    db: &'db Database,
}

impl<'db> SshPubKeyStore<'db> {
    pub(crate) fn new(db: &'db Database) -> Self {
        Self { db }
    }

    pub fn set(&self, key: ssh_key::PublicKey) -> anyhow::Result<()> {
        let existing = self.get()?;
        match existing {
            Some(_) => {
                return Err(anyhow::anyhow!("Admin public key already exists. Please clear it before setting a new one."));
            }
            None => {}
        }

        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(AdminPubKeyTable::definition())?;
            table.insert(ADMIN_KEY, &key.to_bytes()?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get(&self) -> anyhow::Result<Option<ssh_key::PublicKey>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(AdminPubKeyTable::definition())?;
        table
            .get(ADMIN_KEY)?
            .map(|v| ssh_key::PublicKey::from_bytes(v.value()))
            .transpose()
            .map_err(Into::into)
    }

    pub fn clear(&self) -> Result<(), redb::Error> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(AdminPubKeyTable::definition())?;
            table.remove(ADMIN_KEY)?;
        }
        txn.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::temp_db;
    use ssh_key::PublicKey;
    use ssh_key::public::{Ed25519PublicKey, KeyData};

    fn test_key(byte: u8) -> PublicKey {
        PublicKey::new(KeyData::Ed25519(Ed25519PublicKey([byte; 32])), "test")
    }

    #[test]
    fn get_on_empty_store_returns_none() {
        let (_dir, db) = temp_db();
        assert!(db.ssh_pubkey().get().unwrap().is_none());
    }

    #[test]
    fn set_then_get_roundtrips() {
        let (_dir, db) = temp_db();
        let store = db.ssh_pubkey();
        let key = test_key(1);

        store.set(key.clone()).unwrap();

        let loaded = store.get().unwrap().expect("key was set");
        assert_eq!(loaded.to_bytes().unwrap(), key.to_bytes().unwrap());
    }

    #[test]
    fn set_twice_without_clearing_fails() {
        let (_dir, db) = temp_db();
        let store = db.ssh_pubkey();

        store.set(test_key(1)).unwrap();

        let err = store.set(test_key(2)).unwrap_err();
        assert!(err.to_string().contains("already exists"));
    }

    #[test]
    fn clear_then_set_succeeds() {
        let (_dir, db) = temp_db();
        let store = db.ssh_pubkey();

        store.set(test_key(1)).unwrap();
        store.clear().unwrap();
        store.set(test_key(2)).unwrap();

        let loaded = store.get().unwrap().expect("key was set");
        assert_eq!(loaded.to_bytes().unwrap(), test_key(2).to_bytes().unwrap());
    }
}
