//! The signed operation envelope (orchester.md §7, Q4) and its payload.

use anyhow::{Context, bail};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use serde::{Deserialize, Serialize};
use ssh_key::{HashAlg, PublicKey, SshSig};
use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;
use types::{
    ClusterConfig, Container, ContainerPath, NodeState, OsUpdatePolicy, Pin, SecretPath, SpacePath,
    UpgradeBinary,
};

use crate::Hlc;

/// The `sshsig` namespace of an operation's signature.
pub const OPERATION_NAMESPACE: &str = "orchester-operation";

/// The only envelope layout so far.
pub const SCHEMA_VERSION: u16 = 1;

/// The hash `sshsig` signs, as for every other root signature: SHA-512,
/// because ssh-agent clients sign RSA keys with it.
pub const SIGNATURE_HASH: HashAlg = HashAlg::Sha512;

/// The blake3 hash of a signed operation; its key in the state document is
/// `ops/<hex>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct OpHash(pub [u8; 32]);

impl fmt::Display for OpHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&HEXLOWER.encode(&self.0))
    }
}

impl FromStr for OpHash {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> anyhow::Result<Self> {
        let bytes = HEXLOWER
            .decode(text.as_bytes())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .with_context(|| format!("`{text}` is not an operation hash (64 hex characters)"))?;
        Ok(Self(bytes))
    }
}

/// A change to cluster state, signed by the root key or a delegated key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SignedOperation {
    pub schema_version: u16,
    /// postcard of an [`Operation`].
    pub payload: Vec<u8>,
    /// The Biscuit chain authorizing the signer; empty for the root key.
    pub token: Vec<u8>,
    pub clock: Hlc,
    /// PEM `sshsig` in [`OPERATION_NAMESPACE`] over [`signed_bytes`].
    pub signature: String,
}

/// The bytes an operation's signature covers.
pub fn signed_bytes(schema_version: u16, payload: &[u8], token: &[u8], clock: Hlc) -> Vec<u8> {
    postcard::to_allocvec(&(schema_version, payload, token, clock))
        .expect("serializing to a Vec cannot fail")
}

impl SignedOperation {
    /// blake3 of the postcard of the whole envelope, signature included.
    pub fn hash(&self) -> OpHash {
        OpHash(*blake3::hash(&self.to_bytes()).as_bytes())
    }

    /// The key that made the signature, whether or not it is valid.
    pub fn signer(&self) -> anyhow::Result<PublicKey> {
        Ok(self.sshsig()?.public_key().clone().into())
    }

    /// Checks the signature against the key inside it, then decodes the
    /// payload. Returns the signer and the operation. Says nothing about
    /// whether the signer may make the change.
    pub fn verify(&self) -> anyhow::Result<(PublicKey, Operation)> {
        let sshsig = self.sshsig()?;
        let signer = PublicKey::from(sshsig.public_key().clone());
        let bytes = signed_bytes(self.schema_version, &self.payload, &self.token, self.clock);
        signer
            .verify(OPERATION_NAMESPACE, &bytes, &sshsig)
            .map_err(|_| anyhow::anyhow!("the signature does not match the operation"))?;
        if self.schema_version != SCHEMA_VERSION {
            bail!("unknown schema version {}", self.schema_version);
        }
        let operation =
            postcard::from_bytes(&self.payload).context("the payload is not a valid operation")?;
        Ok((signer, operation))
    }

    fn sshsig(&self) -> anyhow::Result<SshSig> {
        SshSig::from_pem(&self.signature).context("the signature is not valid")
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        postcard::to_allocvec(self).expect("serializing to a Vec cannot fail")
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        postcard::from_bytes(bytes).context("Not a valid signed operation")
    }

    /// The operation as one line of text, to pass it on the command line or
    /// over SSH.
    pub fn encode(&self) -> String {
        BASE64URL_NOPAD.encode(&self.to_bytes())
    }

    pub fn decode(text: &str) -> anyhow::Result<Self> {
        let bytes = BASE64URL_NOPAD
            .decode(text.trim().as_bytes())
            .context("Not a valid signed operation")?;
        Self::from_bytes(&bytes)
    }
}

