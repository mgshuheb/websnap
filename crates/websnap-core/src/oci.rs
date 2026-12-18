//! OCI registries (Docker Hub, GHCR, ECR, Harbor, `registry:2`, ...) as a
//! bucket: `oci://registry.example.com/team/app`.
//!
//! Each bucket key is stored as a small OCI artifact: an image manifest
//! whose single layer is the key's bytes, tagged by key:
//!
//! | bucket key                    | tag            |
//! |-------------------------------|----------------|
//! | `objects/<xx>/<hex>`          | `o-<hex>`      |
//! | `manifests/<hex>`             | `m-<hex>`      |
//! | `snapshots/<hex>.snap.json`   | `s-<hex>`      |
//! | `refs/<name>.snap.json`       | `r-<name>`     |
//! | `roots/<n>.root.json`         | `root-<n>`     |
//!
//! Registries deduplicate layers by SHA-256, and every layer is checked
//! against its digest when read; WebSnap then verifies content against its
//! own identities as with any bucket. Reading a key costs two requests (the
//! manifest, then the blob).
//!
//! Credentials: `WEBSNAP_OCI_USERNAME` and `WEBSNAP_OCI_PASSWORD` (basic,
//! or exchanged for a bearer token when the registry asks), or
//! `WEBSNAP_OCI_TOKEN` (a bearer token used as is). Without them requests
//! are anonymous, which public registries allow for pulls. Credentials are
//! exchanged only at a token realm on the registry's host or its parent
//! domain (`registry-1.docker.io` uses `auth.docker.io`), or on a host
//! listed in `WEBSNAP_OCI_TOKEN_HOSTS` (comma-separated).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::bucket::{Bucket, Mutability};
use crate::http::{HttpOptions, call_error, redact};
use crate::{Error, Result};

const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const ARTIFACT_TYPE: &str = "application/vnd.websnap.object.v1";
const EMPTY_TYPE: &str = "application/vnd.oci.empty.v1+json";
const EMPTY_DIGEST: &str = "sha256:44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a";
const MANIFEST_LIMIT: u64 = 64 << 10;

/// The registry tag a bucket key is stored under.
pub fn tag(key: &str) -> Result<String> {
    let hex64 = |h: &str| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    let bad = || Error::Unsupported(format!("OCI registries cannot hold the bucket key {key:?}"));
    if let Some(rest) = key.strip_prefix("objects/") {
        let (shard, h) = rest.split_once('/').ok_or_else(bad)?;
        return (hex64(h) && h.starts_with(shard) && shard.len() == 2).then(|| format!("o-{h}")).ok_or_else(bad);
    }
    if let Some(h) = key.strip_prefix("manifests/") {
        return hex64(h).then(|| format!("m-{h}")).ok_or_else(bad);
    }
    if let Some(h) = key.strip_prefix("snapshots/").and_then(|k| k.strip_suffix(".snap.json")) {
        return hex64(h).then(|| format!("s-{h}")).ok_or_else(bad);
    }
    if let Some(n) = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json")) {
        crate::store::validate_ref_name(n)?;
        if n.len() > 126 {
            return Err(Error::Unsupported(format!("reference {n:?} is too long for an OCI tag (126 characters)")));
        }
        return Ok(format!("r-{n}"));
    }
    if let Some(v) = key.strip_prefix("roots/").and_then(|k| k.strip_suffix(".root.json")) {
        return (!v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()))
            .then(|| format!("root-{v}"))
            .ok_or_else(bad);
    }
    Err(bad())
}

