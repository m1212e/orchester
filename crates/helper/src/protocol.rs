//! What the daemon asks the helper, and what it answers. Both enums only
//! grow at the end (a wire format).
//!
//! A connection carries one request, postcard-encoded, ended by the client
//! closing its sending side, like the control socket. Each response is
//! framed as a 4-byte big-endian length and the postcard bytes, so a
//! request can be answered with several responses (`Logs`, D7.3).

use serde::{Deserialize, Serialize};

/// The largest request or response, in bytes.
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperRequest {
    Version,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HelperResponse {
    Version { version: String },
    Error { message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every variant; the request list grows with the enum.
    #[allow(clippy::single_element_loop)]
    #[test]
    fn requests_survive_a_postcard_round_trip() {
        for request in [HelperRequest::Version] {
            let bytes = postcard::to_allocvec(&request).unwrap();
            assert_eq!(
                postcard::from_bytes::<HelperRequest>(&bytes).unwrap(),
                request
            );
        }
        for response in [
            HelperResponse::Version {
                version: "1.2.3".into(),
            },
            HelperResponse::Error {
                message: "no".into(),
            },
        ] {
            let bytes = postcard::to_allocvec(&response).unwrap();
            assert_eq!(
                postcard::from_bytes::<HelperResponse>(&bytes).unwrap(),
                response
            );
        }
    }
}
