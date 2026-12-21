//! Hidden `orchester blob add --local --file -` (D12.2): how the admin's
//! CLI puts a file into a node's blob store over SSH.

use anyhow::Context;
use clap::Subcommand;
use daemon::control;
use orchester_config::AppConfig;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Subcommand, Debug)]
pub enum BlobCommand {
    /// import a file into this node's blob store and print its hash.
    Add {
        #[arg(long, required = true, help = "Ask the daemon on this machine")]
        local: bool,
        #[arg(long, help = "The file, or - for stdin")]
        file: PathBuf,
    },
}

pub async fn handle(command: &BlobCommand, config: &AppConfig) -> anyhow::Result<()> {
    match command {
        BlobCommand::Add { file, .. } => {
            let (hash, _) = add_local(config, file).await?;
            println!("{}", state::OpHash(hash));
        }
    }
    Ok(())
}

/// Copies `file` (`-`: stdin) into the data directory's `incoming/`
/// folder and has the daemon on this machine import it. Returns its hash
/// and size.
pub(crate) async fn add_local(config: &AppConfig, file: &Path) -> anyhow::Result<([u8; 32], u64)> {
    let incoming = config.incoming_path();
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&incoming)
        .with_context(|| format!("Could not create {}", incoming.display()))?;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let staged = incoming.join(format!("{}-{nanos}", std::process::id()));
    let copied = copy_into(file, &staged);
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&staged);
        return Err(e);
    }
    let added = control::add_blob(&config.control_socket_path(), &staged).await;
    // The daemon removes it once imported; not when it failed.
    let _ = std::fs::remove_file(&staged);
    added
}

fn copy_into(file: &Path, staged: &Path) -> anyhow::Result<()> {
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(staged)
        .with_context(|| format!("Could not create {}", staged.display()))?;
    let mut input: Box<dyn Read> = if file == Path::new("-") {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(
            std::fs::File::open(file).with_context(|| format!("Cannot read {}", file.display()))?,
        )
    };
    std::io::copy(&mut input, &mut out).context("Could not copy the file")?;
    out.flush()?;
    Ok(())
}
