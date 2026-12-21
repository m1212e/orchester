use anyhow::Context;
use clap::Args;
use daemon::client::{SESSION_NAMESPACE, Session, SessionClaims};
use daemon::signed::{Claims, Endorsable, Endorsed, SIGNATURE_HASH, Signed, Statement};
use ssh_key::public::KeyData;
use ssh_key::{PublicKey, SshSig};
use state::{Hlc, OPERATION_NAMESPACE, Operation, SCHEMA_VERSION, SignedOperation};
use std::path::{Path, PathBuf};

use crate::init;

/// Which key in the SSH agent signs: the root key, or a delegated key with
/// its token.
#[derive(Args, Debug, Default, Clone)]
#[command(next_help_heading = "Signing key")]
pub struct RootKeyArgs {
    #[arg(
        long,
        help = "The public key file of the key to sign with, to pick it from the keys in the SSH agent: the root key, or the delegated key of --token"
    )]
    pub pubkey: Option<PathBuf>,
    #[arg(
        long,
        value_name = "FILE",
        help = "The delegation token of the key to sign with, from `orchester keys add` [default: sign with the root key]"
    )]
    pub token: Option<PathBuf>,
}

/// The key that signs, resolved from [`RootKeyArgs`], and the token it
/// attaches to operations (empty for the root key).
#[derive(Debug, Clone)]
pub struct SigningKey {
    pub key: PublicKey,
    pub token: Vec<u8>,
}

impl RootKeyArgs {
    /// Picks the key from the agent and reads the token.
    pub fn resolve(&self) -> anyhow::Result<SigningKey> {
        let token = match &self.token {
            Some(path) => read_token(path)?,
            None => Vec::new(),
        };
        let label = if token.is_empty() { "root key" } else { "key" };
        let key = init::key_from_agent(self.pubkey.as_deref(), label)?;
        Ok(SigningKey { key, token })
    }
}

/// Reads a delegation token file as `keys add` writes it: the token in
/// base64 on the first line, then `root <root key>`.
pub fn read_token(path: &Path) -> anyhow::Result<Vec<u8>> {
    let text = read_token_file(path)?;
    let first = text.lines().map(str::trim).find(|line| !line.is_empty());
    biscuit_auth::UnverifiedBiscuit::from_base64(first.unwrap_or_default())
        .and_then(|token| token.to_vec())
        .map_err(|e| anyhow::anyhow!("{} holds no delegation token: {e}", path.display()))
}

/// The root key a delegation token file names, which a joining node needs:
/// the token itself cannot name the key it is rooted in (D4.8).
pub fn read_token_root(path: &Path) -> anyhow::Result<PublicKey> {
    let text = read_token_file(path)?;
    let line = text
        .lines()
        .find_map(|line| line.trim().strip_prefix(TOKEN_ROOT_LINE))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} does not name the root key. Add a line `root <root public key>` to it.",
                path.display()
            )
        })?;
    PublicKey::from_openssh(line.trim())
        .with_context(|| format!("{} names no valid root key", path.display()))
}

/// The line of a token file that names the root key starts with this.
pub const TOKEN_ROOT_LINE: &str = "root ";

/// The contents of a token file for `token`, minted by `root`.
pub fn token_file(token_base64: &str, root: &PublicKey) -> anyhow::Result<String> {
    let mut root = root.clone();
    root.set_comment("");
    Ok(format!(
        "{token_base64}\n{TOKEN_ROOT_LINE}{}\n",
        root.to_openssh()?
    ))
}

fn read_token_file(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read the token in {}", path.display()))
}

/// Signs claims as the key [`RootKeyArgs`] picked: a root statement, or
/// with `--token` one endorsed by the delegated key's token (D4.8).
pub fn sign_statement<C: Endorsable>(
    signer: &SigningKey,
    claims: &C,
) -> anyhow::Result<Statement<C>> {
    let statement = sign_as(&signer.key, claims)?;
    Ok(if signer.token.is_empty() {
        Statement::Root(statement)
    } else {
        Statement::Endorsed(Endorsed {
            statement,
            token: signer.token.clone(),
        })
    })
}

/// Signs claims with `key`, held in the SSH agent.
pub fn sign_as<C: Claims>(key: &PublicKey, claims: &C) -> anyhow::Result<Signed<C>> {
    let signature = sshsig(key, C::NAMESPACE, &claims.to_bytes()?)?;
    Signed::new(claims, &signature)
}

