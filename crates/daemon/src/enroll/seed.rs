//! What an image holds for one machine, and how the machine joins with it
//! (D19.5).

use anyhow::Context;
use iroh::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use super::{EnrolClaims, EnrolRequest, EnrolResponse, request_enrol};
use crate::cluster_id::ClusterId;
use crate::join::{self, AnyJoinToken, unix_now};
use crate::node_identity;
use crate::peer::Peer;
use crate::signed::Statement;
use db::Db;
use orchester_config::AppConfig;

/// How long a machine waits before it asks its peers again.
const ASK_AGAIN: Duration = Duration::from_secs(5);
/// The same after a peer refused the claims: asking more often would not
/// change its mind.
const ASK_AGAIN_REFUSED: Duration = Duration::from_secs(60);

/// The file `seed.toml` that `orchester image write` puts on an image.
/// It holds the secret enrolment key; that alone lets nobody in.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Seed {
    /// The cluster id in hex.
    pub cluster_id: String,
    /// The cluster's root public key (OpenSSH format).
    pub root_key: String,
    /// The host name of the machine.
    pub name: String,
    /// Members to ask, tried in turn.
    pub peers: Vec<Peer>,
    /// The secret half of [`EnrolClaims::enrol_key`], in hex.
    pub enrol_secret: String,
    /// The signed [`EnrolClaims`], as [`encode_statement`] writes them.
    pub statement: String,
    /// The stable id of the disk to install to, overwriting it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk: Option<String>,
    /// Refuse a machine without a TPM.
    #[serde(default)]
    pub require_tpm: bool,
    /// Refuse a machine that did not start with Secure Boot.
    #[serde(default)]
    pub require_secure_boot: bool,
    /// The machine's address, instead of asking with DHCP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<StaticNetwork>,
}

/// A fixed address for the machine's wired interfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticNetwork {
    /// The address with the length of its prefix, e.g. `192.0.2.10/24`.
    pub address: ipnet::IpNet,
    pub gateway: IpAddr,
    #[serde(default)]
    pub dns: Vec<IpAddr>,
}

/// Not derived: the enrolment key must not end up in a log.
impl std::fmt::Debug for Seed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Seed")
            .field("cluster_id", &self.cluster_id)
            .field("name", &self.name)
            .field("peers", &self.peers)
            .finish_non_exhaustive()
    }
}

/// Signed claims as one line of text.
pub fn encode_statement(statement: &Statement<EnrolClaims>) -> anyhow::Result<String> {
    Ok(data_encoding::BASE64URL_NOPAD.encode(&postcard::to_stdvec(statement)?))
}

impl Seed {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        // Without toml's own message: it quotes the line, maybe the key.
        toml::from_str(&text).map_err(|_| anyhow::anyhow!("{} is not a seed", path.display()))
    }

    pub fn render(&self) -> anyhow::Result<String> {
        Ok(toml::to_string(self)?)
    }

    pub fn encode_secret(secret: &SecretKey) -> String {
        data_encoding::HEXLOWER.encode(&secret.to_bytes())
    }

    fn cluster(&self) -> anyhow::Result<ClusterId> {
        self.cluster_id.parse()
    }

    fn statement(&self) -> anyhow::Result<Statement<EnrolClaims>> {
        let bytes = data_encoding::BASE64URL_NOPAD
            .decode(self.statement.as_bytes())
            .context("The seed's claims are not valid")?;
        postcard::from_bytes(&bytes).context("The seed's claims are not valid")
    }

    fn request(&self, node_id: PublicKey) -> anyhow::Result<EnrolRequest> {
        let secret = data_encoding::HEXLOWER
            .decode(self.enrol_secret.as_bytes())
            .ok()
            .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
            .context("The seed's enrolment key is not valid")?;
        EnrolRequest::new(
            &self.statement()?,
            &SecretKey::from_bytes(&secret),
            self.cluster()?,
            node_id,
        )
    }

    /// The join token a member answered with, if it is for the cluster this
    /// image was written for: the image trusts its seed, not who answers.
    pub(super) fn accept_token(&self, token: &str) -> anyhow::Result<AnyJoinToken> {
        let token = AnyJoinToken::decode(token)?;
        let (root_key, cluster_id) = token.root_and_cluster()?;
        let expected = ssh_key::PublicKey::from_openssh(&self.root_key)
            .context("The seed's root key is not valid")?;
        anyhow::ensure!(
            root_key.key_data() == expected.key_data(),
            "The join token is of another root key than this image's"
        );
        anyhow::ensure!(
            cluster_id == self.cluster()?,
            "The join token is for another cluster than this image's"
        );
        Ok(token)
    }
}

/// Joins the cluster of the seed at `path`: asks its peers until an admin
/// approved this machine, joins with the token, and deletes the seed. Fails
/// once the seed's claims expired.
pub async fn enroll(db: &Db, config: &AppConfig, path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let seed = Seed::load(path)?;
    if ClusterId::load(db)?.is_some() {
        // Joined before, but stopped before the seed was gone.
        return delete(path);
    }
    let node_key = node_identity::load_or_create(db)?;
    let request = seed.request(node_key.public())?;
    let expires_at = seed.statement()?.unverified_claims()?.expires_at;
    tracing::info!(node_id = %node_key.public(), name = %seed.name, "waiting for approval");

    loop {
        anyhow::ensure!(
            unix_now() <= expires_at,
            "Nobody approved this machine in time; write a new image"
        );
        let (answer, wait) = ask_peers(config, &node_key, &seed, &request).await?;
        if let Some((token, peer)) = answer {
            match join::join_cluster(db, config, &token, &[peer]).await {
                Ok(()) => {
                    tracing::info!("joined the cluster");
                    return delete(path);
                }
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "could not join"),
            }
        }
        tokio::time::sleep(wait).await;
    }
}

/// Asks each peer once. Returns the token of the first that has one, with
/// that peer, and how long to wait before asking again.
async fn ask_peers(
    config: &AppConfig,
    node_key: &SecretKey,
    seed: &Seed,
    request: &EnrolRequest,
) -> anyhow::Result<(Option<(AnyJoinToken, iroh::EndpointAddr)>, Duration)> {
    let endpoint = crate::endpoint_builder(config)
        .secret_key(node_key.clone())
        .bind()
        .await?;
    let mut approved = None;
    let mut wait = ASK_AGAIN;
    for peer in &seed.peers {
        let asked = async {
            let addr = peer.endpoint_addr().await?;
            anyhow::Ok((request_enrol(&endpoint, addr.clone(), request).await?, addr))
        };
        match asked.await {
            Ok((EnrolResponse::Waiting, _)) => {
                // This member keeps the request; the others hear of it.
                wait = ASK_AGAIN;
                break;
            }
            Ok((EnrolResponse::Approved { token }, addr)) => match seed.accept_token(&token) {
                Ok(token) => {
                    approved = Some((token, addr));
                    break;
                }
                Err(e) => tracing::warn!(%peer, error = %e, "ignoring a join token"),
            },
            Ok((EnrolResponse::Rejected { reason }, _)) => {
                tracing::warn!(%peer, reason = %reason.escape_debug(), "refused");
                wait = ASK_AGAIN_REFUSED;
            }
            Err(e) => tracing::warn!(%peer, error = %format!("{e:#}"), "could not ask"),
        }
    }
    endpoint.close().await;
    Ok((approved, wait))
}

fn delete(path: &Path) -> anyhow::Result<()> {
    std::fs::remove_file(path).with_context(|| format!("Failed to delete {}", path.display()))
}
