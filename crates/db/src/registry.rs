use redb::Database;

use crate::value::StoredValue;

pub(crate) const TICKET_NAME: &str = "registry_ticket";

/// Where this node finds the cluster's node registry document: its id once
/// the daemon has opened it, or the ticket received when joining, until the
/// daemon has imported it.
pub struct RegistryStore<'db> {
    id: StoredValue<'db>,
    ticket: StoredValue<'db>,
    state_id: StoredValue<'db>,
    followed_rotations: StoredValue<'db>,
}

impl<'db> RegistryStore<'db> {
    pub(crate) fn new(db: &'db Database) -> Self {
        Self {
            id: StoredValue::new(db, "registry_id"),
            ticket: StoredValue::new(db, TICKET_NAME),
            state_id: StoredValue::new(db, "state_id"),
            followed_rotations: StoredValue::new(db, "followed_rotations"),
        }
    }

    pub fn id(&self) -> anyhow::Result<Option<[u8; 32]>> {
        self.id
            .get()?
            .map(|bytes| {
                <[u8; 32]>::try_from(bytes)
                    .map_err(|_| anyhow::anyhow!("stored registry id has unexpected length"))
            })
            .transpose()
    }

    /// Stores the id of the opened registry. The ticket is not needed any
    /// more after that, so it is removed.
    pub fn set_id(&self, id: &[u8; 32]) -> anyhow::Result<()> {
        self.id.set(id)?;
        self.ticket.remove()
    }

    /// The id of the cluster's state document, once this node opened it.
    pub fn state_id(&self) -> anyhow::Result<Option<[u8; 32]>> {
        self.state_id
            .get()?
            .map(|bytes| {
                <[u8; 32]>::try_from(bytes)
                    .map_err(|_| anyhow::anyhow!("stored state document id has unexpected length"))
            })
            .transpose()
    }

    pub fn set_state_id(&self, id: &[u8; 32]) -> anyhow::Result<()> {
        self.state_id.set(id)
    }

    /// The root key rotations this node followed, encoded by the daemon.
    pub fn followed_rotations(&self) -> anyhow::Result<Option<Vec<u8>>> {
        self.followed_rotations.get()
    }

    pub fn set_followed_rotations(&self, bytes: &[u8]) -> anyhow::Result<()> {
        self.followed_rotations.set(bytes)
    }

    pub fn ticket(&self) -> anyhow::Result<Option<String>> {
        self.ticket
            .get()?
            .map(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|_| anyhow::anyhow!("stored registry ticket is not valid text"))
            })
            .transpose()
    }

    pub fn set_ticket(&self, ticket: &str) -> anyhow::Result<()> {
        self.ticket.set(ticket.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use crate::test_support::temp_db;

    #[test]
    fn empty_store_has_neither_id_nor_ticket() {
        let (_dir, db) = temp_db();
        let store = db.registry();

        assert!(store.id().unwrap().is_none());
        assert!(store.ticket().unwrap().is_none());
    }

    #[test]
    fn state_id_round_trips() {
        let (_dir, db) = temp_db();
        let store = db.registry();
        assert!(store.state_id().unwrap().is_none());

        store.set_state_id(&[5; 32]).unwrap();

        assert_eq!(store.state_id().unwrap(), Some([5; 32]));
    }

    #[test]
    fn ticket_round_trips() {
        let (_dir, db) = temp_db();
        let store = db.registry();

        store.set_ticket("docabc").unwrap();

        assert_eq!(store.ticket().unwrap().as_deref(), Some("docabc"));
    }

    #[test]
    fn setting_the_id_removes_the_ticket() {
        let (_dir, db) = temp_db();
        let store = db.registry();
        store.set_ticket("docabc").unwrap();

        store.set_id(&[3; 32]).unwrap();

        assert_eq!(store.id().unwrap(), Some([3; 32]));
        assert!(store.ticket().unwrap().is_none());
    }
}
