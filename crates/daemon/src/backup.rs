//! What a backup of the cluster holds. Nothing in it is signed: a cluster it
//! is restored to has its own root key, which signs all of it again.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use state::Snapshot;
use types::{BACKUP_FORMAT, BackupDeployment, BackupPin, BackupSecret, ClusterBackup};

use crate::cluster_id::ClusterId;
use crate::secrets::SecretsKeys;

/// The backup of what `snapshot` holds. Fails when this node cannot read a
/// secret: a backup without it would be noticed too late.
pub(crate) fn of(
    snapshot: &Snapshot,
    keys: &SecretsKeys,
    cluster: &ClusterId,
) -> anyhow::Result<ClusterBackup> {
    let secrets = snapshot
        .secrets
        .iter()
        .map(|(path, secret)| {
            let value = keys
                .decrypt(secret)
                .with_context(|| format!("Cannot read the secret {path}"))?;
            Ok(BackupSecret {
                path: path.clone(),
                value: value.as_str().to_owned(),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    Ok(ClusterBackup {
        format: BACKUP_FORMAT,
        orchester: crate::VERSION.to_owned(),
        cluster: cluster.to_string(),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_millis()
            .try_into()?,
        deployments: snapshot
            .deployments
            .iter()
            .map(|(root, deployment)| BackupDeployment {
                root: root.clone(),
                containers: deployment.containers.clone(),
            })
            .collect(),
        pins: snapshot
            .pins
            .iter()
            .filter_map(|(container, info)| {
                Some(BackupPin {
                    container: container.clone(),
                    pin: info.pin.clone()?,
                })
            })
            .collect(),
        config: snapshot
            .cluster_config
            .as_ref()
            .map(|info| info.config.clone()),
        secrets,
    })
}
