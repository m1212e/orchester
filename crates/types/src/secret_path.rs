//! The path of a secret (D10): `[<space path>/]<name>`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::SpacePath;

/// A secret's path, e.g. `my-app/db_password` (scope `my-app`, name
/// `db_password`) or `db_password` (cluster-wide). The last segment is
/// always the name: 1 to 63 characters `A-Z`, `a-z`, `0-9` and `_`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretPath {
    /// The space the secret belongs to; `None` for a cluster-wide secret.
    pub scope: Option<SpacePath>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error(
    "`{0}` is not a valid secret path: [<space path>/]<name>, the name 1 to 63 characters A-Z, a-z, 0-9 and `_`"
)]
pub struct InvalidSecretPath(pub String);

/// Whether `text` is a secret's name.
pub fn is_valid_secret_name(text: &str) -> bool {
    (1..=63).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl FromStr for SecretPath {
    type Err = InvalidSecretPath;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let invalid = || InvalidSecretPath(text.to_owned());
        let (scope, name) = match text.rsplit_once('/') {
            Some((scope, name)) => (Some(scope.parse().map_err(|_| invalid())?), name),
            None => (None, text),
        };
        if !is_valid_secret_name(name) {
            return Err(invalid());
        }
        Ok(Self {
            scope,
            name: name.to_owned(),
        })
    }
}

impl TryFrom<String> for SecretPath {
    type Error = InvalidSecretPath;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<SecretPath> for String {
    fn from(path: SecretPath) -> Self {
        path.to_string()
    }
}

impl fmt::Display for SecretPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.scope {
            Some(scope) => write!(f, "{scope}/{}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_scope_and_name() {
        let scoped: SecretPath = "my-app/db_password".parse().unwrap();
        assert_eq!(scoped.scope, Some("my-app".parse().unwrap()));
        assert_eq!(scoped.name, "db_password");
        assert_eq!(scoped.to_string(), "my-app/db_password");

        let nested: SecretPath = "my-app/api/API_KEY_2".parse().unwrap();
        assert_eq!(nested.scope, Some("my-app/api".parse().unwrap()));
        assert_eq!(nested.name, "API_KEY_2");

        let cluster_wide: SecretPath = "db_password".parse().unwrap();
        assert_eq!(cluster_wide.scope, None);
        assert_eq!(cluster_wide.name, "db_password");
        assert_eq!(cluster_wide.to_string(), "db_password");

        // The last segment is the name even where it could be a space.
        let plain: SecretPath = "my-app/token".parse().unwrap();
        assert_eq!(plain.scope, Some("my-app".parse().unwrap()));
        assert_eq!(plain.name, "token");
        assert_eq!(
            &"a".repeat(63).parse::<SecretPath>().unwrap().name.len(),
            &63
        );

        let bytes = postcard::to_allocvec(&scoped).unwrap();
        assert_eq!(postcard::from_bytes::<SecretPath>(&bytes).unwrap(), scoped);
    }

    #[test]
    fn rejects_invalid_names() {
        for text in [
            "",
            "/",
            "my-app/",
            "/db_password",
            "db-password",
            "db password",
            "my-app/db.password",
            "My-App/db_password",
            "my-app//db_password",
            "ä",
            &"a".repeat(64),
        ] {
            assert!(text.parse::<SecretPath>().is_err(), "{text}");
        }
        let bytes = postcard::to_allocvec("my-app/db-password").unwrap();
        assert!(postcard::from_bytes::<SecretPath>(&bytes).is_err());
    }
}
