use std::path::PathBuf;

use crate::ContainerId;

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RuntimeError {
    #[error("image `{0}` not found")]
    ImageNotFound(String),
    #[error("container `{}` not found", .0.0)]
    ContainerNotFound(ContainerId),
    #[error("the container runtime is not available: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ClusterError {
    #[error("this node is not a member of the cluster")]
    NotAMember,
    #[error("the cluster state is not available: {0}")]
    Unavailable(String),
}

/// A problem in a `compose.rhai`, shown as `<file>:<line>: <message>`.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub struct ComposeError {
    pub file: PathBuf,
    pub line: Option<usize>,
    pub message: String,
}

impl std::fmt::Display for ComposeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.file.display())?;
        if let Some(line) = self.line {
            write!(f, ":{line}")?;
        }
        write!(f, ": {}", self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compose_error_names_the_file_and_line() {
        let error = ComposeError {
            file: "my-app/compose.rhai".into(),
            line: Some(4),
            message: "unknown field `imag`".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "my-app/compose.rhai:4: unknown field `imag`"
        );
    }

    #[test]
    fn a_compose_error_without_a_line_leaves_it_out() {
        let error = ComposeError {
            file: "my-app/compose.rhai".into(),
            line: None,
            message: "bad name".to_owned(),
        };

        assert_eq!(error.to_string(), "my-app/compose.rhai: bad name");
    }

    #[test]
    fn a_runtime_error_names_what_is_missing() {
        let error = RuntimeError::ContainerNotFound(ContainerId("abc".to_owned()));

        assert_eq!(error.to_string(), "container `abc` not found");
    }
}
