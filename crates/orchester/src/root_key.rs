use anyhow::Context;
use clap::Args;
use daemon::signed::{Claims, SIGNATURE_HASH, Signed};
use ssh_key::SshSig;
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
    let root_key = init::root_key_from_agent(args.pubkey.as_deref())?;

    let socket = std::env::var_os("SSH_AUTH_SOCK")
        .ok_or_else(|| anyhow::anyhow!("No SSH agent found: SSH_AUTH_SOCK is not set"))?;
    let mut agent = ssh_agent_client_rs::Client::connect(Path::new(&socket))
        .context("Failed to connect to the SSH agent")?;

    let signed_data = SshSig::signed_data(C::NAMESPACE, SIGNATURE_HASH, &claims.to_bytes()?)?;
    let signature = agent
        .sign(&root_key, &signed_data)
        .context("The SSH agent could not sign with the root key. Is it loaded into the agent?")?;
    let signature = SshSig::new(
        root_key.key_data().clone(),
        C::NAMESPACE,
        SIGNATURE_HASH,
        signature,
    )?;

    Signed::new(claims, &signature)
}