fn sha256(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    format!("sha256:{}", d.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

#[derive(Deserialize)]
struct Descriptor {
    digest: String,
    size: u64,
}

#[derive(Deserialize)]
struct ImageManifest {
    layers: Vec<Descriptor>,
}

struct Reply {
    status: u16,
    location: Option<String>,
    challenge: Option<String>,
    body: Vec<u8>,
}

/// A repository in an OCI registry. See the module documentation.
pub struct OciBucket {
    agent: ureq::Agent,
    /// `https://registry/v2/<repository>`
    base: String,
    repository: String,
    allow_insecure: bool,
    basic: Option<String>,
    /// The registry's host name, without a port.
    host: String,
    /// More hosts that may receive credentials as token realms.
    token_hosts: Vec<String>,
    token: Mutex<Option<String>>,
    has_empty: AtomicBool,
    display: String,
}

impl OciBucket {
    /// `rest` is `registry[:port]/repository`, as in `oci://` locations.
    pub fn new(rest: &str, http: &HttpOptions) -> Result<OciBucket> {
        let rest = rest.split(['?', '#']).next().unwrap_or(rest).trim_end_matches('/');
        let (host, repository) = rest.split_once('/').ok_or_else(|| {
            Error::InvalidArgument(
                "an oci:// location names a registry and a repository: oci://REGISTRY/REPOSITORY".into(),
            )
        })?;
        let valid_repo = !repository.is_empty()
            && repository.split('/').all(|c| {
                !c.is_empty()
                    && c.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
                    && c.as_bytes()[0].is_ascii_alphanumeric()
            });
        if host.is_empty() || !valid_repo || host.contains(['@', ' ']) {
            return Err(Error::InvalidArgument(format!(
                "oci://{rest}: the repository must be lowercase path components of [a-z0-9._-]"
            )));
        }
        // Plain HTTP only when explicitly allowed (a local test registry).
        let scheme = if http.allow_insecure && is_local(host) { "http" } else { "https" };
        let env = |n: &str| std::env::var(n).ok().filter(|v| !v.is_empty());
        let basic = match (env("WEBSNAP_OCI_USERNAME"), env("WEBSNAP_OCI_PASSWORD")) {
            (Some(u), Some(p)) => Some(base64::engine::general_purpose::STANDARD.encode(format!("{u}:{p}"))),
            _ => None,
        };
        let host_name = url::Url::parse(&format!("https://{host}/"))
            .ok()
            .and_then(|u| u.host_str().map(|h| h.trim_matches(['[', ']']).to_ascii_lowercase()))
            .ok_or_else(|| Error::InvalidArgument(format!("oci://{rest}: invalid registry host")))?;
        let token_hosts = env("WEBSNAP_OCI_TOKEN_HOSTS")
            .map(|v| v.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect())
            .unwrap_or_default();
        Ok(OciBucket {
            agent: crate::http::agent(http),
            host: host_name,
            token_hosts,
            base: format!("{scheme}://{host}/v2/{repository}"),
            repository: repository.to_string(),
            allow_insecure: http.allow_insecure,
            basic,
            token: Mutex::new(env("WEBSNAP_OCI_TOKEN")),
            has_empty: AtomicBool::new(false),
            display: format!("oci://{host}/{repository}"),
        })
    }

    fn authorization(&self) -> Option<String> {
        if let Some(t) = self.token.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
            return Some(format!("Bearer {t}"));
        }
        self.basic.as_ref().map(|b| format!("Basic {b}"))
    }

    fn raw(&self, method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>, limit: u64) -> Result<Reply> {
        let auth = self.authorization();
        let with = |mut r: ureq::RequestBuilder<ureq::typestate::WithoutBody>| {
            for (k, v) in headers {
                r = r.header(*k, *v);
            }
            if let Some(a) = &auth {
                r = r.header("Authorization", a);
            }
            r
        };
        let with_body = |mut r: ureq::RequestBuilder<ureq::typestate::WithBody>| {
            for (k, v) in headers {
                r = r.header(*k, *v);
            }
            if let Some(a) = &auth {
                r = r.header("Authorization", a);
            }
            r
        };
        let display = format!("{} {}", method, redact(url));
        let resp = match method {
            "GET" => with(self.agent.get(url)).call(),
            "HEAD" => with(self.agent.head(url)).call(),
            "POST" => with_body(self.agent.post(url)).send(body.unwrap_or(&[])),
            "PUT" => with_body(self.agent.put(url)).send(body.unwrap_or(&[])),
            m => return Err(Error::Unsupported(format!("HTTP method {m}"))),
        };
        let mut resp = resp.map_err(|e| call_error(&display, e))?;
        let header = |n: &str| resp.headers().get(n).and_then(|v| v.to_str().ok()).map(String::from);
        let (location, challenge) = (header("location"), header("www-authenticate"));
        let status = resp.status().as_u16();
        let body = if method == "HEAD" {
            Vec::new()
        } else {
            let cap = if (200..300).contains(&status) { limit } else { 4096 };
            let data = resp.body_mut().with_config().limit(cap + 1).read_to_vec().map_err(|e| match e {
                ureq::Error::BodyExceedsLimit(_) => Error::LimitExceeded(format!("{display}: larger than {cap} bytes")),
                e => Error::Transport(format!("{display}: reading body: {e}")),
            })?;
            if data.len() as u64 > cap {
                return Err(Error::LimitExceeded(format!("{display}: larger than {cap} bytes")));
            }
            data
        };
        Ok(Reply { status, location, challenge, body })
    }

    /// Sends a request, answering one authentication challenge.
    fn call(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
        limit: u64,
    ) -> Result<Reply> {
        let r = self.raw(method, url, headers, body, limit)?;
        if r.status != 401 {
            return self.check(method, url, r);
        }
        match r.challenge.as_deref() {
            Some(c) if c.len() > 7 && c[..7].eq_ignore_ascii_case("bearer ") => {
                self.fetch_token(&c[7..])?;
            }
            Some(c) if c.len() >= 5 && c[..5].eq_ignore_ascii_case("basic") && self.basic.is_some() => {
                // Basic credentials were sent and refused.
                if self.token.lock().unwrap_or_else(|e| e.into_inner()).take().is_none() {
                    return self.check(method, url, r);
                }
            }
            _ => return self.check(method, url, r),
        }
        let r = self.raw(method, url, headers, body, limit)?;
        self.check(method, url, r)
    }

    fn check(&self, method: &str, url: &str, r: Reply) -> Result<Reply> {
        let display = format!("{}: {method} {}", self.display, url.rsplit('/').next().unwrap_or(""));
        match r.status {
            200..=299 | 404 => Ok(r),
            401 | 403 => Err(Error::Authentication(format!(
                "{display}: access denied (HTTP {}); set WEBSNAP_OCI_USERNAME and WEBSNAP_OCI_PASSWORD, or WEBSNAP_OCI_TOKEN",
                r.status
            ))),
            s if s >= 500 || s == 429 || s == 408 => Err(Error::Transport(format!("{display}: server error HTTP {s}"))),
            s => {
                let text = String::from_utf8_lossy(&r.body);
                let detail: String = text.chars().filter(|c| !c.is_control()).take(300).collect();
                Err(Error::Protocol(format!("{display}: unexpected HTTP {s} {detail}")))
            }
        }
    }

    /// Exchanges credentials (or nothing, for anonymous pulls) for a bearer
    /// token at the realm a challenge names.
    fn fetch_token(&self, challenge: &str) -> Result<()> {
        let params = parse_challenge(challenge);
        let get = |k: &str| params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.as_str());
        let realm = get("realm")
            .ok_or_else(|| Error::Protocol(format!("{}: bearer challenge without a realm", self.display)))?;
        if !(realm.starts_with("https://") || (self.allow_insecure && realm.starts_with("http://"))) {
            return Err(Error::Authentication(format!("{}: token realm {} is not https", self.display, redact(realm))));
        }
        let mut url =
            url::Url::parse(realm).map_err(|_| Error::Protocol(format!("{}: invalid token realm", self.display)))?;
        {
            let mut q = url.query_pairs_mut();
            if let Some(s) = get("service") {
                q.append_pair("service", s);
            }
            let scope =
                get("scope").map(String::from).unwrap_or_else(|| format!("repository:{}:pull,push", self.repository));
            q.append_pair("scope", &scope);
        }
        let mut req = self.agent.get(url.as_str());
        if let Some(b) = &self.basic {
            let realm_host = url.host_str().unwrap_or("").trim_matches(['[', ']']).to_ascii_lowercase();
            if !realm_allowed(&self.host, &realm_host, &self.token_hosts) {
                return Err(Error::Authentication(format!(
                    "{}: the registry names token realm host {realm_host}, which is not the registry's; \
                     add it to WEBSNAP_OCI_TOKEN_HOSTS to send credentials there",
                    self.display
                )));
            }
            req = req.header("Authorization", &format!("Basic {b}"));
        }
        let display = format!("{} token", self.display);
        let mut resp = req.call().map_err(|e| call_error(&display, e))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(Error::Authentication(format!("{display}: HTTP {status}")));
        }
        #[derive(Deserialize)]
        struct Token {
            token: Option<String>,
            access_token: Option<String>,
        }
        let body = resp
            .body_mut()
            .with_config()
            .limit(MANIFEST_LIMIT)
            .read_to_vec()
            .map_err(|e| Error::Transport(format!("{display}: {e}")))?;
        let t: Token = serde_json::from_slice(&body).map_err(|e| Error::Protocol(format!("{display}: {e}")))?;
        let t = t.token.or(t.access_token).ok_or_else(|| Error::Protocol(format!("{display}: no token")))?;
        *self.token.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
        Ok(())
    }

    fn put_blob(&self, data: &[u8], digest: &str) -> Result<()> {
        let url = format!("{}/blobs/{digest}", self.base);
        if self.call("HEAD", &url, &[], None, 0)?.status == 200 {
            return Ok(());
        }
        let start = self.call("POST", &format!("{}/blobs/uploads/", self.base), &[], Some(&[]), 4096)?;
        let location = match (start.status, start.location) {
            (202, Some(l)) => l,
            (s, _) => return Err(Error::Protocol(format!("{}: blob upload not started (HTTP {s})", self.display))),
        };
        let mut upload = url::Url::parse(&self.base)
            .and_then(|b| b.join(&location))
            .map_err(|_| Error::Protocol(format!("{}: invalid upload location", self.display)))?;
        upload.query_pairs_mut().append_pair("digest", digest);
        let r = self.call("PUT", upload.as_str(), &[("Content-Type", "application/octet-stream")], Some(data), 4096)?;
        if r.status != 201 {
            return Err(Error::Protocol(format!("{}: blob upload not accepted (HTTP {})", self.display, r.status)));
        }
        Ok(())
    }
}

