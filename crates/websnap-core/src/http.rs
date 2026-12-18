//! Static HTTP retrieval of published bundles with range requests.
//!
//! Any server that honours `Range` (object storage, CDNs, nginx, ...) can
//! serve a `.snap` file. A client reads the trailer and index, then fetches
//! only the byte ranges of objects it lacks. No WebSnap server is required.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

use crate::bundle::RangeSource;
use crate::{Error, Result};

#[derive(Clone, Default)]
pub struct HttpOptions {
    /// Permit plain `http://` URLs (local development only).
    pub allow_insecure: bool,
    /// Value of the `Authorization` header. Never logged.
    pub authorization: Option<String>,
}

impl std::fmt::Debug for HttpOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpOptions")
            .field("allow_insecure", &self.allow_insecure)
            .field("authorization", &self.authorization.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl HttpOptions {
    /// Reads `WEBSNAP_HTTP_AUTHORIZATION` for credentials.
    pub fn from_env(allow_insecure: bool) -> HttpOptions {
        HttpOptions { allow_insecure, authorization: std::env::var("WEBSNAP_HTTP_AUTHORIZATION").ok() }
    }
}

/// The HTTP client shared by every remote: rustls with the platform's
/// certificate store, https only (also across redirects) unless plain http
/// was opted into, and a timeout on every phase of a request.
pub(crate) fn agent(opts: &HttpOptions) -> ureq::Agent {
    // ring keeps the dependency tree small and builds without a C++
    // toolchain on every supported platform.
    #[allow(deprecated)]
    let crypto = Arc::new(rustls::crypto::ring::default_provider());
    ureq::Agent::config_builder()
        .tls_config(
            TlsConfig::builder()
                .provider(TlsProvider::Rustls)
                .root_certs(RootCerts::PlatformVerifier)
                .unversioned_rustls_crypto_provider(crypto)
                .build(),
        )
        .proxy(ureq::Proxy::try_from_env())
        .http_status_as_error(false)
        // Redirects must stay on https unless plain http was opted into.
        .https_only(!opts.allow_insecure)
        .max_redirects(5)
        .timeout_resolve(Some(Duration::from_secs(20)))
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_send_request(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_recv_body(Some(Duration::from_secs(120)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .build()
        .new_agent()
}

/// Maps a failed request to an error class. Only failures that a retry can
/// fix are transport errors; TLS and policy failures are permanent.
pub(crate) fn call_error(display: &str, e: ureq::Error) -> Error {
    let msg = format!("{display}: {}", redact(&e.to_string()));
    let tls = |io: &std::io::Error| io.get_ref().is_some_and(|inner| inner.is::<rustls::Error>());
    match &e {
        ureq::Error::RequireHttpsOnly(_) | ureq::Error::TlsRequired => Error::InvalidArgument(format!(
            "{msg} (a redirect left https; plain http needs an explicit insecure opt-in)"
        )),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) => Error::Authentication(format!("{msg} (TLS)")),
        ureq::Error::Io(io) if tls(io) => Error::Authentication(format!("{msg} (TLS)")),
        ureq::Error::BadUri(_) | ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => Error::Protocol(msg),
        _ => Error::Transport(msg),
    }
}

pub struct HttpSource {
    agent: ureq::Agent,
    url: String,
    display: String,
    auth: Option<String>,
    size: OnceLock<u64>,
}

/// URL without credentials or query string, safe to print.
pub(crate) fn redact(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    match no_query.split_once("://") {
        Some((scheme, rest)) => {
            let rest = rest.split_once('@').filter(|(a, _)| !a.contains('/')).map_or(rest, |(_, r)| r);
            format!("{scheme}://{rest}")
        }
        None => no_query.to_string(),
    }
}

impl HttpSource {
    pub fn new(url: &str, opts: &HttpOptions) -> Result<HttpSource> {
        let display = redact(url);
        if !url.starts_with("https://") && !(opts.allow_insecure && url.starts_with("http://")) {
            return Err(Error::InvalidArgument(format!(
                "{display}: remote retrieval requires https:// (plain http needs an explicit insecure opt-in)"
            )));
        }
        let agent = agent(opts);
        Ok(HttpSource { agent, url: url.to_string(), display, auth: opts.authorization.clone(), size: OnceLock::new() })
    }

    fn call_error(&self, e: ureq::Error) -> Error {
        call_error(&self.display, e)
    }

    fn get_range(&self, start: u64, end_inclusive: u64) -> Result<(u16, Option<String>, Vec<u8>)> {
        let mut req = self.agent.get(&self.url).header("Range", &format!("bytes={start}-{end_inclusive}"));
        if let Some(a) = &self.auth {
            req = req.header("Authorization", a);
        }
        let mut resp = req.call().map_err(|e| self.call_error(e))?;
        let status = resp.status().as_u16();
        let range = resp.headers().get("content-range").and_then(|v| v.to_str().ok()).map(String::from);
        match status {
            206 => {}
            200 => {}
            401 | 403 => {
                return Err(Error::Authentication(format!("{}: access denied (HTTP {status})", self.display)));
            }
            404 | 410 => return Err(Error::SnapshotNotFound(format!("{} (HTTP {status})", self.display))),
            416 => {
                return Err(Error::InvalidBundle(format!("{}: requested range not satisfiable", self.display)));
            }
            s if s >= 500 || s == 429 => {
                return Err(Error::Transport(format!("{}: server error HTTP {s}", self.display)));
            }
            s => return Err(Error::Protocol(format!("{}: unexpected HTTP {s}", self.display))),
        }
        let want = end_inclusive - start + 1;
        let body = resp
            .body_mut()
            .with_config()
            .limit(want + 1)
            .read_to_vec()
            .map_err(|e| Error::Transport(format!("{}: reading body: {e}", self.display)))?;
        Ok((status, range, body))
    }
}

impl RangeSource for HttpSource {
    fn size(&self) -> Result<u64> {
        if let Some(s) = self.size.get() {
            return Ok(*s);
        }
        let (status, range, body) = self.get_range(0, 0)?;
        let total = match (status, range) {
            (206, Some(r)) => r
                .rsplit('/')
                .next()
                .and_then(|t| t.trim().parse::<u64>().ok())
                .ok_or_else(|| Error::Protocol(format!("{}: invalid Content-Range {r:?}", self.display)))?,
            _ if body.len() <= 1 => body.len() as u64,
            _ => {
                return Err(Error::Unsupported(format!("{} does not support HTTP range requests", self.display)));
            }
        };
        let _ = self.size.set(total);
        Ok(total)
    }

    fn read_at(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let (status, _, body) = self.get_range(offset, offset + len - 1)?;
        if status != 206 {
            return Err(Error::Unsupported(format!("{} does not support HTTP range requests", self.display)));
        }
        if body.len() as u64 != len {
            return Err(Error::Transport(format!(
                "{}: expected {len} bytes at offset {offset}, received {}",
                self.display,
                body.len()
            )));
        }
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials_and_queries() {
        assert_eq!(redact("https://user:pw@host/a.snap?sig=secret"), "https://host/a.snap");
        assert_eq!(redact("https://host/a@b.snap"), "https://host/a@b.snap");
    }

    #[test]
    fn requires_https_by_default() {
        assert!(HttpSource::new("http://example.com/a.snap", &HttpOptions::default()).is_err());
        assert!(
            HttpSource::new("http://127.0.0.1/a.snap", &HttpOptions { allow_insecure: true, ..Default::default() })
                .is_ok()
        );
    }
}

#[cfg(test)]
mod debug_tests {
    #[test]
    fn debug_output_hides_credentials() {
        let h = super::HttpOptions { allow_insecure: false, authorization: Some("Bearer s3cret".into()) };
        assert!(!format!("{h:?}").contains("s3cret"));
        let o = crate::hosting::HostingOptions { token: Some("t0ken".into()), http: h, ..Default::default() };
        assert!(!format!("{o:?}").contains("t0ken") && !format!("{o:?}").contains("s3cret"));
        let ca = crate::mesh::issue::new_ca("g", 1).unwrap();
        assert!(!format!("{ca:?}").contains("PRIVATE KEY"));
    }
}
