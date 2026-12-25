//! Credentials for registries. They are kept as secrets of a space (or the
//! whole cluster) under a name made from the registry's.

use serde::{Deserialize, Serialize};

/// How the names of secrets start that hold credentials for a registry.
/// No container can read them.
const PREFIX: &str = "__registry_";
/// Docker Hub, which an image without a registry comes from.
const DOCKER_HUB: &str = "docker.io";

/// What a node logs in to a registry with, as the secret holds it (JSON).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryCredentials {
    /// The registry they are for; they go nowhere else.
    pub registry: String,
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for RegistryCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryCredentials")
            .field("registry", &self.registry)
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// The registry `image` comes from: `ghcr.io/me/app:1` → `ghcr.io`.
pub fn registry_of(image: &str) -> &str {
    match image.split_once('/') {
        Some((first, _)) if first.contains(['.', ':']) || first == "localhost" => canonical(first),
        _ => DOCKER_HUB,
    }
}

/// The name a registry goes by here: Docker Hub has several.
pub fn canonical(registry: &str) -> &str {
    match registry {
        "index.docker.io" | "registry-1.docker.io" | "registry.hub.docker.com" => DOCKER_HUB,
        other => other,
    }
}

/// The name of the secret with the credentials for `registry`: `.`, `-`
/// and `:` become one, two and three `_`, as a secret's name has no other
/// character.
pub fn registry_secret_name(registry: &str) -> Result<String, String> {
    let invalid = || format!("`{registry}` is not a registry: write its host, such as `ghcr.io`");
    let mut name = PREFIX.to_owned();
    for c in registry.chars() {
        match c {
            'a'..='z' | '0'..='9' => name.push(c),
            '.' => name.push('_'),
            '-' => name.push_str("__"),
            ':' => name.push_str("___"),
            _ => return Err(invalid()),
        }
    }
    if !crate::is_valid_secret_name(&name) {
        return Err(format!("the name of the registry `{registry}` is too long"));
    }
    // Only names that can be read back, which leaves out no real host.
    if registry_of_secret(&name).as_deref() != Some(registry) {
        return Err(invalid());
    }
    Ok(name)
}

/// The registry whose credentials the secret `name` holds, if it does.
pub fn registry_of_secret(name: &str) -> Option<String> {
    let mut rest = name.strip_prefix(PREFIX)?;
    let mut registry = String::new();
    while let Some(c) = rest.chars().next() {
        let marks = rest.len() - rest.trim_start_matches('_').len();
        match marks {
            0 => registry.push(c),
            1 => registry.push('.'),
            2 => registry.push('-'),
            3 => registry.push(':'),
            4 => registry.push_str("--"),
            _ => return None,
        }
        rest = &rest[marks.max(1)..];
    }
    (!registry.is_empty()).then_some(registry)
}

/// Whether a secret's name says that it holds credentials for a registry.
pub fn is_registry_secret(name: &str) -> bool {
    name.starts_with(PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_image_names_its_registry_or_comes_from_docker_hub() {
        for (image, registry) in [
            ("nginx", "docker.io"),
            ("me/app:1", "docker.io"),
            ("index.docker.io/me/app", "docker.io"),
            ("ghcr.io/me/app@sha256:00", "ghcr.io"),
            ("registry:5000/app", "registry:5000"),
            ("localhost/app", "localhost"),
        ] {
            assert_eq!(registry_of(image), registry, "{image}");
        }
    }

    #[test]
    fn the_name_of_the_secret_leads_back_to_the_registry() {
        for registry in [
            "ghcr.io",
            "registry:5000",
            "europe-west3-docker.pkg.dev",
            "123456789012.dkr.ecr.eu-central-1.amazonaws.com",
            "xn--bcher-kva.example",
        ] {
            let name = registry_secret_name(registry).unwrap();
            assert!(crate::is_valid_secret_name(&name), "{name}");
            assert_eq!(registry_of_secret(&name).as_deref(), Some(registry));
        }
        assert_eq!(registry_of_secret("db_password"), None);
    }

    #[test]
    fn what_is_no_host_is_refused() {
        let long = "a".repeat(60);
        for bad in [
            "",
            "https://ghcr.io",
            "ghcr.io/me",
            "GHCR.io",
            "a..b",
            &long,
        ] {
            assert!(registry_secret_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_password_is_never_shown() {
        let credentials = RegistryCredentials {
            registry: "ghcr.io".to_owned(),
            username: "me".to_owned(),
            password: "hush".to_owned(),
        };

        assert!(!format!("{credentials:?}").contains("hush"));
    }
}
