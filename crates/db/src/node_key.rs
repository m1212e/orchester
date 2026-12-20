use redb::{Database, ReadableDatabase, WriteTransaction};

use crate::table::Table;

const NODE_KEY: &str = "node_secret_key";

struct NodeKeyTable;

impl Table for NodeKeyTable {
    type Key = &'static str;
    type Value = &'static [u8];

    const NAME: &'static str = "node_secret_key";
}

pub(crate) fn init_table(txn: &WriteTransaction) -> Result<(), redb::TableError> {
    NodeKeyTable::init(txn)
}

pub struct NodeKeyStore<'db> {
    db: &'db Database,
}

impl<'db> NodeKeyStore<'db> {
    pub(crate) fn new(db: &'db Database) -> Self {
        Self { db }
    }

    pub fn set(&self, secret_key_bytes: &[u8; 32]) -> anyhow::Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(NodeKeyTable::definition())?;
            table.insert(NODE_KEY, secret_key_bytes.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }

    pub fn get(&self) -> anyhow::Result<Option<[u8; 32]>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(NodeKeyTable::definition())?;
        table
            .get(NODE_KEY)?
            .map(|v| {
                <[u8; 32]>::try_from(v.value())
                    .map_err(|_| anyhow::anyhow!("stored node key has unexpected length"))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::temp_db;

    #[test]
    fn get_on_empty_store_returns_none() {
        let (_dir, db) = temp_db();
        assert!(db.node_key().get().unwrap().is_none());
    }

    #[test]
    fn set_then_get_roundtrips() {
        let (_dir, db) = temp_db();
        let store = db.node_key();
        let key = [7u8; 32];

        store.set(&key).unwrap();

        assert_eq!(store.get().unwrap(), Some(key));
    }

    #[test]
    fn set_overwrites_previous_value() {
        let (_dir, db) = temp_db();
        let store = db.node_key();

        store.set(&[1u8; 32]).unwrap();
        store.set(&[2u8; 32]).unwrap();

        assert_eq!(store.get().unwrap(), Some([2u8; 32]));
    }
}
