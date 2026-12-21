//! The cluster secrets key's wrapping (D10, §12): an age X25519 identity per
//! generation, wrapped to node ids with age's `ssh-ed25519` recipients.
//! Shared by the daemon, which unwraps and wraps for other members, and the
//! CLI, which makes the first generation.

// X25519 as §12 and Q17 decided; age 0.13 marks the classic and SSH
// recipients deprecated in favour of its post-quantum ones (Q62).
#![allow(deprecated)]

use age::secrecy::ExposeSecret;
use anyhow::Context;
use ssh_key::LineEnding;
use ssh_key::private::{Ed25519Keypair, KeypairData};
use ssh_key::public::Ed25519PublicKey;
use std::io::BufReader;

pub use age::x25519::Identity as SecretsIdentity;

/// The `ssh-ed25519` age recipient of a node id.
pub fn node_recipient(node_id: &[u8; 32]) -> anyhow::Result<age::ssh::Recipient> {
    let key = ssh_key::PublicKey::from(Ed25519PublicKey(*node_id));
    let text = key.to_openssh().context("cannot encode the node id")?;
    text.parse()
        .map_err(|e| anyhow::anyhow!("the node id is no age recipient: {e:?}"))
}

/// The age identity of a node: its node key (the Ed25519 secret key bytes)
/// as an OpenSSH private key.
pub fn node_identity(secret: &[u8; 32]) -> anyhow::Result<age::ssh::Identity> {
    let keypair = Ed25519Keypair::from_seed(secret);
    let key = ssh_key::PrivateKey::new(KeypairData::Ed25519(keypair), "")
        .context("cannot build the node's SSH key")?;
    let pem = key
        .to_openssh(LineEnding::LF)
        .context("cannot encode the node's SSH key")?;
    age::ssh::Identity::from_buffer(BufReader::new(pem.as_bytes()), None)
        .context("the node key is no age identity")
}

/// A new secrets key identity.
pub fn generate() -> SecretsIdentity {
    SecretsIdentity::generate()
}

/// The `age1…` recipient of a secrets key identity.
pub fn recipient_of(identity: &SecretsIdentity) -> String {
    identity.to_public().to_string()
}

/// `identity` encrypted to the node `node_id`.
pub fn wrap(identity: &SecretsIdentity, node_id: &[u8; 32]) -> anyhow::Result<Vec<u8>> {
    let recipient = node_recipient(node_id)?;
    age::encrypt(&recipient, identity.to_string().expose_secret().as_bytes())
        .context("cannot wrap the secrets key")
}

/// The identity in `ciphertext` if `node` can decrypt it and it belongs to
/// `recipient`; `None` otherwise (a wrap for another node, a broken one, or
/// one of another key).
pub fn unwrap(
    node: &age::ssh::Identity,
    ciphertext: &[u8],
    recipient: &str,
) -> Option<SecretsIdentity> {
    let plain = zeroize::Zeroizing::new(age::decrypt(node, ciphertext).ok()?);
    let text = std::str::from_utf8(&plain).ok()?;
    let identity: SecretsIdentity = text.trim().parse().ok()?;
    (recipient_of(&identity) == recipient).then_some(identity)
}

/// `value` encrypted to the `age1…` `recipient`.
pub fn encrypt(recipient: &str, value: &[u8]) -> anyhow::Result<Vec<u8>> {
    let recipient: age::x25519::Recipient = recipient
        .parse()
        .map_err(|e| anyhow::anyhow!("{recipient} is no age recipient: {e}"))?;
    age::encrypt(&recipient, value).context("cannot encrypt the value")
}

/// The value in `ciphertext`, decrypted with a secrets key identity.
pub fn decrypt(
    identity: &SecretsIdentity,
    ciphertext: &[u8],
) -> anyhow::Result<zeroize::Zeroizing<Vec<u8>>> {
    age::decrypt(identity, ciphertext)
        .map(zeroize::Zeroizing::new)
        .map_err(|_| anyhow::anyhow!("the secret does not decrypt with its generation's key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrap_unwraps_only_for_its_node_and_recipient() {
        let node = [3u8; 32];
        let node_id = *ed25519_public(&node);
        let identity = generate();
        let wrapped = wrap(&identity, &node_id).unwrap();
        let own = node_identity(&node).unwrap();

        let unwrapped = unwrap(&own, &wrapped, &recipient_of(&identity)).unwrap();
        assert_eq!(recipient_of(&unwrapped), recipient_of(&identity));
        assert!(unwrap(&own, &wrapped, &recipient_of(&generate())).is_none());
        let other = node_identity(&[4u8; 32]).unwrap();
        assert!(unwrap(&other, &wrapped, &recipient_of(&identity)).is_none());

        let ciphertext = encrypt(&recipient_of(&identity), b"hunter2").unwrap();
        assert_eq!(&*decrypt(&unwrapped, &ciphertext).unwrap(), b"hunter2");
    }

    fn ed25519_public(secret: &[u8; 32]) -> Box<[u8; 32]> {
        let keypair = Ed25519Keypair::from_seed(secret);
        Box::new(keypair.public.0)
    }
}
