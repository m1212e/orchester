use db::Db;
use iroh::SecretKey;

/// Loads the node's secret key, generating and storing one on first use.
pub fn load_or_create(db: &Db) -> anyhow::Result<SecretKey> {
    let store = db.node_key();

    if let Some(bytes) = store.get()? {
        return Ok(SecretKey::from_bytes(&bytes));
    }

    let secret_key = SecretKey::generate();
    store.set(&secret_key.to_bytes())?;
    Ok(secret_key)
}

#[cfg(test)]
mod tests {
    use super::load_or_create;
    use db::Db;
    use orchester_config::AppConfig;

    fn temp_db() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let config = AppConfig {
            data_dir: dir.path().join("data").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let db = Db::open(&config).unwrap();
        (dir, db)
    }

    #[test]
    fn load_or_create_returns_the_same_key_each_time() {
        let (_dir, db) = temp_db();

        let created = load_or_create(&db).unwrap();
        let loaded = load_or_create(&db).unwrap();

        assert_eq!(created.to_bytes(), loaded.to_bytes());
    }
}
