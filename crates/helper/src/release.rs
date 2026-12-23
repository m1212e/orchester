//! The releases of orchester-os (D19.5): a manifest signed with the release
//! key names every file of a release by its hash. The CLI, the daemon and
//! the helper each check it themselves.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use ssh_key::{PublicKey, SshSig};
use std::io::Read;

/// The sshsig namespace of a release's signature.
pub const NAMESPACE: &str = "orchester-os-release";

/// The file name of the signed manifest in a release.
pub const MANIFEST_NAME: &str = "os-manifest";

/// One file of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsFile {
    pub name: String,
    /// BLAKE3 of the content.
    pub hash: [u8; 32],
    pub size: u64,
}

impl OsFile {
    /// Describes `content`, read to its end.
    pub fn describe(name: &str, content: impl Read) -> anyhow::Result<Self> {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(content)?;
        Ok(Self {
            name: name.to_owned(),
            hash: *hasher.finalize().as_bytes(),
            size: hasher.count(),
        })
    }

    /// Fails unless `content`, read to its end, is this file's.
    pub fn check(&self, content: impl Read) -> anyhow::Result<()> {
        // One byte more than expected is enough to tell.
        let found = Self::describe(&self.name, content.take(self.size.saturating_add(1)))?;
        anyhow::ensure!(
            found == *self,
            "{} is not the file the release manifest names",
            self.name
        );
        Ok(())
    }
}

/// What a release of orchester-os consists of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsManifest {
    pub version: String,
    /// The Rust target triple the release is for.
    pub target: String,
    /// Seconds since the Unix epoch.
    pub released_at: u64,
    /// Whether it closes a serious hole and must not wait.
    pub security: bool,
    /// The disk image a new node starts from.
    pub image: OsFile,
    pub store: OsFile,
    pub verity: OsFile,
    pub uki: OsFile,
    /// The dm-verity root hash of `store`.
    pub roothash: [u8; 32],
}

/// A manifest with the signature of the release key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedManifest {
    /// Postcard of [`OsManifest`].
    manifest: Vec<u8>,
    /// The PEM-encoded sshsig over `manifest`.
    signature: String,
}

impl SignedManifest {
    /// Signs `manifest` with a release key at hand.
    pub fn sign(manifest: &OsManifest, key: &ssh_key::PrivateKey) -> anyhow::Result<Self> {
        let manifest = postcard::to_stdvec(manifest)?;
        let signature = key
            .sign(NAMESPACE, ssh_key::HashAlg::Sha512, &manifest)?
            .to_pem(ssh_key::LineEnding::LF)?;
        Ok(Self {
            manifest,
            signature,
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> anyhow::Result<Self> {
        postcard::from_bytes(bytes).context("This is not a release manifest")
    }

    pub fn to_bytes(&self) -> anyhow::Result<Vec<u8>> {
        Ok(postcard::to_stdvec(self)?)
    }

    /// The manifest, if `key` signed it. It is only read after the
    /// signature checked out.
    pub fn verify(&self, key: &PublicKey) -> anyhow::Result<OsManifest> {
        let signature =
            SshSig::from_pem(&self.signature).context("The release's signature is not valid")?;
        key.verify(NAMESPACE, &self.manifest, &signature)
            .map_err(|_| anyhow::anyhow!("The release is not signed by the release key"))?;
        postcard::from_bytes(&self.manifest).context("The release manifest is not valid")
    }
}

/// The key that signs releases, built into this binary. Tests build with
/// one of their own in `ORCHESTER_RELEASE_KEY`.
pub fn release_key() -> PublicKey {
    let text = option_env!("ORCHESTER_RELEASE_KEY").unwrap_or(include_str!("release.pub"));
    PublicKey::from_openssh(text.trim()).expect("the release key is a public key")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssh_key::PrivateKey;
    use ssh_key::private::{Ed25519Keypair, KeypairData};

    fn key(seed: u8) -> PrivateKey {
        PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[seed; 32])),
            "",
        )
        .unwrap()
    }

    fn manifest() -> OsManifest {
        let file = |name: &str| OsFile::describe(name, name.as_bytes()).unwrap();
        OsManifest {
            version: "0.1.0".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            released_at: 1,
            security: false,
            image: file("image"),
            store: file("store"),
            verity: file("verity"),
            uki: file("uki"),
            roothash: [7; 32],
        }
    }

    #[test]
    fn refuses_a_manifest_signed_by_another_key() {
        let signed = SignedManifest::sign(&manifest(), &key(1)).unwrap();
        let signed = SignedManifest::from_bytes(&signed.to_bytes().unwrap()).unwrap();

        assert_eq!(signed.verify(key(1).public_key()).unwrap(), manifest());
        let error = signed.verify(key(2).public_key()).unwrap_err();
        assert_eq!(
            error.to_string(),
            "The release is not signed by the release key"
        );
    }

    #[test]
    fn refuses_a_manifest_changed_after_signing() {
        let mut signed = SignedManifest::sign(&manifest(), &key(1)).unwrap();
        let last = signed.manifest.len() - 1;
        signed.manifest[last] ^= 1;
        assert!(signed.verify(key(1).public_key()).is_err());
    }

    #[test]
    fn a_file_is_checked_by_hash_and_size() {
        let file = OsFile::describe("store", &b"content"[..]).unwrap();
        file.check(&b"content"[..]).unwrap();
        assert!(file.check(&b"c0ntent"[..]).is_err());
        assert!(file.check(&b"content and more"[..]).is_err());
        assert!(file.check(&b"cont"[..]).is_err());
    }

    #[test]
    fn the_release_key_is_readable() {
        release_key();
    }
}
