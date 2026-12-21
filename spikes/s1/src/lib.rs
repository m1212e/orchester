//! Spike S1: can ssh-agent sign a Biscuit root block?
//!
//! biscuit-auth 7 builds a token with any root signer that implements its
//! `Sign` trait (`BiscuitBuilder::build<RK: Sign>(&RK)`). `AgentSigner`
//! implements it with the SSH agent: biscuit-auth hands it the exact payload
//! of the authority (root) block and gets back the agent's 64-byte Ed25519
//! signature.
//!
//! Run: `cargo test -- --nocapture --test-threads 1` (needs `ssh-agent`,
//! `ssh-add` and `ssh-keygen` on the PATH).

use biscuit_auth::builder::Algorithm;
use biscuit_auth::{PublicKey, Sign, Signature, error};
use std::path::PathBuf;

/// The root key in the SSH agent, as a Biscuit root signer. The private
/// key never leaves the agent.
pub struct AgentSigner {
    pub socket: PathBuf,
    pub ssh_public_key: ssh_key::PublicKey,
}

impl AgentSigner {
    /// The Biscuit root public key: the SSH key's Ed25519 public key.
    pub fn biscuit_public_key(ssh_public_key: &ssh_key::PublicKey) -> PublicKey {
        let ssh_key::public::KeyData::Ed25519(key) = ssh_public_key.key_data() else {
            panic!("only ssh-ed25519 keys can sign Biscuit root blocks");
        };
        PublicKey::from_bytes(&key.0, Algorithm::Ed25519).unwrap()
    }
}

impl Sign for AgentSigner {
    type PublicKey = PublicKey;

    /// SSH_AGENTC_SIGN_REQUEST with flags 0, exactly as orchester's
    /// `root_key::sign` sends it.
    fn sign(&self, data: &[u8]) -> Result<Signature, error::Format> {
        let mut agent = ssh_agent_client_rs::Client::connect(&self.socket)
            .map_err(|e| error::Format::InvalidKey(e.to_string()))?;
        let signature = agent
            .sign(&self.ssh_public_key, data)
            .map_err(|e| error::Format::InvalidKey(e.to_string()))?;
        Signature::from_bytes(signature.as_bytes())
    }

    fn public(&self) -> PublicKey {
        Self::biscuit_public_key(&self.ssh_public_key)
    }

    fn algorithm(&self) -> Algorithm {
        Algorithm::Ed25519
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use biscuit_auth::Biscuit;
    use biscuit_auth::macros::*;
    use ed25519_dalek::Signer;
    use prost::Message;
    use sha2::{Digest, Sha256};
    use std::process::{Child, Command};
    use std::sync::Mutex;

    /// The bytes biscuit-auth 7.0.0 signs for the authority block, rebuilt
    /// from the token's protobuf, as in its private
    /// `crypto::generate_authority_block_signature_payload_v0/_v1`. Only
    /// used to show which bytes the signer gets.
    fn authority_payload(token: &[u8]) -> Vec<u8> {
        let proto = biscuit_auth::format::schema::Biscuit::decode(token).unwrap();
        let block = &proto.authority;
        let next_key = &block.next_key;
        match block.version.unwrap_or(0) {
            0 => {
                let mut payload = block.block.clone();
                payload.extend(next_key.algorithm.to_le_bytes());
                payload.extend(&next_key.key);
                payload
            }
            1 => {
                let mut payload = b"\0BLOCK\0\0VERSION\0".to_vec();
                payload.extend(1u32.to_le_bytes());
                payload.extend(b"\0PAYLOAD\0");
                payload.extend(&block.block);
                payload.extend(b"\0ALGORITHM\0");
                payload.extend(next_key.algorithm.to_le_bytes());
                payload.extend(b"\0NEXTKEY\0");
                payload.extend(&next_key.key);
                payload
            }
            other => panic!("unknown authority block version {other}"),
        }
    }

    /// An ssh-agent on its own socket, holding one fresh Ed25519 key.
    struct Agent {
        _dir: tempfile::TempDir,
        process: Child,
        signer: AgentSigner,
    }

    impl Agent {
        fn start() -> Agent {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("agent.sock");
            let key = dir.path().join("root");
            let process = Command::new("ssh-agent")
                .arg("-D")
                .arg("-a")
                .arg(&socket)
                .spawn()
                .unwrap();
            for _ in 0..100 {
                if socket.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let status = Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "s1-root", "-f"])
                .arg(&key)
                .status()
                .unwrap();
            assert!(status.success());
            let status = Command::new("ssh-add")
                .arg("-q")
                .arg(&key)
                .env("SSH_AUTH_SOCK", &socket)
                .status()
                .unwrap();
            assert!(status.success());
            let ssh_public_key =
                ssh_key::PublicKey::read_openssh_file(&key.with_extension("pub")).unwrap();
            Agent {
                _dir: dir,
                process,
                signer: AgentSigner {
                    socket,
                    ssh_public_key,
                },
            }
        }

        fn root(&self) -> PublicKey {
            self.signer.public()
        }
    }