/// Signs an operation with a private key at hand. Outside tests keys sign
/// through the SSH agent.
#[cfg(any(test, feature = "test-util"))]
pub fn sign_with(
    key: &ssh_key::PrivateKey,
    operation: &Operation,
    token: Vec<u8>,
    clock: Hlc,
) -> SignedOperation {
    let payload = postcard::to_allocvec(operation).expect("serializing to a Vec cannot fail");
    let bytes = signed_bytes(SCHEMA_VERSION, &payload, &token, clock);
    let signature = SshSig::sign(key, OPERATION_NAMESPACE, SIGNATURE_HASH, &bytes)
        .expect("the test key signs")
        .to_pem(ssh_key::LineEnding::LF)
        .expect("a signature encodes as PEM");
    SignedOperation {
        schema_version: SCHEMA_VERSION,
        payload,
        token,
        clock,
        signature,
    }
}

/// What an operation changes. Only grows at the end (Part III "Wire enums").
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Operation {
    /// Sets the containers of the deployment `root`.
    Deploy {
        root: SpacePath,
        containers: Vec<Container>,
        seq: u64,
    },
    /// Deletes the deployment `root`.
    Undeploy { root: SpacePath, seq: u64 },
    /// Restarts every container of the deployment `root`.
    Redeploy { root: SpacePath, seq: u64 },
    /// Records a delegated key and what its token grants (D4.2). Root key
    /// only.
    RegisterKey {
        name: String,
        /// OpenSSH public key.
        key: String,
        rights: Vec<String>,
        /// The space prefixes it may act in; empty means all spaces
        /// (`--space '*'`).
        spaces: Vec<SpacePath>,
        /// Unix milliseconds.
        expires_at: Option<u64>,
        /// The revocation id of the token's root block.
        revocation_id: Vec<u8>,
        seq: u64,
    },
    /// Revokes a delegated key's token (D4.4, Q6): every operation signed
    /// with a token carrying one of `revocation_ids` is invalid unless its
    /// hash is in `keep`. Root key only.
    RevokeKey {
        name: String,
        revocation_ids: Vec<Vec<u8>>,
        keep: BTreeSet<OpHash>,
        seq: u64,
    },
    /// Pins a container to a node, or lets its owner pick one and keep it
    /// (`Pin::Auto`); wins over the `pin` in `compose.rhai` (D8.7).
    SetPin {
        container: ContainerPath,
        pin: Pin,
        seq: u64,
    },
    /// Removes the operator's pin of a container; the `pin` in
    /// `compose.rhai` counts again (D8.7).
    ClearPin { container: ContainerPath, seq: u64 },
    /// Cordons or drains a node, or lets it take containers again (D8.8).
    SetNodeState {
        node: [u8; 32],
        state: NodeState,
        seq: u64,
    },
    /// Starts a generation of the cluster secrets key (D10.1): its age
    /// recipient, and its identity wrapped to node ids (`age::ssh`
    /// recipients of the node keys). `generation` is the last one + 1, or 1.
    SetSecretsKey {
        generation: u32,
        /// `age1…`
        recipient: String,
        /// `(node id, age ciphertext of the identity)`.
        wrapped: Vec<([u8; 32], Vec<u8>)>,
        seq: u64,
    },
    /// Sets a secret's value, encrypted to the recipient of `generation`
    /// (D10.1).
    SetSecret {
        path: SecretPath,
        generation: u32,
        /// The age ciphertext of the value.
        ciphertext: Vec<u8>,
        seq: u64,
    },
    /// Deletes a secret (D10.1).
    DeleteSecret { path: SecretPath, seq: u64 },
    /// Publishes the orchester version every node upgrades to (D12.1), a
    /// binary per target in the blob store; or, with `rollback`, an
    /// earlier version to go back to.
    Upgrade {
        /// A semantic version, e.g. `1.2.0`.
        version: String,
        binaries: Vec<UpgradeBinary>,
        rollback: bool,
        seq: u64,
    },
    /// Sets the cluster's config from `cluster.rhai` (D14.3): the power
    /// policy of each node.
    ApplyClusterConfig { config: ClusterConfig, seq: u64 },
    /// Lets the nodes that run orchester-os update themselves (D19.8), or
    /// with `None` stops that.
    SetOsUpdates {
        policy: Option<OsUpdatePolicy>,
        seq: u64,
    },
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ssh_key::PrivateKey;
    use types::ContainerSpec;

    pub(crate) fn key() -> PrivateKey {
        PrivateKey::random(&mut ssh_key::rand_core::OsRng, ssh_key::Algorithm::Ed25519).unwrap()
    }

    fn deploy() -> Operation {
        Operation::Deploy {
            root: "my-app".parse().unwrap(),
            containers: vec![Container {
                space: "my-app".parse().unwrap(),
                name: "web".to_owned(),
                spec: spec(),
            }],
            seq: 1,
        }
    }

    fn spec() -> ContainerSpec {
        ContainerSpec {
            image: "nginx".to_owned(),
            replicas: 1,
            volumes: vec![],
            env: Default::default(),
            ports: vec![],
            resources: None,
            pin: None,
            proxy: None,
            backend: None,
            command: None,
            power: None,
            egress: Default::default(),
        }
    }

    fn clock(wall_ms: u64) -> Hlc {
        Hlc {
            wall_ms,
            logical: 0,
        }
    }

    #[test]
    fn a_signed_operation_verifies_and_names_its_signer() {
        let key = key();
        let signed = sign_with(&key, &deploy(), vec![], clock(1));

        let (signer, operation) = signed.verify().unwrap();

        assert_eq!(signer.key_data(), key.public_key().key_data());
        assert_eq!(
            signed.signer().unwrap().key_data(),
            key.public_key().key_data()
        );
        assert_eq!(operation, deploy());
    }

    #[test]
    fn a_tampered_field_fails_verification() {
        let signed = sign_with(&key(), &deploy(), vec![], clock(1));

        let mut payload = signed.clone();
        payload.payload = postcard::to_allocvec(&Operation::Undeploy {
            root: "my-app".parse().unwrap(),
            seq: 1,
        })
        .unwrap();
        let mut token = signed.clone();
        token.token = vec![1];
        let mut later = signed.clone();
        later.clock = clock(2);

        for tampered in [payload, token, later] {
            assert!(tampered.verify().is_err(), "{tampered:?} verified");
        }
        assert!(signed.verify().is_ok());
    }

    #[test]
    fn a_signature_in_another_namespace_fails() {
        let key = key();
        let mut signed = sign_with(&key, &deploy(), vec![], clock(1));
        let bytes = signed_bytes(
            signed.schema_version,
            &signed.payload,
            &signed.token,
            signed.clock,
        );
        signed.signature = SshSig::sign(&key, "orchester-join", SIGNATURE_HASH, &bytes)
            .unwrap()
            .to_pem(ssh_key::LineEnding::LF)
            .unwrap();

        assert!(signed.verify().is_err());
    }

    #[test]
    fn the_hash_is_the_hex_key_and_changes_with_the_signature() {
        let key = key();
        let first = sign_with(&key, &deploy(), vec![], clock(1));
        let second = sign_with(&key, &deploy(), vec![], clock(2));

        let hash = first.hash();
        let text = hash.to_string();
        assert_eq!(text.len(), 64);
        assert!(
            text.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(text.parse::<OpHash>().unwrap(), hash);
        assert_ne!(second.hash(), hash);
        assert!("not hex".parse::<OpHash>().is_err());
    }

    #[test]
    fn an_unknown_schema_version_is_refused() {
        let key = key();
        let operation = deploy();
        let payload = postcard::to_allocvec(&operation).unwrap();
        let bytes = signed_bytes(2, &payload, &[], clock(1));
        let signed = SignedOperation {
            schema_version: 2,
            payload,
            token: vec![],
            clock: clock(1),
            signature: SshSig::sign(&key, OPERATION_NAMESPACE, SIGNATURE_HASH, &bytes)
                .unwrap()
                .to_pem(ssh_key::LineEnding::LF)
                .unwrap(),
        };

        let error = signed.verify().unwrap_err();
        assert!(error.to_string().contains("unknown schema version 2"));
    }

    #[test]
    fn encode_then_decode_round_trips() {
        let signed = sign_with(&key(), &deploy(), vec![], clock(1));

        assert_eq!(SignedOperation::decode(&signed.encode()).unwrap(), signed);
    }
}
