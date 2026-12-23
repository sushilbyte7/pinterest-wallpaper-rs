//! HTTP behind a trait (plan Step 2): tests use a fake that enforces
//! the same caps/status contract; production uses reqwest + rustls.
//! Every request carries the browser-like User-Agent and a hard size
//! cap - an oversized body is an error, never silently truncated
//! into the queue/manifest parser (Python download guards parity).

use std::time::Duration;

/// Browser-like UA (some image CDNs 403 default library agents).
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

pub const MAX_MANIFEST_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_DOWNLOAD_BYTES: usize = 25 * 1024 * 1024;
/// Downloads smaller than this are treated as error pages, not images.
pub const MIN_IMAGE_BYTES: usize = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("HTTP request failed: {0}")]
    Transport(String),
    #[error("response body exceeds {max} byte cap")]
    TooLarge { max: usize },
}

/// Synchronous HTTP client. `max_bytes` is a hard cap: implementations
/// must return `TooLarge` instead of a truncated body when the
/// response is bigger (reading at most `max_bytes + 1` is enough to
/// decide). Callers treat any error as "offline / skip", never panic.
pub trait HttpClient {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError>;

    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError>;
}

/// HTTPS anywhere; plain HTTP only for a local test server. Used for
/// both feed_url and feedback_url (Python `_feed_url_allowed`).
pub fn url_allowed(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    match parsed.scheme() {
        "https" => parsed.host_str().is_some(),
        "http" => matches!(
            parsed.host_str(),
            Some("localhost") | Some("127.0.0.1") | Some("::1") | Some("[::1]")
        ),
        _ => false,
    }
}

/// Production client: reqwest blocking + rustls (no OpenSSL, no
/// system cert-store surprises beyond rustls-native roots via reqwest).
#[derive(Debug, Clone, Default)]
pub struct ReqwestClient;

impl ReqwestClient {
    fn build(timeout: Duration) -> Result<reqwest::blocking::Client, HttpError> {
        reqwest::blocking::Client::builder()
            .timeout(timeout)
            .user_agent(USER_AGENT)
            .build()
            .map_err(|e| HttpError::Transport(e.to_string()))
    }

    fn read_capped(
        mut response: reqwest::blocking::Response,
        max_bytes: usize,
    ) -> Result<HttpResponse, HttpError> {
        use std::io::Read;
        let status = response.status().as_u16();
        if let Some(len) = response.content_length() {
            if len > max_bytes as u64 {
                return Err(HttpError::TooLarge { max: max_bytes });
            }
        }
        let mut body = Vec::new();
        // Read at most cap+1 so an endless/lying body cannot OOM us.
        let read = response
            .by_ref()
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut body)
            .map_err(|e| HttpError::Transport(e.to_string()))?;
        if read > max_bytes {
            return Err(HttpError::TooLarge { max: max_bytes });
        }
        Ok(HttpResponse { status, body })
    }
}

impl HttpClient for ReqwestClient {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        max_bytes: usize,
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        let client = Self::build(timeout)?;
        let mut request = client.get(url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request
            .send()
            .map_err(|e| HttpError::Transport(e.to_string()))?;
        Self::read_capped(response, max_bytes)
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpResponse, HttpError> {
        let client = Self::build(timeout)?;
        let mut request = client
            .post(url)
            .header("Content-Type", "application/json")
            .body(body.to_vec());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request
            .send()
            .map_err(|e| HttpError::Transport(e.to_string()))?;
        // Feedback responses are tiny; cap the read the same way.
        Self::read_capped(response, 64 * 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_allowed_https_and_localhost_only() {
        assert!(url_allowed("https://example.invalid/manifest.json"));
        assert!(url_allowed("http://localhost:8765/manifest.json"));
        assert!(url_allowed("http://127.0.0.1:8765/x"));
        assert!(url_allowed("http://[::1]:8765/x"));
        assert!(!url_allowed("http://example.invalid/manifest.json"));
        assert!(!url_allowed("ftp://example.invalid/x"));
        assert!(!url_allowed("https://"));
        assert!(!url_allowed("not a url"));
        assert!(!url_allowed(""));
        assert!(!url_allowed("FEED_URL_TO_BE_SET"));
    }
}