    impl Drop for Agent {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    /// Wraps a signer and records what it was asked to sign.
    struct Recording<'a, S> {
        inner: &'a S,
        signed: Mutex<Vec<Vec<u8>>>,
    }

    impl<S: Sign<PublicKey = PublicKey>> Sign for Recording<'_, S> {
        type PublicKey = PublicKey;
        fn sign(&self, data: &[u8]) -> Result<Signature, error::Format> {
            self.signed.lock().unwrap().push(data.to_vec());
            self.inner.sign(data)
        }
        fn public(&self) -> PublicKey {
            self.inner.public()
        }
        fn algorithm(&self) -> Algorithm {
            self.inner.algorithm()
        }
    }

    fn builder() -> biscuit_auth::BiscuitBuilder {
        biscuit!(r#"right("deploy", "web"); check if time($t), $t < 2100-01-01T00:00:00Z;"#)
    }

    #[test]
    fn ssh_agent_returns_a_plain_ed25519_signature_over_the_exact_bytes() {
        let agent = Agent::start();
        let data = b"\0BLOCK\0\0VERSION\0 any bytes at all \xff\x00";

        let mut client = ssh_agent_client_rs::Client::connect(&agent.signer.socket).unwrap();
        let signature = client.sign(&agent.signer.ssh_public_key, data).unwrap();

        assert_eq!(signature.algorithm(), ssh_key::Algorithm::Ed25519);
        assert_eq!(signature.as_bytes().len(), 64);
        let ssh_key::public::KeyData::Ed25519(key) = agent.signer.ssh_public_key.key_data() else {
            unreachable!()
        };
        let verifying = ed25519_dalek::VerifyingKey::from_bytes(&key.0).unwrap();
        let raw = ed25519_dalek::Signature::from_slice(signature.as_bytes()).unwrap();
        verifying.verify_strict(data, &raw).unwrap();
        println!(
            "Q2: the agent's signature is 64 bytes and verifies over the raw data (verify_strict)"
        );
    }

    #[test]
    fn a_token_signed_through_the_agent_verifies_with_the_ssh_public_key() {
        let agent = Agent::start();
        let recording = Recording {
            inner: &agent.signer,
            signed: Mutex::new(Vec::new()),
        };

        let token = builder().build(&recording).unwrap().to_vec().unwrap();

        // The agent signed exactly one thing: the authority payload.
        let signed = recording.signed.into_inner().unwrap();
        assert_eq!(signed, [authority_payload(&token)]);
        println!(
            "Q2: the signer got exactly the authority payload ({} bytes, v0 format)",
            signed[0].len()
        );

        let biscuit = Biscuit::from(&token, agent.root()).unwrap();
        println!(
            "Q3: token of {} bytes verifies with the root key from the SSH public key",
            token.len()
        );
        println!(
            "Q3: authority block: {}",
            biscuit.print_block_source(0).unwrap().replace('\n', " ")
        );

        // The token behaves like any other: it authorizes, and a holder can
        // attenuate it with the proof key biscuit-auth generated.
        let mut authorizer =
            authorizer!(r#"time(2030-01-01T00:00:00Z); allow if right("deploy", "web");"#)
                .build(&biscuit)
                .unwrap();
        authorizer.authorize().unwrap();
        let attenuated = biscuit
            .append(block!(r#"check if time($t), $t < 2031-01-01T00:00:00Z;"#))
            .unwrap();
        let attenuated = Biscuit::from(attenuated.to_vec().unwrap(), agent.root()).unwrap();
        assert_eq!(attenuated.block_count(), 2);
        println!("Q3: it authorizes, and an attenuated copy (2 blocks) verifies too");

        // Another root key does not verify it.
        let other = biscuit_auth::PrivateKey::new().public();
        assert!(Biscuit::from(&token, other).is_err());
    }

    /// Blocks using Datalog 3.3 features (here `reject if`) are signed with
    /// the v1 payload format.
    #[test]
    fn a_datalog_3_3_token_uses_the_v1_payload_and_verifies() {
        let agent = Agent::start();
        let recording = Recording {
            inner: &agent.signer,
            signed: Mutex::new(Vec::new()),
        };

        let token = biscuit!(r#"right("deploy", "web"); reject if revoked(true);"#)
            .build(&recording)
            .unwrap()
            .to_vec()
            .unwrap();

        let signed = recording.signed.into_inner().unwrap();
        assert!(signed[0].starts_with(b"\0BLOCK\0"));
        assert_eq!(signed, [authority_payload(&token)]);
        Biscuit::from(&token, agent.root()).unwrap();
        println!(
            "Q2/Q3: a Datalog 3.3 authority block (v1 payload) signed by the agent verifies too"
        );
    }

    #[test]
    fn a_tampered_token_is_refused() {
        let agent = Agent::start();
        let token = builder().build(&agent.signer).unwrap().to_vec().unwrap();
        let mut proto = biscuit_auth::format::schema::Biscuit::decode(&token[..]).unwrap();
        let last = proto.authority.block.len() - 1;
        proto.authority.block[last] ^= 1;

        assert!(Biscuit::from(proto.encode_to_vec(), agent.root()).is_err());
        println!("Q3: changing one byte of the authority block makes verification fail");
    }

    /// A FIDO authenticator's key, as a root signer.
    struct FidoStyle(ed25519_dalek::SigningKey);

    impl Sign for FidoStyle {
        type PublicKey = PublicKey;
        /// What an sk-ssh-ed25519 key signs:
        /// sha256(application) || flags || counter || sha256(data). Its
        /// signature has 5 more bytes (flags, counter) after these 64.
        fn sign(&self, data: &[u8]) -> Result<Signature, error::Format> {
            let mut signed = Sha256::digest("ssh:").to_vec();
            signed.extend([0x01, 0, 0, 0, 1]);
            signed.extend(Sha256::digest(data));
            Signature::from_bytes(&self.0.sign(&signed).to_bytes())
        }
        fn public(&self) -> PublicKey {
            PublicKey::from_bytes(&self.0.verifying_key().to_bytes(), Algorithm::Ed25519).unwrap()
        }
        fn algorithm(&self) -> Algorithm {
            Algorithm::Ed25519
        }
    }

    /// Q4: no authenticator is available here, so its signature is built
    /// as the authenticator would (like orchester's
    /// `signed::tests::verify_accepts_an_sk_ed25519_signature`).
    #[test]
    fn a_fido_style_signature_does_not_verify() {
        let fido = FidoStyle(ed25519_dalek::SigningKey::from_bytes(&[9; 32]));
        let token = builder().build(&fido).unwrap().to_vec().unwrap();
        assert!(Biscuit::from(&token, fido.public()).is_err());

        // The same key signing the payload itself works: the difference is
        // only what the FIDO device signs.
        let plain = biscuit_auth::PrivateKey::from_bytes(&[9; 32], Algorithm::Ed25519).unwrap();
        assert_eq!(plain.public(), fido.public());
        let token = builder().build(&plain).unwrap().to_vec().unwrap();
        assert!(Biscuit::from(&token, fido.public()).is_ok());
        println!("Q4: a FIDO-style signature over the payload does not verify; a plain one does");
    }
}