/// Whether credentials for `registry` may go to a token realm on `realm`:
/// the same host, the registry's parent domain or a host under it (when that
/// parent has at least two labels), or a host listed explicitly.
fn realm_allowed(registry: &str, realm: &str, extra: &[String]) -> bool {
    if realm.is_empty() {
        return false;
    }
    if realm == registry || extra.iter().any(|h| h == realm) {
        return true;
    }
    let is_ip = registry.parse::<std::net::IpAddr>().is_ok();
    match registry.split_once('.') {
        Some((_, parent)) if !is_ip && parent.contains('.') => {
            realm == parent || realm.strip_suffix(parent).is_some_and(|p| p.ends_with('.'))
        }
        _ => false,
    }
}

/// Splits `realm="...",service="...",scope="..."`.
fn parse_challenge(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    while let Some(eq) = rest.find('=') {
        let name = rest[..eq].trim().trim_start_matches(',').trim().to_string();
        rest = &rest[eq + 1..];
        let value;
        if let Some(r) = rest.strip_prefix('"') {
            let end = r.find('"').unwrap_or(r.len());
            value = r[..end].to_string();
            rest = r.get(end + 1..).unwrap_or("");
        } else {
            let end = rest.find(',').unwrap_or(rest.len());
            value = rest[..end].trim().to_string();
            rest = &rest[end..];
        }
        out.push((name, value));
        rest = rest.trim_start_matches([',', ' ']);
    }
    out
}

