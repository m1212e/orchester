//! Statements signed by the cluster's root key with `sshsig`. Any node can
//! check one on its own, no matter which node passed it on, so the cluster
//! trusts the root key and not its members.

use anyhow::Context;
use data_encoding::BASE64URL_NOPAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ssh_key::{HashAlg, PublicKey, SshSig};
use std::collections::BTreeSet;
use std::marker::PhantomData;

/// The hash `sshsig` signs. SHA-512 because ssh-agent clients sign RSA keys
/// with it.
pub const SIGNATURE_HASH: HashAlg = HashAlg::Sha512;

/// What the root key can vouch for.
pub trait Claims: Serialize + DeserializeOwned {
    /// The `sshsig` namespace of the signature, so a signature made for one
    /// kind of claims, or for anything outside orchester, never passes as
    /// another.
    const NAMESPACE: &'static str;

    /// The bytes the root key signs.
    fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }
}

/// Claims together with their `sshsig` signature.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Signed<C> {
    claims: Vec<u8>,
    /// The `sshsig` signature over `claims`, PEM-encoded.
    signature: String,
    #[serde(skip)]
    kind: PhantomData<C>,
}

impl<C: Claims> Signed<C> {
    pub fn new(claims: &C, signature: &SshSig) -> anyhow::Result<Self> {
        Ok(Self {
            claims: claims.to_bytes()?,
            signature: signature.to_pem(ssh_key::LineEnding::LF)?,
            kind: PhantomData,
        })
    }

    /// Checks that `root_key` signed the claims and returns them. The claims
    /// are only read after the signature checked out.
    pub fn verify(&self, root_key: &PublicKey) -> anyhow::Result<C> {
        root_key
            .verify(C::NAMESPACE, &self.claims, &self.signature()?)
            .map_err(|_| anyhow::anyhow!("It was not signed by the cluster's root key"))?;
        postcard::from_bytes(&self.claims).context("The signed claims are not valid")
    }

    /// The claims without checking the signature: only to file the
    /// statement, never to trust it.
    pub fn unverified_claims(&self) -> anyhow::Result<C> {
        postcard::from_bytes(&self.claims).context("The signed claims are not valid")
    }

    /// The signed bytes, not yet checked.
    pub(crate) fn claim_bytes(&self) -> &[u8] {
        &self.claims
    }

    /// The key that made the signature, whether or not it is valid.
    pub fn signer(&self) -> anyhow::Result<PublicKey> {
        Ok(self.signature()?.public_key().clone().into())
    }

    fn signature(&self) -> anyhow::Result<SshSig> {
        SshSig::from_pem(&self.signature).context("The signature is not valid")
    }

    /// The statement as stored in the node registry.
    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        postcard::from_bytes(bytes).context("Not a valid signed statement")
    }

    /// The statement as one line of text, to pass it on the command line or
    /// over SSH.
    pub fn encode(&self) -> anyhow::Result<String> {
        Ok(BASE64URL_NOPAD.encode(&self.to_bytes()?))
    }

    pub fn decode(text: &str) -> anyhow::Result<Self> {
        let bytes = BASE64URL_NOPAD
            .decode(text.trim().as_bytes())
            .context("Not a valid signed statement")?;
        Self::from_bytes(&bytes)
    }

    /// Signs claims with a private key at hand. Outside tests the root key
    /// signs through the SSH agent.
    #[cfg(any(test, feature = "test-util"))]
    pub fn sign(key: &ssh_key::PrivateKey, claims: &C) -> Self {
        let signature = SshSig::sign(
            key,
            C::NAMESPACE,
            SIGNATURE_HASH,
            &claims.to_bytes().unwrap(),
        )
        .unwrap();
        Self::new(claims, &signature).unwrap()
    }
}

/// Claims a delegated key may sign too (D4.8): their own time field is the
/// `time` the delegation token is judged by.
pub trait Endorsable: Claims {
    /// Seconds since the Unix epoch.
    fn time(&self) -> u64;
}

