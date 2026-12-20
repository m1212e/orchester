use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// The path of a space, e.g. `my-app/api`: one or more segments joined by
/// `/`. Segments become DNS labels (`orchester.md §10, §14`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SpacePath(String);

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error(
    "`{0}` is not a valid space path: segments of 1 to 63 characters a-z, 0-9 and `-`, not starting or ending with `-`, joined by `/`"
)]
pub struct InvalidSpacePath(pub String);

/// Whether `text` is one segment of a space path. Container names follow the
/// same rules.
pub fn is_valid_segment(text: &str) -> bool {
    (1..=63).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !text.starts_with('-')
        && !text.ends_with('-')
}

impl SpacePath {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn segments(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// The space one level below this one.
    pub fn join(&self, segment: &str) -> Result<Self, InvalidSpacePath> {
        format!("{}/{segment}", self.0).parse()
    }
}

impl FromStr for SpacePath {
    type Err = InvalidSpacePath;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text.split('/').all(is_valid_segment) {
            Ok(Self(text.to_owned()))
        } else {
            Err(InvalidSpacePath(text.to_owned()))
        }
    }
}

impl TryFrom<String> for SpacePath {
    type Error = InvalidSpacePath;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<SpacePath> for String {
    fn from(path: SpacePath) -> Self {
        path.0
    }
}

impl fmt::Display for SpacePath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_valid_paths() {
        for text in ["a", "my-app", "my-app/api", "a1/b-2/c", &"a".repeat(63)] {
            assert!(text.parse::<SpacePath>().is_ok(), "{text}");
        }
    }

    #[test]
    fn rejects_invalid_paths() {
        for text in [
            "",
            "/",
            "my-app/",
            "/my-app",
            "my-app//api",
            "-a",
            "a-",
            "My-App",
            "my_app",
            "my app",
            "ä",
            &"a".repeat(64),
        ] {
            assert!(text.parse::<SpacePath>().is_err(), "{text}");
        }
    }

    #[test]
    fn splits_into_segments() {
        let path: SpacePath = "my-app/workers/heavy".parse().unwrap();

        assert_eq!(
            path.segments().collect::<Vec<_>>(),
            ["my-app", "workers", "heavy"]
        );
        assert_eq!(path.to_string(), "my-app/workers/heavy");
    }

    #[test]
    fn joins_a_valid_segment_only() {
        let path: SpacePath = "my-app".parse().unwrap();

        assert_eq!(path.join("api").unwrap().as_str(), "my-app/api");
        assert!(path.join("Api").is_err());
        assert!(path.join("a/b").is_ok());
        assert!(path.join("").is_err());
    }

    #[test]
    fn survives_a_postcard_round_trip() {
        let path: SpacePath = "my-app/api".parse().unwrap();

        let bytes = postcard::to_allocvec(&path).unwrap();

        assert_eq!(postcard::from_bytes::<SpacePath>(&bytes).unwrap(), path);
    }

    #[test]
    fn an_invalid_path_does_not_deserialize() {
        let bytes = postcard::to_allocvec("My-App").unwrap();

        assert!(postcard::from_bytes::<SpacePath>(&bytes).is_err());
    }
}
