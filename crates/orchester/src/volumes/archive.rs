//! `orchester volumes backup` and `restore`: what is in a volume, as a tar
//! archive from or for the node that has it.

use anyhow::Context;
use orchester_config::AppConfig;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use types::{FromSession, SessionKind, SessionRequest, ToSession, VolumeCopy, VolumeEntry};
use volume::wire;

use super::{VolumeArgs, VolumesArgs, confirm, node_column, pick, volumes};
use crate::connection::Session;

const CHUNK: usize = 64 * 1024;

pub(super) async fn backup(
    volume: &VolumeArgs,
    output: Option<&Path>,
    pause: bool,
    common: &VolumesArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        output.is_some() || !std::io::stdout().is_terminal(),
        "This writes an archive. Name a file with --output, or redirect it"
    );
    let entry = find(volume, common, config).await?;
    let kind = SessionKind::SaveVolume {
        name: volume.name.clone(),
        pause,
    };
    let mut session = open(volume, &entry, kind, common, config).await?;
    let written = match output {
        None => save(&mut session, &mut tokio::io::stdout()).await?,
        Some(path) => {
            // An archive that broke off never has the name of a whole one.
            let mut part = path.as_os_str().to_owned();
            part.push(".part");
            let part = PathBuf::from(part);
            let mut file = File::create(&part)
                .await
                .with_context(|| format!("Cannot write {}", part.display()))?;
            let saved = async {
                let written = save(&mut session, &mut file).await?;
                file.sync_all().await?;
                tokio::fs::rename(&part, path).await?;
                anyhow::Ok(written)
            }
            .await;
            if saved.is_err() {
                let _ = tokio::fs::remove_file(&part).await;
            }
            saved?
        }
    };
    session.close().await;
    eprintln!(
        "Saved volume {} of {}, replica {} ({})",
        volume.name,
        volume.container,
        volume.replica,
        size(written)
    );
    Ok(())
}

async fn save(session: &mut Session, out: &mut (impl AsyncWrite + Unpin)) -> anyhow::Result<u64> {
    let mut written = 0;
    loop {
        match wire::receive(&mut session.from)
            .await
            .context("The connection to the node broke")?
        {
            FromSession::Output(bytes) | FromSession::ErrorOutput(bytes) => {
                out.write_all(&bytes).await?;
                written += bytes.len() as u64;
            }
            FromSession::Ended { .. } => {
                out.flush().await?;
                return Ok(written);
            }
            FromSession::Failed { message } => anyhow::bail!(message),
        }
    }
}

pub(super) async fn restore(
    volume: &VolumeArgs,
    input: Option<&Path>,
    yes: bool,
    common: &VolumesArgs,
    config: &AppConfig,
) -> anyhow::Result<()> {
    let mut archive: Box<dyn AsyncRead + Unpin> = match input {
        Some(path) => Box::new(
            File::open(path)
                .await
                .with_context(|| format!("Cannot read {}", path.display()))?,
        ),
        None => {
            anyhow::ensure!(
                !std::io::stdin().is_terminal(),
                "This reads an archive. Name the file with --input, or pipe it in"
            );
            Box::new(tokio::io::stdin())
        }
    };
    let entry = find(volume, common, config).await?;
    let what = format!(
        "what is in volume {} of {}, replica {}, on node {}",
        volume.name,
        volume.container,
        volume.replica,
        node_column(&entry)
    );
    if !yes {
        confirm(&format!("Replace {what}? What is in it now is lost."))?;
    }
    let kind = SessionKind::RestoreVolume {
        name: volume.name.clone(),
    };
    let mut session = open(volume, &entry, kind, common, config).await?;
    let sent = send(&mut session, &mut archive).await?;
    session.close().await;
    println!(
        "Replaced {what} ({}). Its container starts again",
        size(sent)
    );
    Ok(())
}

/// Sends the archive and waits until the node has put it in place.
async fn send(
    session: &mut Session,
    archive: &mut (impl AsyncRead + Unpin),
) -> anyhow::Result<u64> {
    let (from, to) = (&mut session.from, &mut session.to);
    let send = async {
        let mut chunk = vec![0; CHUNK];
        let mut sent = 0;
        loop {
            let read = archive.read(&mut chunk).await?;
            if read == 0 {
                wire::send(to, &ToSession::EndOfInput).await?;
                return anyhow::Ok(sent);
            }
            wire::send(to, &ToSession::Input(chunk[..read].to_vec())).await?;
            sent += read as u64;
        }
    };
    let answer = async {
        match wire::receive(from)
            .await
            .context("The connection to the node broke. The volume may be as it was")?
        {
            FromSession::Ended { .. } => Ok(()),
            FromSession::Failed { message } => Err(anyhow::anyhow!(message)),
            other => Err(anyhow::anyhow!(
                "Unexpected answer from the node: {other:?}"
            )),
        }
    };
    tokio::pin!(send, answer);
    let sent = tokio::select! {
        // Why it takes no more says more than that it does not.
        biased;
        answered = &mut answer => {
            answered?;
            anyhow::bail!("The node ended before it had the whole archive");
        }
        sent = &mut send => sent,
    };
    match sent {
        Ok(sent) => answer.await.map(|()| sent),
        Err(e) => Err(answer.await.err().unwrap_or(e)),
    }
}

/// The volume on the node to ask: of a replicated one, the copy in use.
async fn find(
    volume: &VolumeArgs,
    common: &VolumesArgs,
    config: &AppConfig,
) -> anyhow::Result<VolumeEntry> {
    let entries = volumes(Some(volume.container.space.clone()), common, config).await?;
    let holding: Vec<&VolumeEntry> = entries
        .iter()
        .filter(|entry| {
            entry.container == volume.container
                && entry.replica == volume.replica
                && entry.name == volume.name
        })
        .collect();
    let is_replicated = holding.iter().any(|entry| entry.copy.is_some());
    if is_replicated {
        let serving = holding
            .iter()
            .find(|entry| entry.copy == Some(VolumeCopy::Serving));
        return Ok((*serving.with_context(|| {
            format!(
                "No container uses volume {} of {} now, so none of its copies is open. Deploy the container first",
                volume.name, volume.container
            )
        })?)
        .clone());
    }
    Ok(pick(&holding, volume.node.as_deref())?.clone())
}

async fn open(
    volume: &VolumeArgs,
    entry: &VolumeEntry,
    kind: SessionKind,
    common: &VolumesArgs,
    config: &AppConfig,
) -> anyhow::Result<Session> {
    let request = SessionRequest {
        container: volume.container.clone(),
        replica: volume.replica,
        kind,
    };
    Session::open(
        &entry.node,
        &request,
        &common.target,
        &common.root_key,
        config,
    )
    .await
}

fn size(bytes: u64) -> String {
    let mut size = bytes as f64;
    for unit in ["bytes", "KiB", "MiB", "GiB"] {
        if size < 1024.0 {
            return match unit {
                "bytes" => format!("{bytes} bytes"),
                unit => format!("{size:.1} {unit}"),
            };
        }
        size /= 1024.0;
    }
    format!("{size:.1} TiB")
}

#[cfg(test)]
mod tests {
    use super::size;

    #[test]
    fn sizes_are_short() {
        assert_eq!(size(12), "12 bytes");
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(3 << 40), "3.0 TiB");
    }
}
