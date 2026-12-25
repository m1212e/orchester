//! What `orchester helper` answers.

use crate::containerd::{self, Containerd};
use crate::protocol::{
    HelperContainerId, HelperContainerSpec, HelperMounts, HelperRequest, HelperResponse,
};
use crate::server::Handler;
use crate::{archive, attach, session};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt};
use tokio::sync::{Mutex, OwnedMutexGuard, mpsc};
use types::{ContainerStatus, SessionKind};

/// The longest log line sent in one `LogLine`; longer lines are cut.
const MAX_LOG_LINE: usize = 64 * 1024;

/// The helper's requests, as the root service runs them.
#[derive(Clone)]
pub struct Service {
    /// containerd's socket.
    pub containerd: PathBuf,
    /// The uid of the daemon's user, which owns the TUN device.
    pub uid: u32,
    /// The directories of the node containers may use.
    pub host_paths: Arc<Vec<PathBuf>>,
    /// Held by what mounts the ESP or writes a slot: one at a time.
    pub system: Arc<Mutex<()>>,
    containers: Arc<Mutex<BTreeMap<String, Arc<Mutex<()>>>>>,
}

/// Runs what only waits for disks, away from the other requests.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work).await?
}

impl Service {
    /// The service for the user `config` names.
    pub fn new(config: &crate::HelperConfig) -> Self {
        Self {
            containerd: PathBuf::from(containerd::SOCKET),
            uid: config.uid,
            host_paths: Arc::new(config.host_paths.clone()),
            system: Default::default(),
            containers: Default::default(),
        }
    }

    /// Lets the containers go on that a helper before this one paused.
    pub async fn resume_paused(&self) -> anyhow::Result<()> {
        Containerd::connect(&self.containerd)
            .await?
            .resume_all()
            .await
    }
}

impl Handler for Service {
    async fn handle(&self, request: HelperRequest, responses: mpsc::Sender<HelperResponse>) {
        let response = match self.answer(request, &responses).await {
            Ok(response) => response,
            Err(e) => HelperResponse::Error {
                message: format!("{e:#}"),
            },
        };
        let _ = responses.send(response).await;
    }

    async fn session(
        &self,
        id: HelperContainerId,
        kind: types::SessionKind,
    ) -> anyhow::Result<tokio::net::UnixStream> {
        containerd::validate_id(&id)?;
        let containerd = Containerd::connect(&self.containerd).await?;
        let service = self.clone();
        crate::session::open(move |received, output| async move {
            match kind {
                SessionKind::Logs { lines, follow } => {
                    session::logs(&id, lines, follow, &output).await
                }
                SessionKind::Exec { command, terminal } => {
                    let terminal = terminal.as_ref();
                    session::exec(&containerd, &id, &command, terminal, received, &output).await
                }
                SessionKind::SaveVolume { name, pause } => {
                    // Nothing replaces it meanwhile.
                    let _one = service.lock(&id).await;
                    archive::save(&containerd, &id, &name, pause, output).await
                }
                SessionKind::RestoreVolume { name } => {
                    let new = archive::receive(&id, &name, received).await?;
                    let _one = service.lock(&id).await;
                    archive::replace(&containerd, &id, new).await?;
                    // The daemon misses it, and makes it again.
                    containerd.delete(&id).await?;
                    attach::detach_all(&id).await?;
                    Ok(0)
                }
            }
        })
    }
}

