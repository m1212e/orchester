use redb::Database;

use crate::value::StoredValue;

pub(crate) const NAME: &str = "cluster_id";

pub struct ClusterIdStore<'db> {
    value: StoredValue<'db>,
}

impl<'db> ClusterIdStore<'db> {
    pub(crate) fn new(db: &'db Database) -> Self {
        Self {
            value: StoredValue::new(db, NAME),
        }
    }

    pub fn get(&self) -> anyhow::Result<Option<[u8; 16]>> {
        self.value
            .get()?
            .map(|bytes| {
                <[u8; 16]>::try_from(bytes)
                    .map_err(|_| anyhow::anyhow!("stored cluster id has unexpected length"))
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
        assert!(db.cluster_id().get().unwrap().is_none());
    }
}
