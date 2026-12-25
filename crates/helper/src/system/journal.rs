//! The journal of a node nobody can log in to (D19.10).

use anyhow::Context;
use std::process::Command;

const UNITS: [&str; 4] = [
    "orchester",
    "orchester-helper",
    "orchester-enroll",
    "containerd",
];
const KERNEL: &str = "kernel";

pub const MAX_LINES: u32 = 1000;
/// So that all lines together fit into one answer.
const MAX_LINE_BYTES: usize = 1000;

/// The last `lines` lines of `unit`, or of everything orchester allows to
/// see.
pub fn read(unit: Option<&str>, lines: u32) -> anyhow::Result<Vec<String>> {
    let output = Command::new(crate::programs::journalctl()?)
        .args(arguments(unit, lines)?)
        .output()
        .context("journalctl does not run")?;
    anyhow::ensure!(
        output.status.success(),
        "journalctl failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(shorten)
        .collect())
}

pub(super) fn arguments(unit: Option<&str>, lines: u32) -> anyhow::Result<Vec<String>> {
    let service = |unit: &str| format!("_SYSTEMD_UNIT={unit}.service");
    // `--merge`: a machine whose firmware has no id gets another one at each
    // start, and its older entries are in the directories of those.
    let mut arguments: Vec<String> = [
        "--merge",
        "--no-pager",
        "--quiet",
        "--output=short-iso",
        &format!("--lines={}", lines.min(MAX_LINES)),
    ]
    .map(str::to_owned)
    .into();
    match unit {
        Some(KERNEL) => arguments.push("_TRANSPORT=kernel".into()),
        Some(unit) if UNITS.contains(&unit) => arguments.push(service(unit)),
        Some(unit) => anyhow::bail!(
            "The journal of {unit} is not for the cluster. Choose {} or {KERNEL}",
            UNITS.join(", ")
        ),
        // Matches of one field are alternatives.
        None => arguments.extend(UNITS.map(service)),
    }
    Ok(arguments)
}

fn shorten(line: &str) -> String {
    let mut end = line.len().min(MAX_LINE_BYTES);
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_line_is_cut_between_characters() {
        let line = "ä".repeat(MAX_LINE_BYTES);
        assert_eq!(shorten(&line).len(), MAX_LINE_BYTES);
        assert_eq!(shorten(&format!("a{line}")).len(), MAX_LINE_BYTES - 1);
    }
}
