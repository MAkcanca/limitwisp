//! Minimal blocking HTTP over the OS's own TLS stack (SChannel / Security.framework / OpenSSL) and trust
//! store, so no crypto library is bundled. Only called from the background fetch thread.

use crate::providers::FetchError;
use std::sync::OnceLock;
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

pub struct Response {
    pub status: u16,
    pub body: String,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn auth_failed(&self) -> bool {
        matches!(self.status, 401 | 403)
    }

    pub fn json(&self) -> Result<serde_json::Value, FetchError> {
        if !self.ok() {
            return Err(FetchError::new(format!("HTTP {}", self.status)));
        }
        serde_json::from_str(&self.body).map_err(|_| FetchError::new("bad response"))
    }
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .http_status_as_error(false)
            .user_agent("LimitWisp")
            .tls_config(
                TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build(),
            )
            .build()
            .new_agent()
    })
}

pub fn get(url: &str, headers: &[(&str, &str)]) -> Result<Response, FetchError> {
    let mut request = agent().get(url);
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    finish(request.call())
}

pub fn post_json(url: &str, headers: &[(&str, &str)], body: &serde_json::Value) -> Result<Response, FetchError> {
    let mut request = agent().post(url).content_type("application/json");
    for (k, v) in headers {
        request = request.header(*k, *v);
    }
    finish(request.send(body.to_string()))
}

pub fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Response, FetchError> {
    finish(agent().post(url).send_form(fields.iter().copied()))
}

/// Maps transport failures to "offline" and 429s to a rate-limit error carrying `Retry-After`.
fn finish(result: Result<ureq::http::Response<ureq::Body>, ureq::Error>) -> Result<Response, FetchError> {
    let mut response = result.map_err(|_| FetchError::new("offline"))?;
    let status = response.status().as_u16();
    if status == 429 {
        let retry = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(600);
        return Err(FetchError { message: "rate limited".into(), retry_after: Some(Duration::from_secs(retry)) });
    }
    let body = response.body_mut().with_config().limit(1 << 20).read_to_string().unwrap_or_default();
    Ok(Response { status, body })
}
