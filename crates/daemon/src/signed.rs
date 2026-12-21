//! Statements signed by the cluster's root key with `sshsig`. Any node can
//! check one on its own, no matter which node passed it on, so the cluster
//! trusts the root key and not its members.

use anyhow::Context;
use data_encoding::BASE64URL_NOPAD;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use ssh_key::{HashAlg, PublicKey, SshSig};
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

    #[test]
    fn decode_rejects_garbage() {
        assert!(Signed::<Hello>::decode("not a statement").is_err());
    }
}
