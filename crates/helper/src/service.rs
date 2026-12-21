//! What `orchester helper` answers.

use crate::protocol::{HelperRequest, HelperResponse};
use crate::server::Handler;

/// The helper's requests, as the root service runs them.
#[derive(Clone, Default)]
pub struct Service;

impl Handler for Service {
    async fn handle(&self, request: HelperRequest) -> HelperResponse {
        match request {
            HelperRequest::Version => HelperResponse::Version {
                version: crate::VERSION.into(),
            },
        }
    }
}