/// Signs an operation with the key in the SSH agent that [`RootKeyArgs`]
/// picked, with the clock of this machine; with `--token`, as that delegated
/// key, with the token attached.
pub fn sign_operation(
    signer: &SigningKey,
    operation: &Operation,
) -> anyhow::Result<SignedOperation> {
    let clock = Hlc::now(None);
    let payload = postcard::to_stdvec(operation)?;
    let token = signer.token.clone();
    let bytes = state::signed_bytes(SCHEMA_VERSION, &payload, &token, clock);
    let signature = sshsig(&signer.key, OPERATION_NAMESPACE, &bytes)?;
    Ok(SignedOperation {
        schema_version: SCHEMA_VERSION,
        payload,
        token,
        clock,
        signature: signature.to_pem(ssh_key::LineEnding::LF)?,
    })
}

/// Signs a session for the client protocol (D0.2) as the key
/// [`RootKeyArgs`] picked, with its token.
pub fn sign_session(signer: &SigningKey, claims: &SessionClaims) -> anyhow::Result<Session> {
    let signature = sshsig(
        &signer.key,
        SESSION_NAMESPACE,
        &Session::claim_bytes(claims)?,
    )?;
    Session::new(claims, signer.token.clone(), &signature)
}

fn agent() -> anyhow::Result<ssh_agent_client_rs::Client> {
    let socket = std::env::var_os("SSH_AUTH_SOCK")
        .ok_or_else(|| anyhow::anyhow!("No SSH agent found: SSH_AUTH_SOCK is not set"))?;
    ssh_agent_client_rs::Client::connect(Path::new(&socket))
        .context("Failed to connect to the SSH agent")
}

/// An `sshsig` by `key`, held in the SSH agent, over `data`.
fn sshsig(key: &PublicKey, namespace: &str, data: &[u8]) -> anyhow::Result<SshSig> {
    let mut agent = agent()?;
    let signed_data = SshSig::signed_data(namespace, SIGNATURE_HASH, data)?;
    let signature = agent
        .sign(key, &signed_data)
        .context("The SSH agent could not sign with the key. Is it loaded into the agent?")?;
    Ok(SshSig::new(
        key.key_data().clone(),
        namespace,
        SIGNATURE_HASH,
        signature,
    )?)
}

/// Signs Biscuit root blocks with the root key in the SSH agent: a plain
/// Ed25519 signature over Biscuit's bytes (§7, `docs/findings/S1.md`).
pub struct AgentSigner {
    key: PublicKey,
    public: biscuit_auth::PublicKey,
}

impl AgentSigner {
    /// Fails for keys that cannot sign Biscuit root blocks: only
    /// `ssh-ed25519` can (S1).
    pub fn new(key: &PublicKey) -> anyhow::Result<Self> {
        let public = match key.key_data() {
            KeyData::Ed25519(_) => state::auth::biscuit_root_key(key)
                .context("The root key is not a valid Ed25519 key")?,
            KeyData::SkEd25519(_) => {
                anyhow::bail!("A FIDO root key cannot sign delegation tokens")
            }
            _ => anyhow::bail!(
                "A {} root key cannot sign delegation tokens",
                key.algorithm()
            ),
        };
        Ok(Self {
            key: key.clone(),
            public,
        })
    }
}

impl biscuit_auth::Sign for AgentSigner {
    type PublicKey = biscuit_auth::PublicKey;

    fn sign(&self, data: &[u8]) -> Result<biscuit_auth::Signature, biscuit_auth::error::Format> {
        let invalid = |e: String| biscuit_auth::error::Format::InvalidKey(e);
        let mut agent = agent().map_err(|e| invalid(format!("{e:#}")))?;
        let signature = agent
            .sign(&self.key, data)
            .map_err(|e| invalid(e.to_string()))?;
        biscuit_auth::Signature::from_bytes(signature.as_bytes())
    }

    fn public(&self) -> biscuit_auth::PublicKey {
        self.public
    }

    fn algorithm(&self) -> biscuit_auth::Algorithm {
        biscuit_auth::Algorithm::Ed25519
    }
}

/// Which key in the SSH agent is the root key, for commands that only the
/// root key signs.
#[derive(Args, Debug, Default, Clone)]
#[command(next_help_heading = "Root key")]
pub struct RootPubkeyArgs {
    #[arg(
        long,
        help = "The public key file of the root key, to pick it from the keys in the SSH agent"
    )]
    pub pubkey: Option<PathBuf>,
}

impl RootPubkeyArgs {
    pub fn args(&self) -> RootKeyArgs {
        RootKeyArgs {
            pubkey: self.pubkey.clone(),
            token: None,
        }
    }
}
