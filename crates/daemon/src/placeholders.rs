//! Secret placeholders (D13, §12): `${secret:<name>}` in a container's
//! environment is replaced by the secret's value when the node starts the
//! container, resolved only against the container's own space and its
//! ancestors.

use std::collections::BTreeMap;
use types::{SecretPath, SpacePath};
use zeroize::Zeroizing;

/// Why a container's environment could not be resolved. The texts name the
/// secret and the place, never a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlaceholderError {
    NotVisible {
        name: String,
        space: SpacePath,
    },
    Unknown {
        name: String,
    },
    Malformed {
        at: usize,
    },
    /// It holds credentials for a registry, which are for the node only.
    Registry {
        name: String,
    },
}

impl std::fmt::Display for PlaceholderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotVisible { name, space } => {
                write!(f, "secret {name} is not visible from {space}")
            }
            Self::Unknown { name } => write!(f, "unknown secret {name}"),
            Self::Registry { name } => {
                write!(f, "secret {name} is for pulling images, not for containers")
            }
            Self::Malformed { at } => write!(f, "malformed secret placeholder at byte {at}"),
        }
    }
}

impl std::error::Error for PlaceholderError {}

const OPEN: &str = "${secret:";

/// The environment with every placeholder replaced by its secret's value.
/// `$${` is a literal `${`; other text is kept as is, and a secret's value
/// is inserted verbatim (one pass).
pub(crate) fn resolve(
    env: &BTreeMap<String, String>,
    space: &SpacePath,
    lookup: impl Fn(&SecretPath) -> Option<Zeroizing<String>>,
) -> Result<BTreeMap<String, Zeroizing<String>>, PlaceholderError> {
    env.iter()
        .map(|(key, text)| Ok((key.clone(), resolve_one(text, space, &lookup)?)))
        .collect()
}

fn resolve_one(
    text: &str,
    space: &SpacePath,
    lookup: &impl Fn(&SecretPath) -> Option<Zeroizing<String>>,
) -> Result<Zeroizing<String>, PlaceholderError> {
    let mut out = Zeroizing::new(String::with_capacity(text.len()));
    let mut at = 0;
    while let Some(found) = text[at..].find('$') {
        let start = at + found;
        out.push_str(&text[at..start]);
        let rest = &text[start..];
        if rest.starts_with("$${") {
            out.push_str("${");
            at = start + 3;
        } else if let Some(inner) = rest.strip_prefix(OPEN) {
            let malformed = || PlaceholderError::Malformed { at: start };
            let end = inner.find('}').ok_or_else(malformed)?;
            let name = &inner[..end];
            let path: SecretPath = name.parse().map_err(|_| malformed())?;
            if types::is_registry_secret(&path.name) {
                return Err(PlaceholderError::Registry {
                    name: name.to_owned(),
                });
            }
            out.push_str(&lookup_visible(&path, name, space, lookup)?);
            at = start + OPEN.len() + end + 1;
        } else {
            out.push('$');
            at = start + 1;
        }
    }
    out.push_str(&text[at..]);
    Ok(out)
}

/// What to log in with to the registry `image` comes from, for a container
/// in `space`: the credentials set for the nearest of its space, the
/// ancestors and the cluster.
pub(crate) fn credentials_for(
    image: &str,
    space: &SpacePath,
    lookup: impl Fn(&SecretPath) -> Option<Zeroizing<String>>,
) -> Option<types::RegistryCredentials> {
    let registry = types::registry_of(image);
    let name = types::registry_secret_name(registry).ok()?;
    let path = name.parse().ok()?;
    let text = lookup_visible(&path, &name, space, &lookup).ok()?;
    let credentials: types::RegistryCredentials = serde_json::from_str(&text).ok()?;
    (credentials.registry == registry).then_some(credentials)
}

