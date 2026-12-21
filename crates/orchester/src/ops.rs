//! How the admin's CLI changes the cluster (Part III): read the object's
//! version from a node, build and sign the operation, submit it to that node
//! and wait for its outcome.

use orchester_config::AppConfig;
use state::{OpHash, Operation, SignedOperation};
use std::time::{Duration, Instant};
use types::{ObjectKey, OperationStatus, SpacePath};

use crate::iroh_client;
use crate::known_nodes;
use crate::node_api::{ControlSocket, NodeApi};
use crate::remote::{Remote, TargetArgs, on_any_node};
use crate::root_key::{self, RootKeyArgs, SigningKey};

const POLL_INTERVAL: Duration = Duration::from_millis(500);
const TIMEOUT: Duration = Duration::from_secs(30);

/// Changes one object of the cluster state. `build` gets the object's next
/// `seq` and whether it is live, and returns the operation to sign. Returns
/// the operation's hash and outcome, which is never `Unknown`.
pub async fn submit(
    target: &TargetArgs,
    config: &AppConfig,
    root_key: &RootKeyArgs,
    object: ObjectKey,
    build: impl Fn(u64, bool) -> anyhow::Result<Operation>,
) -> anyhow::Result<(OpHash, OperationStatus)> {
    submit_as(target, config, &root_key.resolve(config)?, object, build).await
}

/// [`submit`] with a key already picked from the agent.
pub async fn submit_as(
    target: &TargetArgs,
    config: &AppConfig,
    root_key: &SigningKey,
    object: ObjectKey,
    build: impl Fn(u64, bool) -> anyhow::Result<Operation>,
) -> anyhow::Result<(OpHash, OperationStatus)> {
    if target.local {
        let socket = ControlSocket(config.control_socket_path());
        return submit_on(&socket, root_key, object, build).await;
    }
    if target.iroh {
        let (_, known) = known_nodes::load_in_use(config)?;
        let client = iroh_client::connect_any(config, &known, None, root_key).await?;
        let submitted = submit_on(&client, root_key, object, build).await;
        client.close().await;
        return submitted;
    }

    let (_, known) = known_nodes::load_in_use(config)?;
    // The node that answers first is the one the operation goes to.
    let (node, (seq, live)) = on_any_node(target, &known, None, |remote| {
        Ok((remote.target().to_owned(), remote.object_version(&object)?))
    })?;
    let remote = Remote::new(&node, &target.remote)?;
    let operation = sign(root_key, &build(seq + 1, live)?)?;
    let hash = remote.submit_operation(&operation.encode())?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = remote.operation_status(hash)?;
        if let Some(done) = settled(hash, status, deadline)? {
            return Ok(done);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Reads the version from `node`, signs, submits to it and waits for the
/// outcome.
async fn submit_on(
    node: &impl NodeApi,
    root_key: &SigningKey,
    object: ObjectKey,
    build: impl Fn(u64, bool) -> anyhow::Result<Operation>,
) -> anyhow::Result<(OpHash, OperationStatus)> {
    let (seq, live) = node.object_version(object).await?;
    let operation = sign(root_key, &build(seq + 1, live)?)?;
    let hash = node.submit_operation(&operation).await?;
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = node.operation_status(hash).await?;
        if let Some(done) = settled(hash, status, deadline)? {
            return Ok(done);
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn sign(root_key: &SigningKey, operation: &Operation) -> anyhow::Result<SignedOperation> {
    root_key::sign_operation(root_key, operation)
}

/// The outcome once the node knows it; an error after the deadline.
fn settled(
    hash: OpHash,
    status: OperationStatus,
    deadline: Instant,
) -> anyhow::Result<Option<(OpHash, OperationStatus)>> {
    match status {
        OperationStatus::Unknown if Instant::now() >= deadline => {
            anyhow::bail!("The node did not apply the operation within 30 s")
        }
        OperationStatus::Unknown => Ok(None),
        status => Ok(Some((hash, status))),
    }
}

/// Fails unless the operation on `root` was applied. `refused` names the
/// change in "The cluster refused the {refused}".
pub fn expect_applied(
    root: &dyn std::fmt::Display,
    status: OperationStatus,
    refused: &str,
) -> anyhow::Result<()> {
    match status {
        OperationStatus::Applied => Ok(()),
        OperationStatus::Conflict { .. } => anyhow::bail!(
            "{root} was changed by someone else at the same time. Run the command again."
        ),
        OperationStatus::Invalid { reason } => {
            anyhow::bail!("The cluster refused the {refused}: {reason}")
        }
        OperationStatus::Unknown => {
            anyhow::bail!("The node did not apply the operation within 30 s")
        }
    }
}

/// Fails with "No deployment named {root}" unless the deployment is live,
/// before anything is signed.
pub fn ensure_live(root: &SpacePath, live: bool) -> anyhow::Result<()> {
    if live {
        Ok(())
    } else {
        anyhow::bail!("No deployment named {root}")
    }
}
