//! The seccomp profile of every container: Docker's default one, which
//! containerd ships in the same form. `seccomp.json` is
//! `seccomp/default.json` of github.com/moby/profiles (Apache-2.0),
//! unchanged; its rules depend on the architecture and on the container's
//! capabilities, which are fixed here.

use anyhow::Context;
use oci_spec::runtime::LinuxSeccomp;
use serde::Deserialize;
use serde_json::{Map, Value, json};

const PROFILE: &str = include_str!("seccomp.json");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    default_action: String,
    default_errno_ret: u32,
    arch_map: Vec<Architecture>,
    syscalls: Vec<Rule>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Architecture {
    architecture: String,
    sub_architectures: Option<Vec<String>>,
}

/// A rule: what the runtime spec takes, and when it applies.
#[derive(Debug, Deserialize)]
struct Rule {
    #[serde(default)]
    includes: Filter,
    #[serde(default)]
    excludes: Filter,
    #[serde(default, rename = "comment")]
    _comment: Option<String>,
    #[serde(flatten)]
    syscall: Map<String, Value>,
}

/// `minKernel` is not looked at: the only one asked for is 4.8, far older
/// than what the overlay needs.
#[derive(Debug, Default, Deserialize)]
struct Filter {
    #[serde(default)]
    arches: Vec<String>,
    #[serde(default)]
    caps: Vec<String>,
}

/// The profile for a container on `arch` (`amd64`, `arm64`) that holds
/// `capabilities` (`CAP_…`).
pub fn profile(arch: &str, capabilities: &[String]) -> anyhow::Result<LinuxSeccomp> {
    let profile: Profile = serde_json::from_str(PROFILE)?;
    let native = match arch {
        "amd64" => "SCMP_ARCH_X86_64",
        "arm64" => "SCMP_ARCH_AARCH64",
        other => anyhow::bail!("There is no seccomp profile for {other}"),
    };
    let architecture = profile
        .arch_map
        .iter()
        .find(|entry| entry.architecture == native)
        .with_context(|| format!("The seccomp profile does not know {native}"))?;
    let architectures: Vec<&String> = std::iter::once(&architecture.architecture)
        .chain(architecture.sub_architectures.iter().flatten())
        .collect();
    let has_cap = |cap: &String| capabilities.contains(cap);
    let syscalls: Vec<&Map<String, Value>> = profile
        .syscalls
        .iter()
        .filter(|rule| {
            let Rule {
                includes, excludes, ..
            } = rule;
            (includes.arches.is_empty() || includes.arches.iter().any(|a| a == arch))
                && includes.caps.iter().all(has_cap)
                && !excludes.arches.iter().any(|a| a == arch)
                && !excludes.caps.iter().any(has_cap)
        })
        .map(|rule| &rule.syscall)
        .collect();
    serde_json::from_value(json!({
        "defaultAction": profile.default_action,
        "defaultErrnoRet": profile.default_errno_ret,
        "architectures": architectures,
        "syscalls": syscalls,
    }))
    .context("The seccomp profile does not fit the runtime spec")
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_spec::runtime::LinuxSeccompAction;

    #[test]
    fn the_profile_follows_architecture_and_capabilities() {
        let caps = ["CAP_SYS_CHROOT".to_string()];
        for arch in ["amd64", "arm64"] {
            let profile = profile(arch, &caps).unwrap();
            assert_eq!(profile.default_action(), LinuxSeccompAction::ScmpActErrno);
            let rules = profile.syscalls().clone().unwrap();
            let allowed = |name: &str| {
                rules.iter().any(|rule| {
                    rule.action() == LinuxSeccompAction::ScmpActAllow
                        && rule.names().iter().any(|n| n == name)
                })
            };
            for name in ["read", "execve", "chroot", "clone", "futex", "ptrace"] {
                assert!(allowed(name), "{name} on {arch}");
            }
            for name in ["mount", "bpf", "kexec_load", "reboot", "unshare", "keyctl"] {
                assert!(!allowed(name), "{name} on {arch}");
            }
            assert_eq!(allowed("arch_prctl"), arch == "amd64");
            // clone3 fails with ENOSYS, so libc falls back to clone.
            assert!(rules.iter().any(|rule| {
                rule.names().contains(&"clone3".to_string()) && rule.errno_ret() == Some(38)
            }));
        }
        assert!(super::profile("mips", &caps).is_err());
    }
}