/// Claims signed by a delegated key, in the same namespace as the root key
/// signs them, with the delegation token that lets it (D4.8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound = "")]
pub struct Endorsed<C> {
    /// The `sshsig` by the delegated key.
    pub statement: Signed<C>,
    /// The Biscuit token minted by the root key for that key.
    pub token: Vec<u8>,
}

impl<C: Endorsable> Endorsed<C> {
    /// Checks the signature with the key inside it, then the token: rooted
    /// in one of `roots`, held by the signer, granting `right` for all
    /// spaces at the claims' own time, and none of its revocation ids in
    /// `revoked`. Returns the claims.
    pub fn verify(
        &self,
        roots: &[PublicKey],
        right: &str,
        revoked: &BTreeSet<Vec<u8>>,
    ) -> anyhow::Result<C> {
        let signer = self.statement.signer()?;
        let claims = self
            .statement
            .verify(&signer)
            .map_err(|_| anyhow::anyhow!("The signature does not match the statement"))?;
        let ids =
            state::auth::check_statement_token(&self.token, roots, &signer, right, claims.time())
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        if ids.iter().any(|id| revoked.contains(id)) {
            anyhow::bail!("It was signed with a revoked key");
        }
        Ok(claims)
    }

    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        postcard::from_bytes(bytes).context("Not a valid endorsed statement")
    }

    /// Signs claims with private keys at hand. Outside tests the delegated
    /// key signs through the SSH agent.
    #[cfg(any(test, feature = "test-util"))]
    pub fn sign(key: &ssh_key::PrivateKey, token: Vec<u8>, claims: &C) -> Self {
        Self {
            statement: Signed::sign(key, claims),
            token,
        }
    }
}

/// A statement of the root key, or of a delegated key with its token.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(bound = "")]
pub enum Statement<C> {
    Root(Signed<C>),
    Endorsed(Endorsed<C>),
}

impl<C: Endorsable> Statement<C> {
    /// The claims without checking a signature, see
    /// [`Signed::unverified_claims`].
    pub fn unverified_claims(&self) -> anyhow::Result<C> {
        match self {
            Self::Root(signed) => signed.unverified_claims(),
            Self::Endorsed(endorsed) => endorsed.statement.unverified_claims(),
        }
    }

    /// A root statement verifies with one of `roots`; an endorsed one as
    /// [`Endorsed::verify`] says. Callers pick `roots` and `revoked` by what
    /// the statement does (D4.8).
    pub fn verify(
        &self,
        roots: &[PublicKey],
        right: &str,
        revoked: &BTreeSet<Vec<u8>>,
    ) -> anyhow::Result<C> {
        match self {
            Self::Root(signed) => {
                let mut error = None;
                for root in roots {
                    match signed.verify(root) {
                        Ok(claims) => return Ok(claims),
                        Err(e) => error = error.or(Some(e)),
                    }
                }
                Err(error.unwrap_or_else(|| {
                    anyhow::anyhow!("It was not signed by the cluster's root key")
                }))
            }
            Self::Endorsed(endorsed) => endorsed.verify(roots, right, revoked),
        }
    }
}

/// An admin's request that a node sleeps (D14.5): `orchester node sleep`.
/// Root-signed, or endorsed by a key with the `nodes` right for all spaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SleepClaims {
    pub cluster_id: crate::cluster_id::ClusterId,
    pub node: [u8; 32],
    /// Sleep even while containers hold the node (never its own work).
    pub force: bool,
    /// Seconds since the Unix epoch; the request is dropped after it.
    pub expires_at: u64,
}

impl Claims for SleepClaims {
    const NAMESPACE: &'static str = "orchester-sleep";
}

impl Endorsable for SleepClaims {
    fn time(&self) -> u64 {
        self.expires_at
    }
}

