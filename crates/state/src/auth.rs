//! Who may sign what. D3: only the root key, without a token.

use serde::{Deserialize, Serialize};
use ssh_key::PublicKey;

use crate::Operation;

/// What a node trusts when it folds operations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Authority {
    pub root_key: PublicKey,
}

/// Whether `signer`, holding `token`, may make `operation`.
pub(crate) fn authorize(
    signer: &PublicKey,
    token: &[u8],
    _operation: &Operation,
    authority: &Authority,
) -> Result<(), String> {
    if signer.key_data() == authority.root_key.key_data() && token.is_empty() {
        Ok(())
    } else {
        Err("not signed by the root key".to_owned())
    }
}
