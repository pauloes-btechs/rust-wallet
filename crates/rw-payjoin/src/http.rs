//! reqwest transport to the OHTTP relay.

use crate::protocol::Transport;
use std::time::Duration;

/// HTTPS (rustls, webpki roots) client for the relay. The directory may hold
/// a poll open for up to ~30 s, so requests get 45 s.
#[derive(Clone)]
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(45))
            .connect_timeout(Duration::from_secs(10))
            // No cookies, no redirects to other hosts: talk to the relay only.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("rust-wallet")
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Self { client })
    }
}

impl Transport for ReqwestTransport {
    async fn post(&self, url: String, content_type: &'static str, body: Vec<u8>) -> Result<Vec<u8>, String> {
        let resp = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .send()
            .await
            .map_err(|e| format!("relay unreachable: {e}"))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| format!("relay response: {e}"))?;
        if !status.is_success() {
            return Err(format!("relay answered HTTP {status}"));
        }
        Ok(bytes.to_vec())
    }
}
