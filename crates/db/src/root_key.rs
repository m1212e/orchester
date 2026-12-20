use redb::Database;

use crate::value::StoredValue;

pub(crate) const NAME: &str = "root_key";

pub struct RootKeyStore<'db> {
    value: StoredValue<'db>,
}

impl<'db> RootKeyStore<'db> {
    pub(crate) fn new(db: &'db Database) -> Self {
        Self {
            value: StoredValue::new(db, NAME),
        }
    }

    pub fn get(&self) -> anyhow::Result<Option<ssh_key::PublicKey>> {
        self.value
            .get()?
            .map(|bytes| ssh_key::PublicKey::from_bytes(&bytes))
            .transpose()
            .map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::temp_db;
    use ssh_key::PublicKey;
    use ssh_key::public::{Ed25519PublicKey, KeyData};

    #[test]
    fn get_on_empty_store_returns_none() {
        let (_dir, db) = temp_db();
        assert!(db.root_key().get().unwrap().is_none());
    }

    #[test]
    fn get_returns_the_key_the_node_entered_the_cluster_with() {
        let (_dir, db) = temp_db();
        let key = PublicKey::new(KeyData::Ed25519(Ed25519PublicKey([1; 32])), "test");

        db.enter_cluster(&key, &[3; 16], None).unwrap();

        let loaded = db.root_key().get().unwrap().expect("key was set");
        assert_eq!(loaded.key_data(), key.key_data());
    }
}