/// The value of the secret `path` (typed as `name`) as a container in
/// `space` sees it: a scoped name only if its scope is `space` or an
/// ancestor, a bare name from the nearest of `space`, its ancestors and the
/// cluster.
fn lookup_visible(
    path: &SecretPath,
    name: &str,
    space: &SpacePath,
    lookup: &impl Fn(&SecretPath) -> Option<Zeroizing<String>>,
) -> Result<Zeroizing<String>, PlaceholderError> {
    let unknown = || PlaceholderError::Unknown {
        name: name.to_owned(),
    };
    match &path.scope {
        Some(scope) => {
            if !ancestors(space).any(|ancestor| ancestor == *scope) {
                return Err(PlaceholderError::NotVisible {
                    name: name.to_owned(),
                    space: space.clone(),
                });
            }
            lookup(path).ok_or_else(unknown)
        }
        None => ancestors(space)
            .map(Some)
            .chain([None])
            .find_map(|scope| {
                lookup(&SecretPath {
                    scope,
                    name: path.name.clone(),
                })
            })
            .ok_or_else(unknown),
    }
}

/// `space` and each of its ancestors, the nearest first.
fn ancestors(space: &SpacePath) -> impl Iterator<Item = SpacePath> + '_ {
    let text = space.as_str();
    let ends = text
        .char_indices()
        .filter(|(_, c)| *c == '/')
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect::<Vec<_>>();
    ends.into_iter()
        .rev()
        .filter_map(move |end| text[..end].parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn space(text: &str) -> SpacePath {
        text.parse().unwrap()
    }

    fn env(value: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("VALUE".to_owned(), value.to_owned())])
    }

    /// A lookup over fixed secrets, by their full path.
    fn secrets(
        known: &[(&str, &str)],
    ) -> impl Fn(&SecretPath) -> Option<Zeroizing<String>> + use<> {
        let known: BTreeMap<SecretPath, String> = known
            .iter()
            .map(|(path, value)| (path.parse().unwrap(), (*value).to_owned()))
            .collect();
        move |path| known.get(path).map(|value| Zeroizing::new(value.clone()))
    }

    fn resolved(
        value: &str,
        space_path: &str,
        known: &[(&str, &str)],
    ) -> Result<String, PlaceholderError> {
        resolve(&env(value), &space(space_path), secrets(known))
            .map(|env| env["VALUE"].as_str().to_owned())
    }

    #[test]
    fn a_placeholder_is_replaced_inside_other_text() {
        assert_eq!(
            resolved(
                "postgres://app:${secret:db_password}@db:5432",
                "my-app",
                &[("my-app/db_password", "s3cret")],
            ),
            Ok("postgres://app:s3cret@db:5432".to_owned())
        );
        // Text without placeholders stays as it is, `$` included.
        assert_eq!(
            resolved("a $HOME ${HOME} $ end$", "my-app", &[]),
            Ok("a $HOME ${HOME} $ end$".to_owned())
        );
    }

    #[test]
    fn the_nearest_scope_wins() {
        let all = [
            ("my-app/api/x", "api"),
            ("my-app/x", "app"),
            ("x", "cluster"),
        ];
        assert_eq!(
            resolved("${secret:x}", "my-app/api", &all),
            Ok("api".into())
        );
        assert_eq!(
            resolved("${secret:x}", "my-app/api", &all[1..]),
            Ok("app".into())
        );
        assert_eq!(
            resolved("${secret:x}", "my-app/api", &all[2..]),
            Ok("cluster".into())
        );
        // A scoped name names exactly that secret.
        assert_eq!(
            resolved("${secret:my-app/x}", "my-app/api", &all),
            Ok("app".into())
        );
        // A secret of a child space is not visible from its parent.
        assert_eq!(resolved("${secret:x}", "my-app", &all), Ok("app".into()));
        assert_eq!(
            resolved("${secret:y}", "my-app/api", &all),
            Err(PlaceholderError::Unknown { name: "y".into() })
        );
    }

    #[test]
    fn a_sibling_scope_is_not_visible() {
        let known = [("my-app/workers/key", "k")];
        assert_eq!(
            resolved("${secret:my-app/workers/key}", "my-app/api", &known),
            Err(PlaceholderError::NotVisible {
                name: "my-app/workers/key".into(),
                space: space("my-app/api"),
            })
        );
        // Nor is one of a child space, or of a space that only shares a prefix.
        assert!(matches!(
            resolved("${secret:my-app/workers/key}", "my-app", &known),
            Err(PlaceholderError::NotVisible { .. })
        ));
        assert!(matches!(
            resolved("${secret:my-app/key}", "my-app-2", &[("my-app/key", "k")]),
            Err(PlaceholderError::NotVisible { .. })
        ));
        let error = resolved("${secret:my-app/workers/key}", "my-app/api", &known)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "secret my-app/workers/key is not visible from my-app/api"
        );
    }

    #[test]
    fn a_literal_placeholder_obeys_the_same_rules() {
        // What `secret("…")` in compose.rhai returns.
        let from_secret = |name: &str| format!("${{secret:{name}}}");
        let known = [("my-app/api/token", "t"), ("my-app/workers/key", "k")];
        for name in ["token", "my-app/api/token", "my-app/workers/key", "nothing"] {
            let typed = format!("${{secret:{name}}}");
            assert_eq!(typed, from_secret(name));
            assert_eq!(
                resolved(&typed, "my-app/api", &known),
                resolved(&from_secret(name), "my-app/api", &known),
                "{name}"
            );
        }
        assert_eq!(
            resolved("${secret:my-app/api/token}", "my-app/api", &known),
            Ok("t".into())
        );
        assert!(matches!(
            resolved("${secret:my-app/workers/key}", "my-app/api", &known),
            Err(PlaceholderError::NotVisible { .. })
        ));
    }

    #[test]
    fn placeholders_inside_a_secret_value_stay_as_they_are() {
        let known = [("a", "x${secret:b}y"), ("b", "B"), ("c", "$${")];
        assert_eq!(
            resolved("${secret:a}", "my-app", &known),
            Ok("x${secret:b}y".into())
        );
        assert_eq!(resolved("${secret:c}", "my-app", &known), Ok("$${".into()));
    }

    #[test]
    fn an_escaped_placeholder_is_literal() {
        let known = [("x", "X")];
        assert_eq!(
            resolved("$${secret:x}", "my-app", &known),
            Ok("${secret:x}".into())
        );
        assert_eq!(
            resolved("$${secret:x} ${secret:x}", "my-app", &known),
            Ok("${secret:x} X".into())
        );
        assert_eq!(resolved("$${", "my-app", &known), Ok("${".into()));
        // An escape of an unknown or unclosed placeholder is fine too.
        assert_eq!(
            resolved("$${secret:nothing", "my-app", &known),
            Ok("${secret:nothing".into())
        );
    }

    #[test]
    fn credentials_of_registries_come_from_the_nearest_space_and_only_for_pulls() {
        let secret = |username: &str| {
            format!(r#"{{"registry":"ghcr.io","username":"{username}","password":"p"}}"#)
        };
        let (cluster, app) = (secret("cluster"), secret("app"));
        let known = [
            ("__registry_ghcr_io", cluster.as_str()),
            ("my-app/__registry_ghcr_io", app.as_str()),
        ];
        let user = |image: &str, space: &str| {
            let lookup = |path: &SecretPath| {
                let path = path.to_string();
                let (_, value) = known.iter().find(|(name, _)| *name == path)?;
                Some(Zeroizing::new((*value).to_owned()))
            };
            credentials_for(image, &space.parse().unwrap(), lookup).map(|c| c.username)
        };

        assert_eq!(user("ghcr.io/me/app", "my-app/api").as_deref(), Some("app"));
        assert_eq!(user("ghcr.io/me/app", "other").as_deref(), Some("cluster"));
        assert_eq!(user("quay.io/me/app", "my-app"), None);
        assert!(matches!(
            resolved("${secret:__registry_ghcr_io}", "my-app", &known),
            Err(PlaceholderError::Registry { .. })
        ));
    }

    #[test]
    fn errors_never_contain_a_value() {
        let value = "very-secret-value";
        let known = [("my-app/workers/key", value), ("x", value)];
        let failures = [
            "${secret:my-app/workers/key}",
            "${secret:x} ${secret:unknown}",
            "${secret:x} ${secret:x",
            "${secret:x} ${secret:not a name}",
            "${secret:}",
        ];
        for text in failures {
            let error = resolved(text, "my-app/api", &known).unwrap_err();
            for shown in [error.to_string(), format!("{error:?}")] {
                assert!(!shown.contains(value), "{text}: {shown}");
            }
        }
        assert_eq!(
            resolved("ab${secret:x", "my-app", &known),
            Err(PlaceholderError::Malformed { at: 2 })
        );
        assert_eq!(
            resolved("${secret:-}", "my-app", &known),
            Err(PlaceholderError::Malformed { at: 0 })
        );
    }
}