fn is_local(host: &str) -> bool {
    let h = host.rsplit_once(':').map_or(host, |(h, p)| if p.bytes().all(|b| b.is_ascii_digit()) { h } else { host });
    let h = h.trim_start_matches('[').trim_end_matches(']');
    h == "localhost" || h.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl Bucket for OciBucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let tag = tag(key)?;
        let r = self.call(
            "GET",
            &format!("{}/manifests/{tag}", self.base),
            &[("Accept", MANIFEST_TYPE)],
            None,
            MANIFEST_LIMIT,
        )?;
        if r.status == 404 {
            return Ok(None);
        }
        let m: ImageManifest = serde_json::from_slice(&r.body)
            .map_err(|e| Error::Protocol(format!("{}: {tag} is not an image manifest: {e}", self.display)))?;
        let [layer] = &m.layers[..] else {
            return Err(Error::Protocol(format!("{}: {tag} is not a WebSnap object", self.display)));
        };
        if layer.size > limit {
            return Err(Error::LimitExceeded(format!("{}: {tag} is larger than {limit} bytes", self.display)));
        }
        if !layer.digest.starts_with("sha256:") || layer.digest.len() != 71 {
            return Err(Error::Protocol(format!("{}: {tag} has an unsupported digest", self.display)));
        }
        let b = self.call("GET", &format!("{}/blobs/{}", self.base, layer.digest), &[], None, layer.size)?;
        if b.status == 404 {
            return Err(Error::Protocol(format!("{}: {tag} names a missing blob", self.display)));
        }
        if b.body.len() as u64 != layer.size || sha256(&b.body) != layer.digest {
            return Err(Error::Protocol(format!("{}: {tag} does not match its digest", self.display)));
        }
        Ok(Some(b.body))
    }

    fn put(&self, key: &str, body: &[u8], _content_type: &str, _: Mutability) -> Result<()> {
        let tag = tag(key)?;
        if !self.has_empty.load(Ordering::Relaxed) {
            self.put_blob(b"{}", EMPTY_DIGEST)?;
            self.has_empty.store(true, Ordering::Relaxed);
        }
        let digest = sha256(body);
        self.put_blob(body, &digest)?;
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "artifactType": ARTIFACT_TYPE,
            "config": {"mediaType": EMPTY_TYPE, "digest": EMPTY_DIGEST, "size": 2, "data": "e30="},
            "layers": [{"mediaType": ARTIFACT_TYPE, "digest": digest, "size": body.len()}],
            "annotations": {"org.websnap.key": key},
        })
        .to_string();
        let r = self.call(
            "PUT",
            &format!("{}/manifests/{tag}", self.base),
            &[("Content-Type", MANIFEST_TYPE)],
            Some(manifest.as_bytes()),
            4096,
        )?;
        if r.status != 201 {
            return Err(Error::Protocol(format!("{}: {tag} not accepted (HTTP {})", self.display, r.status)));
        }
        Ok(())
    }

    fn describe(&self) -> String {
        self.display.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_go_only_to_the_registry_s_realms() {
        let none: &[String] = &[];
        for (registry, realm) in [
            ("ghcr.io", "ghcr.io"),
            ("registry-1.docker.io", "auth.docker.io"),
            ("registry.gitlab.com", "gitlab.com"),
            ("myreg.azurecr.io", "myreg.azurecr.io"),
            ("127.0.0.1", "127.0.0.1"),
        ] {
            assert!(realm_allowed(registry, realm, none), "{registry} -> {realm}");
        }
        for (registry, realm) in [
            ("ghcr.io", "evil.example"),
            ("ghcr.io", "io"),
            ("registry-1.docker.io", "docker.io.evil.example"),
            ("registry-1.docker.io", "evildocker.io"),
            ("10.0.0.1", "0.0.1"),
            ("ghcr.io", ""),
        ] {
            assert!(!realm_allowed(registry, realm, none), "{registry} -> {realm}");
        }
        assert!(realm_allowed("harbor.internal", "sso.corp.example", &["sso.corp.example".into()]));
    }

    #[test]
    fn tags_and_challenges() {
        let h = "ab".repeat(32);
        assert_eq!(tag(&format!("objects/ab/{h}")).unwrap(), format!("o-{h}"));
        assert_eq!(tag(&format!("manifests/{h}")).unwrap(), format!("m-{h}"));
        assert_eq!(tag(&format!("snapshots/{h}.snap.json")).unwrap(), format!("s-{h}"));
        assert_eq!(tag("refs/production.snap.json").unwrap(), "r-production");
        assert_eq!(tag("roots/12.root.json").unwrap(), "root-12");
        for k in [format!("objects/cd/{h}"), "refs/../x.snap.json".into(), "other".into(), "roots/x.root.json".into()] {
            assert!(tag(&k).is_err(), "{k}");
        }
        assert_eq!(sha256(b"{}"), EMPTY_DIGEST);
        let c = parse_challenge(
            r#"realm="https://auth.example.com/token",service="registry.example.com",scope="repository:a/b:pull""#,
        );
        assert_eq!(c[0], ("realm".into(), "https://auth.example.com/token".into()));
        assert_eq!(c[2], ("scope".into(), "repository:a/b:pull".into()));
        assert!(is_local("localhost:5000") && is_local("127.0.0.1:5000") && is_local("[::1]:5000"));
        assert!(!is_local("ghcr.io"));
        assert!(OciBucket::new("ghcr.io", &HttpOptions::default()).is_err());
        assert!(OciBucket::new("ghcr.io/Team/App", &HttpOptions::default()).is_err());
        assert_eq!(
            OciBucket::new("ghcr.io/team/app", &HttpOptions::default()).unwrap().describe(),
            "oci://ghcr.io/team/app"
        );
    }
}
