//! The node's WireGuard private key (X25519, D6), generated on first start.

use redb::Database;

use crate::value::StoredValue;

pub struct WgKeyStore<'db> {
    value: StoredValue<'db>,
}

impl<'db> WgKeyStore<'db> {
    pub(crate) fn new(db: &'db Database) -> Self {
        Self {
            value: StoredValue::new(db, "wg_key"),
        }
    }

    pub fn set(&self, secret_key_bytes: &[u8; 32]) -> anyhow::Result<()> {
        self.value.set(secret_key_bytes)
    }

    pub fn get(&self) -> anyhow::Result<Option<[u8; 32]>> {
        self.value
            .get()?
            .map(|bytes| {
                <[u8; 32]>::try_from(bytes)
                    .map_err(|_| anyhow::anyhow!("stored WireGuard key has unexpected length"))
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
        assert!(db.wg_key().get().unwrap().is_none());
    }

    #[test]
    fn set_then_get_roundtrips() {
        let (_dir, db) = temp_db();
        let store = db.wg_key();
        let key = [7u8; 32];

        store.set(&key).unwrap();

        assert_eq!(store.get().unwrap(), Some(key));
    }

    #[test]
    fn set_overwrites_previous_value() {
        let (_dir, db) = temp_db();
        let store = db.wg_key();

        store.set(&[1u8; 32]).unwrap();
        store.set(&[2u8; 32]).unwrap();

        assert_eq!(store.get().unwrap(), Some([2u8; 32]));
    }
}
