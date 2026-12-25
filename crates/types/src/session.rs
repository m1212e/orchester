//! What goes back and forth while an admin follows a container's output or
//! works in it: between the CLI, the daemon and the helper alike.

use serde::{Deserialize, Serialize};

use crate::ContainerPath;

/// Opens a session with a replica on the node it runs on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRequest {
    pub container: ContainerPath,
    pub replica: u32,
    pub kind: SessionKind,
}

/// Grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionKind {
    /// The last `lines` lines it wrote, and with `follow` all it writes
    /// from then on.
    Logs { lines: u32, follow: bool },
    /// Runs a command in it. With a `terminal`, output and errors are one.
    Exec {
        command: Vec<String>,
        terminal: Option<Terminal>,
    },
    /// Sends what is in a volume as a tar archive. With `pause` the
    /// container stands still meanwhile, so that its files fit together.
    SaveVolume { name: String, pause: bool },
    /// Replaces what is in a volume by the tar archive on the input, once
    /// all of it has arrived. The container starts again with it.
    RestoreVolume { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terminal {
    /// What `TERM` says.
    pub name: String,
    pub size: TerminalSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSize {
    pub columns: u16,
    pub rows: u16,
}

/// Grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToSession {
    Input(#[serde(with = "serde_bytes")] Vec<u8>),
    EndOfInput,
    Resize(TerminalSize),
}

/// Grows at the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FromSession {
    /// The first one of a command is empty: it runs now.
    Output(#[serde(with = "serde_bytes")] Vec<u8>),
    ErrorOutput(#[serde(with = "serde_bytes")] Vec<u8>),
    /// The command's exit status; 0 at the end of the logs.
    Ended {
        code: u32,
    },
    /// The session could not start or go on.
    Failed {
        message: String,
    },
}
