use anyhow::Context;
use clap::Args;
use daemon::signed::{Claims, SIGNATURE_HASH, Signed};
use ssh_key::SshSig;
use state::{Hlc, OPERATION_NAMESPACE, Operation, SCHEMA_VERSION, SignedOperation};
use std::path::{Path, PathBuf};

use crate::init;

/// Which key in the SSH agent is the root key.
#[derive(Args, Debug)]
#[command(next_help_heading = "Root key")]
pub struct RootKeyArgs {
    #[arg(
        long,
        help = "The public key file of the root key, to pick it from the keys in the SSH agent"
    )]
    pub pubkey: Option<PathBuf>,
}

/// Signs claims with the root key in the SSH agent. The private key never
/// leaves the agent.
pub fn sign<C: Claims>(args: &RootKeyArgs, claims: &C) -> anyhow::Result<Signed<C>> {
    let signature = sshsig(args, C::NAMESPACE, &claims.to_bytes()?)?;
    Signed::new(claims, &signature)
}

/// Signs an operation with the root key in the SSH agent, with the clock of
/// this machine.
pub fn sign_operation(
    args: &RootKeyArgs,
    operation: &Operation,
    token: Vec<u8>,
) -> anyhow::Result<SignedOperation> {
    let clock = Hlc::now(None);
    let payload = postcard::to_stdvec(operation)?;
    let bytes = state::signed_bytes(SCHEMA_VERSION, &payload, &token, clock);
    let signature = sshsig(args, OPERATION_NAMESPACE, &bytes)?;
    Ok(SignedOperation {
        schema_version: SCHEMA_VERSION,
        payload,
        token,
        clock,
        signature: signature.to_pem(ssh_key::LineEnding::LF)?,
    })
}

/// An `sshsig` by the root key in the SSH agent over `data`.
fn sshsig(args: &RootKeyArgs, namespace: &str, data: &[u8]) -> anyhow::Result<SshSig> {
    let root_key = init::root_key_from_agent(args.pubkey.as_deref())?;

    let socket = std::env::var_os("SSH_AUTH_SOCK")
        .ok_or_else(|| anyhow::anyhow!("No SSH agent found: SSH_AUTH_SOCK is not set"))?;
    let mut agent = ssh_agent_client_rs::Client::connect(Path::new(&socket))
        .context("Failed to connect to the SSH agent")?;

    let signed_data = SshSig::signed_data(namespace, SIGNATURE_HASH, data)?;
    let signature = agent
        .sign(&root_key, &signed_data)
        .context("The SSH agent could not sign with the root key. Is it loaded into the agent?")?;
    Ok(SshSig::new(
        root_key.key_data().clone(),
        namespace,
        SIGNATURE_HASH,
        signature,
    )?)
}
