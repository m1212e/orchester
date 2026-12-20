use redb::{Database, ReadableDatabase, WriteTransaction};

use crate::table::Table;

/// Holds every value that is stored once per node, keyed by its name.
struct ValuesTable;

impl Table for ValuesTable {
    type Key = &'static str;
    type Value = &'static [u8];

    const NAME: &'static str = "values";
}

pub(crate) fn init_table(txn: &WriteTransaction) -> Result<(), redb::TableError> {
    ValuesTable::init(txn)
}

/// A single named value as raw bytes. The typed stores build on this and
/// add their own encoding and rules.
pub(crate) struct StoredValue<'db> {
    db: &'db Database,
    name: &'static str,
}

impl<'db> StoredValue<'db> {
    pub(crate) fn new(db: &'db Database, name: &'static str) -> Self {
        Self { db, name }
    }

    pub(crate) fn get(&self) -> anyhow::Result<Option<Vec<u8>>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(ValuesTable::definition())?;
        Ok(table.get(self.name)?.map(|v| v.value().to_vec()))
    }

    pub(crate) fn set(&self, bytes: &[u8]) -> anyhow::Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(ValuesTable::definition())?;
            table.insert(self.name, bytes)?;
        }
        txn.commit()?;
        Ok(())
    }

    pub(crate) fn remove(&self) -> anyhow::Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut table = txn.open_table(ValuesTable::definition())?;
            table.remove(self.name)?;
        }
        txn.commit()?;
        Ok(())
    }
}

/// Sets several values in one transaction: either all are stored or none.
pub(crate) fn set_all(db: &Database, values: &[(&str, &[u8])]) -> anyhow::Result<()> {
    let txn = db.begin_write()?;
    {
        let mut table = txn.open_table(ValuesTable::definition())?;
        for (name, bytes) in values {
            table.insert(*name, *bytes)?;
        }
    }
    txn.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{StoredValue, set_all};
    use crate::test_support::temp_db;

    #[test]
    fn get_on_unset_value_returns_none() {
        let (_dir, db) = temp_db();
        assert!(StoredValue::new(&db.inner, "a").get().unwrap().is_none());
    }

    #[test]
    fn set_overwrites_previous_value() {
        let (_dir, db) = temp_db();
        let value = StoredValue::new(&db.inner, "a");

        value.set(&[1]).unwrap();
        value.set(&[2]).unwrap();

        assert_eq!(value.get().unwrap(), Some(vec![2]));
    }

    #[test]
    fn remove_deletes_the_value() {
        let (_dir, db) = temp_db();
        let value = StoredValue::new(&db.inner, "a");
        value.set(&[1]).unwrap();

        value.remove().unwrap();

        assert!(value.get().unwrap().is_none());
    }

    #[test]
    fn values_with_different_names_are_independent() {
        let (_dir, db) = temp_db();
        let a = StoredValue::new(&db.inner, "a");
        let b = StoredValue::new(&db.inner, "b");

        a.set(&[1]).unwrap();
        b.set(&[2]).unwrap();
        a.remove().unwrap();

        assert_eq!(b.get().unwrap(), Some(vec![2]));
    }

    #[test]
    fn set_all_sets_every_value() {
        let (_dir, db) = temp_db();

        set_all(&db.inner, &[("a", &[1]), ("b", &[2])]).unwrap();

        assert_eq!(
            StoredValue::new(&db.inner, "a").get().unwrap(),
            Some(vec![1])
        );
        assert_eq!(
            StoredValue::new(&db.inner, "b").get().unwrap(),
            Some(vec![2])
        );
    }
}
