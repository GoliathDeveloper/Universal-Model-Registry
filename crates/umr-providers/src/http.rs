//! Real [`ProbeConnector`] backed by a blocking reqwest client.

use std::time::Duration;

use crate::health::{ProbeConnector, ProbeError, ProbeResponse};

/// Default probe timeout for live connections.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// Connects to provider endpoints using a blocking reqwest client.
///
/// The client is built once and reused; timeouts map to [`ProbeError::Timeout`],
/// everything else that fails to establish becomes [`ProbeError::Connection`].
pub struct ReqwestConnector {
    client: reqwest::blocking::Client,
}

impl ReqwestConnector {
    /// Build a connector with an explicit timeout.
    pub fn new(timeout: Duration) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .expect("failed to build reqwest client");
        ReqwestConnector { client }
    }
}

impl Default for ReqwestConnector {
    fn default() -> Self {
        Self::new(DEFAULT_TIMEOUT)
    }
}

impl ProbeConnector for ReqwestConnector {
    fn probe(&self, url: &str) -> Result<Option<ProbeResponse>, ProbeError> {
        match self.client.get(url).send() {
            Ok(response) => Ok(Some(ProbeResponse {
                status_code: response.status().as_u16(),
                elapsed_ms: 0, // wall-clock timing is best-effort here; status is the key signal
            })),
            Err(error) => {
                if error.is_timeout() {
                    Err(ProbeError::Timeout)
                } else {
                    Err(ProbeError::Connection)
                }
            }
        }
    }
}