/// An admin's request that a node destroys its data (D19.10): `orchester
/// node reset`. Root-signed, or endorsed by a key with the `remove-node`
/// right. It has no effect before the node was removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetClaims {
    pub cluster_id: crate::cluster_id::ClusterId,
    pub node: [u8; 32],
    /// Seconds since the Unix epoch; the request is dropped after it.
    pub expires_at: u64,
}

impl Claims for ResetClaims {
    const NAMESPACE: &'static str = "orchester-reset";
}

impl Endorsable for ResetClaims {
    fn time(&self) -> u64 {
        self.expires_at
    }
}

/// A new root key, for tests.
#[cfg(any(test, feature = "test-util"))]
pub fn test_root_key() -> ssh_key::PrivateKey {
    ssh_key::PrivateKey::random(&mut ssh_key::rand_core::OsRng, ssh_key::Algorithm::Ed25519)
        .unwrap()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ssh_key::PrivateKey;

    pub(crate) fn root_key() -> PrivateKey {
        test_root_key()
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Hello(u8);

    impl Claims for Hello {
        const NAMESPACE: &'static str = "orchester-test-hello";
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    struct Bye(u8);

    impl Claims for Bye {
        const NAMESPACE: &'static str = "orchester-test-bye";
    }

    #[test]
    fn verify_returns_the_claims_signed_by_the_key() {
        let key = root_key();
        let signed = Signed::sign(&key, &Hello(1));

        assert_eq!(signed.verify(key.public_key()).unwrap(), Hello(1));
        assert_eq!(
            signed.signer().unwrap().key_data(),
            key.public_key().key_data()
        );
    }

    #[test]
    fn verify_rejects_another_key() {
        let signed = Signed::sign(&root_key(), &Hello(1));

        let error = signed.verify(root_key().public_key()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not signed by the cluster's root key")
        );
    }

    #[test]
    fn verify_rejects_a_signature_for_another_kind_of_claims() {
        let key = root_key();
        let bye = Signed::sign(&key, &Bye(1));
        // Same bytes, but signed in the namespace of `Bye`.
        let as_hello: Signed<Hello> = Signed::from_bytes(&bye.to_bytes().unwrap()).unwrap();

        assert!(as_hello.verify(key.public_key()).is_err());
    }

    #[test]
    fn verify_rejects_tampered_claims() {
        let key = root_key();
        let mut signed = Signed::sign(&key, &Hello(1));
        signed.claims = Hello(2).to_bytes().unwrap();

        assert!(signed.verify(key.public_key()).is_err());
    }

    #[test]
    fn encode_then_decode_round_trips() {
        let signed = Signed::sign(&root_key(), &Hello(1));

        assert_eq!(Signed::decode(&signed.encode().unwrap()).unwrap(), signed);
    }

    #[test]
    fn verify_accepts_an_sk_ed25519_signature() {
        use ed25519_dalek::Signer;
        use sha2::{Digest, Sha256};
        use ssh_key::public::{Ed25519PublicKey, KeyData, SkEd25519};
        use ssh_key::{Algorithm, Signature};

        // A FIDO authenticator holding this key, registered for "ssh:".
        let authenticator = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let application = "ssh:";
        let key = KeyData::SkEd25519(SkEd25519::new(
            Ed25519PublicKey(authenticator.verifying_key().to_bytes()),
            application,
        ));

        // What sshsig hands the authenticator, and what the authenticator
        // signs: sha256(application) || flags || counter || sha256(data).
        let claims = Hello(1).to_bytes().unwrap();
        let data = SshSig::signed_data(Hello::NAMESPACE, SIGNATURE_HASH, &claims).unwrap();
        let flags_and_counter = [0x01, 0, 0, 0, 1];
        let mut signed = Sha256::digest(application).to_vec();
        signed.extend(flags_and_counter);
        signed.extend(Sha256::digest(&data));
        let mut bytes = authenticator.sign(&signed).to_bytes().to_vec();
        bytes.extend(flags_and_counter);

        let signature = Signature::new(Algorithm::SkEd25519, bytes).unwrap();
        let sshsig = SshSig::new(key.clone(), Hello::NAMESPACE, SIGNATURE_HASH, signature).unwrap();
        let signed = Signed::new(&Hello(1), &sshsig).unwrap();

        assert_eq!(signed.verify(&PublicKey::from(key)).unwrap(), Hello(1));
    }

    impl Endorsable for Hello {
        fn time(&self) -> u64 {
            2_000_000_000
        }
    }

    /// A delegated key and its token from `root` with `block`.
    pub(crate) fn delegated(root: &PrivateKey, block: &str) -> (PrivateKey, Vec<u8>) {
        let key = test_root_key();
        let token = state::auth::mint_for_tests(root, key.public_key(), block);
        (key, token)
    }

    #[test]
    fn an_endorsed_statement_verifies_with_its_token() {
        let root = root_key();
        let (key, token) = delegated(
            &root,
            "right(\"join\");\nall_spaces(true);\ncheck if time($t), $t <= 2100-01-01T00:00:00Z;",
        );
        let endorsed = Endorsed::sign(&key, token.clone(), &Hello(1));
        let roots = [root.public_key().clone()];

        assert_eq!(
            endorsed.verify(&roots, "join", &BTreeSet::new()).unwrap(),
            Hello(1)
        );
        let statement = Statement::Endorsed(endorsed.clone());
        assert_eq!(
            statement.verify(&roots, "join", &BTreeSet::new()).unwrap(),
            Hello(1)
        );
        assert_eq!(
            Statement::Root(Signed::sign(&root, &Hello(2)))
                .verify(&roots, "join", &BTreeSet::new())
                .unwrap(),
            Hello(2)
        );
        // Another root key, a revoked token, or a token held by another key
        // do not verify.
        assert!(
            endorsed
                .verify(&[root_key().public_key().clone()], "join", &BTreeSet::new())
                .is_err()
        );
        let ids = state::auth::check_statement_token(&token, &roots, key.public_key(), "join", 1)
            .unwrap();
        let revoked = ids.into_iter().collect();
        assert!(endorsed.verify(&roots, "join", &revoked).is_err());
        let thief = Endorsed::sign(&root_key(), token, &Hello(1));
        assert!(thief.verify(&roots, "join", &BTreeSet::new()).is_err());
        assert_eq!(
            Endorsed::<Hello>::from_bytes(&endorsed.to_bytes().unwrap()).unwrap(),
            endorsed
        );
    }

    #[test]
    fn an_endorsed_statement_without_the_right_is_refused() {
        let root = root_key();
        let roots = [root.public_key().clone()];
        let (key, token) = delegated(&root, "right(\"deploy\");\nall_spaces(true);");
        let endorsed = Endorsed::sign(&key, token, &Hello(1));
        let error = endorsed
            .verify(&roots, "join", &BTreeSet::new())
            .unwrap_err();
        assert!(error.to_string().contains("does not allow"), "{error}");

        // The right, but not for the whole cluster.
        let (key, token) = delegated(&root, "right(\"join\");\nspace_prefix(\"my-app\");");
        let endorsed = Endorsed::sign(&key, token, &Hello(1));
        assert!(endorsed.verify(&roots, "join", &BTreeSet::new()).is_err());

        // Expired by the claims' own time.
        let (key, token) = delegated(
            &root,
            "right(\"join\");\nall_spaces(true);\ncheck if time($t), $t <= 2030-01-01T00:00:00Z;",
        );
        let endorsed = Endorsed::sign(&key, token, &Hello(1));
        assert!(endorsed.verify(&roots, "join", &BTreeSet::new()).is_err());
    }

    #[test]
    fn decode_rejects_garbage() {
        assert!(Signed::<Hello>::decode("not a statement").is_err());
    }
}
