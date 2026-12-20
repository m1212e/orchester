use redb::{Key, TableDefinition, Value, WriteTransaction};

/// Common interface for a redb table definition, so each store can be
/// initialized (created if missing) the same way from `Db::open`.
pub(crate) trait Table {
    type Key: Key + 'static;
    type Value: Value + 'static;

    const NAME: &'static str;

    fn definition() -> TableDefinition<'static, Self::Key, Self::Value> {
        TableDefinition::new(Self::NAME)
    }

    fn init(txn: &WriteTransaction) -> Result<(), redb::TableError> {
        txn.open_table(Self::definition())?;
        Ok(())
    }
}