impl Service {
    /// Held by what makes, starts or deletes the container: it may take a
    /// while, and the daemon may ask again meanwhile.
    async fn lock(&self, id: &HelperContainerId) -> OwnedMutexGuard<()> {
        let lock = self
            .containers
            .lock()
            .await
            .entry(id.to_string())
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    /// `Failed` if the container runs without its replicated volumes: it
    /// has to start again.
    async fn status(
        &self,
        id: &HelperContainerId,
        runtime: ContainerStatus,
    ) -> anyhow::Result<ContainerStatus> {
        Ok(match runtime {
            ContainerStatus::Running if !attach::are_usable(id).await? => ContainerStatus::Failed,
            other => other,
        })
    }

    async fn create(
        &self,
        id: &HelperContainerId,
        spec: &HelperContainerSpec,
        mounts: &HelperMounts,
    ) -> anyhow::Result<()> {
        crate::volumes::validate(mounts)?;
        containerd::validate_id(id)?;
        let _one = self.lock(id).await;
        let containerd = Containerd::connect(&self.containerd).await?;
        attach::attach_for(id, mounts, self.uid).await?;
        let created = containerd.create(id, spec, mounts, &self.host_paths).await;
        if created.is_err()
            && let Err(e) = attach::detach_all(id).await
        {
            tracing::warn!("could not detach the volumes of {id}: {e:#}");
        }
        created
    }

    /// Runs a request; returns the last (or only) response.
    async fn answer(
        &self,
        request: HelperRequest,
        responses: &mpsc::Sender<HelperResponse>,
    ) -> anyhow::Result<HelperResponse> {
        let containerd = || Containerd::connect(&self.containerd);
        Ok(match request {
            HelperRequest::Version => HelperResponse::Version {
                version: crate::VERSION.into(),
            },
            HelperRequest::PullImage { image } => {
                containerd()
                    .await?
                    .pull(containerd::PULL_NAMESPACE, &image)
                    .await?;
                HelperResponse::Done
            }
            HelperRequest::WriteConfig { id, file, contents } => {
                containerd::validate_id(&id)?;
                crate::volumes::write_config(&id, &file, &contents)?;
                HelperResponse::Done
            }
            HelperRequest::PullPrivateImage {
                image,
                space,
                credentials,
            } => {
                let containerd = containerd().await?;
                for namespace in [
                    containerd::PULL_NAMESPACE,
                    &crate::protocol::namespace_of(&space),
                ] {
                    containerd
                        .pull_private(namespace, &image, &credentials)
                        .await?;
                }
                HelperResponse::Done
            }
            HelperRequest::CreateContainer { id, spec } => {
                self.create(&id, &spec, &HelperMounts::default()).await?;
                HelperResponse::Done
            }
            HelperRequest::CreateWithMounts { id, spec, mounts } => {
                self.create(&id, &spec, &mounts).await?;
                HelperResponse::Done
            }
            HelperRequest::ListVolumes => HelperResponse::Volumes {
                volumes: blocking(crate::volumes::list).await?,
            },
            HelperRequest::DeleteVolume { id, name } => {
                containerd::validate_id(&id)?;
                anyhow::ensure!(
                    // What a volume left here before it was replicated is
                    // not what the container uses.
                    attach::is_replicated(&id, &name)? || !containerd().await?.exists(&id).await?,
                    "{id} still uses its volumes; undeploy it first"
                );
                blocking(move || crate::volumes::delete(&id, &name)).await?;
                HelperResponse::Done
            }
            HelperRequest::Start { id } => {
                containerd::validate_id(&id)?;
                let _one = self.lock(&id).await;
                attach::attach_again(&id, self.uid).await?;
                containerd().await?.start(&id).await?;
                HelperResponse::Done
            }
            HelperRequest::Stop { id, timeout_secs } => {
                containerd()
                    .await?
                    .stop(&id, Duration::from_secs(timeout_secs.into()))
                    .await?;
                HelperResponse::Done
            }
            HelperRequest::Delete { id } => {
                containerd::validate_id(&id)?;
                let _one = self.lock(&id).await;
                containerd().await?.delete(&id).await?;
                attach::detach_all(&id).await?;
                HelperResponse::Done
            }
            HelperRequest::Status { id } => HelperResponse::Status {
                status: self
                    .status(&id, containerd().await?.status(&id).await?)
                    .await?,
            },
            HelperRequest::Logs { id } => {
                send_logs(&id, responses).await?;
                HelperResponse::Done
            }
            HelperRequest::List => {
                let mut containers = containerd().await?.list().await?;
                for container in &mut containers {
                    container.status = self.status(&container.id, container.status).await?;
                }
                HelperResponse::Containers { containers }
            }
            HelperRequest::CreateTun {
                address,
                prefix_len,
            } => {
                crate::net::create_tun(self.uid, address, prefix_len).await?;
                HelperResponse::Done
            }
            HelperRequest::ContainerNetwork {
                id,
                address,
                gateway,
            } => HelperResponse::Netns {
                path: crate::net::container_network(&id, address, gateway).await?,
            },
            HelperRequest::DeleteContainerNetwork { id } => {
                crate::net::delete_container_network(&id).await?;
                HelperResponse::Done
            }
            HelperRequest::ApplyFirewall { allowed } => {
                crate::firewall::apply(allowed).await?;
                HelperResponse::Done
            }
            HelperRequest::ConfigureWireGuard {
                private_key,
                port,
                address,
                peers,
            } => {
                let config = crate::wireguard::device_config(private_key.0, port, address, &peers)?;
                crate::wireguard::configure(config).await?;
                HelperResponse::Done
            }
            HelperRequest::WireGuardStatus => HelperResponse::WireGuardStatus {
                peers: crate::wireguard::status().await?,
            },
            HelperRequest::SetPeerRoute { subnet, path } => {
                crate::wireguard::set_peer_route(subnet, path).await?;
                HelperResponse::Done
            }
            HelperRequest::CreateTunDual {
                address,
                prefix_len,
                address_v6,
            } => {
                crate::net::create_tun_dual(self.uid, address, prefix_len, address_v6).await?;
                HelperResponse::Done
            }
            HelperRequest::ContainerNetworkDual {
                id,
                address,
                gateway,
                address_v6,
                gateway_v6,
            } => HelperResponse::Netns {
                path: crate::net::container_network_dual(
                    &id, address, gateway, address_v6, gateway_v6,
                )
                .await?,
            },
            HelperRequest::ConfigureWireGuardDual {
                private_key,
                port,
                address,
                peers,
                address_v6,
            } => {
                let config = crate::wireguard::device_config_dual(
                    private_key.0,
                    port,
                    address,
                    address_v6,
                    &peers,
                )?;
                crate::wireguard::configure(config).await?;
                HelperResponse::Done
            }
            HelperRequest::SetPeerRouteDual {
                subnet,
                path,
                subnet_v6,
            } => {
                crate::wireguard::set_peer_route_dual(subnet, subnet_v6, path).await?;
                HelperResponse::Done
            }
            HelperRequest::ApplyFirewallDual {
                allowed,
                allowed_v6,
            } => {
                crate::firewall::apply_dual(allowed, allowed_v6).await?;
                HelperResponse::Done
            }
            HelperRequest::ApplyIsolation {
                allowed,
                allowed_v6,
                egress,
            } => {
                crate::firewall::apply_isolation(allowed, allowed_v6, egress, None).await?;
                HelperResponse::Done
            }
            HelperRequest::ApplyIsolationWithPorts {
                allowed,
                allowed_v6,
                egress,
                published,
            } => {
                crate::firewall::apply_isolation(allowed, allowed_v6, egress, Some(published))
                    .await?;
                HelperResponse::Done
            }
            HelperRequest::Exec { id, command } => HelperResponse::Exited {
                code: containerd().await?.exec(&id, &command).await?,
            },
            HelperRequest::InstallSystem { manifest, dir } => {
                let _one = self.system.lock().await;
                blocking(move || crate::system::install(&manifest, dir.as_ref())).await?;
                HelperResponse::Done
            }
            HelperRequest::SystemStatus => {
                let _one = self.system.lock().await;
                blocking(crate::system::status).await?
            }
            HelperRequest::RestartSystem => {
                let _one = self.system.lock().await;
                blocking(crate::system::restart).await?;
                HelperResponse::Done
            }
            HelperRequest::SystemLogs { unit, lines } => HelperResponse::SystemLogs {
                lines: blocking(move || crate::system::logs(unit.as_deref(), lines)).await?,
            },
            HelperRequest::ResetSystem => {
                let _one = self.system.lock().await;
                blocking(crate::system::reset).await?;
                HelperResponse::Done
            }
            // The connection answers it itself: the socket travels next to
            // the response (`server::connection`).
            HelperRequest::BindPort { .. } | HelperRequest::Session { .. } => {
                anyhow::bail!("sockets are answered on the connection, not by a handler")
            }
        })
    }
}

/// Sends the container's output so far, a `LogLine` per line.
async fn send_logs(
    id: &HelperContainerId,
    responses: &mpsc::Sender<HelperResponse>,
) -> anyhow::Result<()> {
    containerd::validate_id(id)?;
    let path = containerd::log_path(id);
    let file = match tokio::fs::File::open(&path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("{id} has no output yet")
        }
        Err(e) => return Err(e.into()),
    };
    match tokio::fs::File::open(crate::logs::rotated(&path)).await {
        Ok(older) => send_lines(older, responses).await?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    send_lines(file, responses).await
}

/// Sends a `LogLine` per line, longer ones in pieces.
async fn send_lines(
    file: impl tokio::io::AsyncRead + Unpin,
    responses: &mpsc::Sender<HelperResponse>,
) -> anyhow::Result<()> {
    let mut lines = tokio::io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        // Bounded: a container may write gigabytes without a line's end.
        let read = (&mut lines)
            .take(MAX_LOG_LINE as u64)
            .read_until(b'\n', &mut line)
            .await?;
        if read == 0 {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        if responses
            .send(HelperResponse::LogLine { line: text })
            .await
            .is_err()
        {
            // The client left.
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn long_lines_are_sent_in_pieces() {
        let text = [b"first\n".to_vec(), vec![b'x'; MAX_LOG_LINE + 3]].concat();
        let (responses, mut sent) = mpsc::channel(16);
        send_lines(text.as_slice(), &responses).await.unwrap();
        drop(responses);
        let mut lengths = Vec::new();
        while let Some(HelperResponse::LogLine { line }) = sent.recv().await {
            lengths.push(line.len());
        }
        assert_eq!(lengths, [5, MAX_LOG_LINE, 3]);
    }
}
