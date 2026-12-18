//! Publishing snapshots to static hosting platforms: Netlify, Vercel and
//! Cloudflare Pages.
//!
//! Each platform deduplicates uploads by a digest of its own choosing
//! (SHA-1 for Netlify and Vercel, a BLAKE3 digest of the base64 content and
//! extension for Cloudflare Pages). A deployment computes those digests from
//! the verified snapshot, asks the platform which ones it lacks, uploads only
//! those files and then creates the deployment, so a release that changes a
//! few files uploads a few files.
//!
//! Destinations are `netlify://SITE`, `vercel://PROJECT` (or
//! `vercel://TEAM/PROJECT`) and `cloudflare-pages://ACCOUNT/PROJECT`. API
//! tokens come from `NETLIFY_AUTH_TOKEN`, `VERCEL_TOKEN` and
//! `CLOUDFLARE_API_TOKEN` and are sent only to the platform's API.
//!
//! Symbolic links are resolved to the files they name, since the platforms
//! serve plain files. File modes are not carried.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Serialize;
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};

use crate::control::Phase;
use crate::http::{HttpOptions, agent, call_error};
use crate::manifest::{Entry, EntryKind, Manifest};
use crate::{Error, ObjectId, Result, Store};

const SCHEMES: [&str; 3] = ["netlify://", "vercel://", "cloudflare-pages://"];

/// Files at most this large are accepted by Cloudflare Pages.
const PAGES_MAX_FILE: u64 = 25 * 1024 * 1024;
/// Cloudflare Pages upload requests stay below these totals.
const PAGES_BATCH_BYTES: u64 = 40 * 1024 * 1024;
const PAGES_BATCH_FILES: usize = 2000;
/// Concurrent uploads.
const CONCURRENCY: usize = 8;

/// Whether `destination` names a hosting platform.
pub fn is_hosting(destination: &str) -> bool {
    SCHEMES.iter().any(|s| destination.starts_with(s))
}

#[derive(Clone)]
pub struct HostingOptions {
    pub http: HttpOptions,
    /// API token. Defaults to the platform's environment variable.
    pub token: Option<String>,
    /// Create a preview (Netlify draft, Vercel preview, Cloudflare Pages
    /// preview branch) instead of a production deployment.
    pub preview: bool,
    /// Branch name for Netlify and Cloudflare Pages deployments.
    pub branch: Option<String>,
    /// API base URL. Defaults to `WEBSNAP_<PLATFORM>_API_URL`, then the
    /// platform's public API.
    pub api_url: Option<String>,
    /// How often and how long to wait for a deployment to go live.
    pub poll_interval: Duration,
    pub timeout: Duration,
}

impl std::fmt::Debug for HostingOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostingOptions")
            .field("http", &self.http)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("preview", &self.preview)
            .field("branch", &self.branch)
            .field("api_url", &self.api_url)
            .field("poll_interval", &self.poll_interval)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl Default for HostingOptions {
    fn default() -> HostingOptions {
        HostingOptions {
            http: HttpOptions::default(),
            token: None,
            preview: false,
            branch: None,
            api_url: None,
            poll_interval: Duration::from_secs(2),
            timeout: Duration::from_secs(15 * 60),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct HostingReport {
    pub snapshot: ObjectId,
    /// `netlify`, `vercel` or `cloudflare-pages`.
    pub platform: &'static str,
    /// The platform's deployment identifier.
    pub deployment: String,
    /// Where the deployment is served, when the platform reports it.
    pub url: Option<String>,
    pub preview: bool,
    /// Files in the deployment.
    pub files: u64,
    /// Files the platform lacked and that were uploaded.
    pub uploaded_files: u64,
    pub uploaded_bytes: u64,
    /// Bytes of files the platform already held.
    pub reused_bytes: u64,
    pub elapsed_ms: u64,
    /// Set once a request that creates a deployment has been sent.
    #[serde(skip)]
    creating: bool,
}

enum Target {
    Netlify { site: String },
    Vercel { team: Option<String>, project: String },
    Pages { account: String, project: String },
}

impl Target {
    fn parse(destination: &str) -> Result<Target> {
        let bad = |what: &str| Error::InvalidArgument(format!("{destination}: expected {what}"));
        let segments = |rest: &str| -> Option<Vec<String>> {
            let parts: Vec<&str> = rest.trim_end_matches('/').split('/').collect();
            let ok = parts.iter().all(|p| {
                !p.is_empty()
                    && p.len() <= 128
                    && p.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    && *p != "."
                    && *p != ".."
            });
            ok.then(|| parts.into_iter().map(String::from).collect())
        };
        if let Some(rest) = destination.strip_prefix("netlify://") {
            match segments(rest).as_deref() {
                Some([site]) => Ok(Target::Netlify { site: site.clone() }),
                _ => Err(bad("netlify://SITE, the site's ID or domain")),
            }
        } else if let Some(rest) = destination.strip_prefix("vercel://") {
            match segments(rest).as_deref() {
                Some([project]) => Ok(Target::Vercel { team: None, project: project.clone() }),
                Some([team, project]) => Ok(Target::Vercel { team: Some(team.clone()), project: project.clone() }),
                _ => Err(bad("vercel://PROJECT or vercel://TEAM/PROJECT")),
            }
        } else if let Some(rest) = destination.strip_prefix("cloudflare-pages://") {
            match segments(rest).as_deref() {
                Some([account, project]) => Ok(Target::Pages { account: account.clone(), project: project.clone() }),
                _ => Err(bad("cloudflare-pages://ACCOUNT_ID/PROJECT")),
            }
        } else {
            Err(bad("netlify://, vercel:// or cloudflare-pages://"))
        }
    }

    fn platform(&self) -> &'static str {
        match self {
            Target::Netlify { .. } => "netlify",
            Target::Vercel { .. } => "vercel",
            Target::Pages { .. } => "cloudflare-pages",
        }
    }

    fn token_var(&self) -> &'static str {
        match self {
            Target::Netlify { .. } => "NETLIFY_AUTH_TOKEN",
            Target::Vercel { .. } => "VERCEL_TOKEN",
            Target::Pages { .. } => "CLOUDFLARE_API_TOKEN",
        }
    }

    fn default_api(&self) -> (&'static str, &'static str) {
        match self {
            Target::Netlify { .. } => ("WEBSNAP_NETLIFY_API_URL", "https://api.netlify.com/api/v1"),
            Target::Vercel { .. } => ("WEBSNAP_VERCEL_API_URL", "https://api.vercel.com"),
            Target::Pages { .. } => ("WEBSNAP_CLOUDFLARE_API_URL", "https://api.cloudflare.com/client/v4"),
        }
    }
}

/// Where a published file's bytes come from.
#[derive(Clone)]
struct Source {
    content: ObjectId,
    chunks: Vec<ObjectId>,
    size: u64,
}

impl Source {
    fn read(&self, store: &Store) -> Result<Vec<u8>> {
        if self.chunks.is_empty() {
            return store.get_blob(&self.content);
        }
        let mut out = Vec::with_capacity(self.size as usize);
        for c in &self.chunks {
            out.extend_from_slice(&store.get_blob(c)?);
        }
        let mut h = ObjectId::blob_hasher();
        h.update(&out);
        if out.len() as u64 != self.size || ObjectId(*h.finalize().as_bytes()) != self.content {
            return Err(Error::CorruptObject { id: self.content, reason: "chunks do not form the file".into() });
        }
        Ok(out)
    }
}

/// A file as the platform sees it: its path (relative, `/`-separated) and
/// where its bytes come from.
struct SiteFile {
    path: String,
    source: Source,
}

/// The files a snapshot publishes, with symbolic links resolved.
fn site_files(manifest: &Manifest) -> Result<Vec<SiteFile>> {
    let by_path: HashMap<&[u8], &Entry> = manifest.entries.iter().map(|e| (e.path.as_slice(), e)).collect();
    let mut out: BTreeMap<String, Source> = BTreeMap::new();
    let utf8 = |p: &[u8]| {
        String::from_utf8(p.to_vec()).map_err(|_| Error::InvalidPath {
            path: String::from_utf8_lossy(p).into_owned(),
            reason: "hosting platforms need UTF-8 paths".into(),
        })
    };
    let source = |kind: &EntryKind| match kind {
        EntryKind::File { content, chunks, size, .. } => {
            Some(Source { content: *content, chunks: chunks.iter().map(|c| c.id).collect(), size: *size })
        }
        _ => None,
    };
    for e in &manifest.entries {
        match &e.kind {
            EntryKind::File { .. } => {
                out.insert(utf8(&e.path)?, source(&e.kind).expect("file"));
            }
            EntryKind::Dir => {}
            EntryKind::Symlink { target } => {
                let resolved = resolve_link(&e.path, target).ok_or_else(|| Error::InvalidPath {
                    path: e.path_lossy(),
                    reason: "symbolic link leaves the snapshot".into(),
                })?;
                let missing = || Error::InvalidPath {
                    path: e.path_lossy(),
                    reason: format!(
                        "symbolic link names {:?}, which the snapshot lacks",
                        String::from_utf8_lossy(&resolved)
                    ),
                };
                match by_path.get(resolved.as_slice()).map(|t| &t.kind) {
                    Some(k @ EntryKind::File { .. }) => {
                        out.insert(utf8(&e.path)?, source(k).expect("file"));
                    }
                    Some(EntryKind::Dir) => {
                        // A link to a directory publishes the directory's files
                        // under the link's path. Links never pass through other
                        // links, so only regular files below it are taken.
                        let mut prefix = resolved.clone();
                        prefix.push(b'/');
                        for inner in manifest.entries.iter().filter(|i| i.path.starts_with(&prefix)) {
                            if let Some(s) = source(&inner.kind) {
                                let mut p = e.path.clone();
                                p.extend_from_slice(&inner.path[resolved.len()..]);
                                out.insert(utf8(&p)?, s);
                            }
                        }
                    }
                    _ => return Err(missing()),
                }
            }
        }
    }
    Ok(out.into_iter().map(|(path, source)| SiteFile { path, source }).collect())
}

/// The snapshot path a relative link at `link` names, or `None` if it would
/// leave the snapshot.
fn resolve_link(link: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    if target.first() == Some(&b'/') {
        return None;
    }
    let mut parts: Vec<&[u8]> = link.split(|b| *b == b'/').collect();
    parts.pop();
    for seg in target.split(|b| *b == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    (!parts.is_empty()).then(|| parts.join(&b'/'))
}

fn sha1_hex(data: &[u8]) -> String {
    hex(&Sha1::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Cloudflare Pages' asset key: BLAKE3 of the base64 content followed by the
/// extension, as 32 hex digits.
fn pages_hash(path: &str, data: &[u8]) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);
    let ext = match name.rfind('.') {
        Some(0) | None => "",
        Some(i) => &name[i + 1..],
    };
    let mut h = blake3::Hasher::new();
    h.update(base64::engine::general_purpose::STANDARD.encode(data).as_bytes());
    h.update(ext.as_bytes());
    h.finalize().to_hex()[..32].to_string()
}

/// Runs `f` over `items` on a few threads, stopping at the first error or
/// cancellation.
fn parallel<T: Sync>(store: &Store, items: &[T], f: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    let next = std::sync::atomic::AtomicUsize::new(0);
    let failed: std::sync::Mutex<Option<Error>> = std::sync::Mutex::new(None);
    std::thread::scope(|s| {
        for _ in 0..CONCURRENCY.min(items.len()) {
            s.spawn(|| {
                loop {
                    if failed.lock().unwrap().is_some() {
                        return;
                    }
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { return };
                    if let Err(e) = store.control().check().and_then(|_| f(item)) {
                        failed.lock().unwrap().get_or_insert(e);
                        return;
                    }
                }
            });
        }
    });
    match failed.into_inner().unwrap() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Digests every file, in parallel, with `digest`.
fn digests(
    store: &Store,
    files: &[SiteFile],
    digest: impl Fn(&SiteFile, &[u8]) -> String + Sync,
) -> Result<Vec<String>> {
    let out: Vec<std::sync::Mutex<String>> = files.iter().map(|_| Default::default()).collect();
    let indexes: Vec<usize> = (0..files.len()).collect();
    parallel(store, &indexes, |&i| {
        let data = files[i].source.read(store)?;
        *out[i].lock().unwrap() = digest(&files[i], &data);
        Ok(())
    })?;
    Ok(out.into_iter().map(|m| m.into_inner().unwrap()).collect())
}

enum Body {
    None,
    Json(Value),
    Bytes(&'static str, Vec<u8>),
    Multipart(String, Vec<u8>),
}

struct Api {
    agent: ureq::Agent,
    base: String,
    platform: &'static str,
}

impl Api {
    /// Sends a request and returns its status and JSON body. Access errors,
    /// missing sites and server errors become errors; other statuses are
    /// returned for the caller to interpret.
    fn call(&self, method: &str, path: &str, bearer: &str, body: Body) -> Result<Reply> {
        let url = format!("{}{path}", self.base);
        let display = format!("{} {method} {}", self.platform, path.split('?').next().unwrap_or(path));
        let auth = format!("Bearer {bearer}");
        let resp = match (method, body) {
            ("GET", _) => self.agent.get(&url).header("Authorization", &auth).call(),
            (m, body) => {
                let req = match m {
                    "PUT" => self.agent.put(&url),
                    _ => self.agent.post(&url),
                }
                .header("Authorization", &auth);
                match body {
                    Body::None => req.send_empty(),
                    Body::Json(v) => req.header("Content-Type", "application/json").send(v.to_string().as_bytes()),
                    Body::Bytes(ct, b) => req.header("Content-Type", ct).send(&b[..]),
                    Body::Multipart(boundary, b) => {
                        req.header("Content-Type", &format!("multipart/form-data; boundary={boundary}")).send(&b[..])
                    }
                }
            }
        };
        let mut resp = resp.map_err(|e| call_error(&display, e))?;
        let status = resp.status().as_u16();
        let text = resp.body_mut().with_config().limit(16 << 20).read_to_string().unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let detail = || {
            let msg = error_message(&value).unwrap_or_else(|| text.chars().take(300).collect());
            let msg: String = msg.chars().filter(|c| !c.is_control()).take(300).collect();
            if msg.is_empty() { String::new() } else { format!(": {msg}") }
        };
        match status {
            200..=299 => Ok(Reply { status, value, display }),
            401 | 403 => Err(Error::Authentication(format!("{display}: access denied (HTTP {status}){}", detail()))),
            404 => Err(Error::InvalidArgument(format!("{display}: not found (HTTP 404){}", detail()))),
            408 | 429 | 500..=599 => Err(Error::Transport(format!("{display}: HTTP {status}{}", detail()))),
            _ => Ok(Reply { status, value, display }),
        }
    }

    /// [`Api::call`], requiring success.
    fn ok(&self, method: &str, path: &str, bearer: &str, body: Body) -> Result<Value> {
        self.call(method, path, bearer, body)?.ok()
    }
}

struct Reply {
    status: u16,
    value: Value,
    display: String,
}

impl Reply {
    fn ok(self) -> Result<Value> {
        if self.status < 300 {
            return Ok(self.value);
        }
        let msg = error_message(&self.value).unwrap_or_default();
        let msg: String = msg.chars().filter(|c| !c.is_control()).take(300).collect();
        Err(Error::Protocol(format!("{}: HTTP {} {msg}", self.display, self.status).trim_end().to_string()))
    }
}

/// The message in a platform's error body: Netlify `{message}`, Vercel
/// `{error: {message}}`, Cloudflare `{errors: [{message}]}`.
fn error_message(v: &Value) -> Option<String> {
    let s = |v: &Value| v.as_str().map(String::from);
    s(&v["message"])
        .or_else(|| s(&v["error"]["message"]))
        .or_else(|| s(&v["errors"][0]["message"]))
        .or_else(|| s(&v["error_message"]))
        .or_else(|| s(&v["error"]))
}

/// Polls `check` until it returns a value or the deadline passes.
fn wait<T>(
    opts: &HostingOptions,
    store: &Store,
    what: &str,
    mut check: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let deadline = Instant::now() + opts.timeout;
    loop {
        if let Some(v) = check()? {
            return Ok(v);
        }
        if Instant::now() >= deadline {
            return Err(Error::Protocol(format!("timed out waiting for {what}")));
        }
        store.control().check()?;
        std::thread::sleep(opts.poll_interval);
    }
}

/// Publishes `snapshot` to the hosting platform `destination` names.
pub fn deploy(store: &Store, snapshot: &ObjectId, destination: &str, opts: &HostingOptions) -> Result<HostingReport> {
    let start = Instant::now();
    let target = Target::parse(destination)?;
    let token = match &opts.token {
        Some(t) => t.clone(),
        None => std::env::var(target.token_var()).ok().filter(|t| !t.is_empty()).ok_or_else(|| {
            Error::Authentication(format!(
                "{} is not set; it holds the {} API token",
                target.token_var(),
                target.platform()
            ))
        })?,
    };
    let (var, default) = target.default_api();
    let base =
        opts.api_url.clone().or_else(|| std::env::var(var).ok().filter(|v| !v.is_empty())).unwrap_or(default.into());
    let base = base.trim_end_matches('/').to_string();
    if !base.starts_with("https://") && !(opts.http.allow_insecure && base.starts_with("http://")) {
        return Err(Error::InvalidArgument(format!("{base}: the API must be reached over https")));
    }
    if let Some(b) = &opts.branch
        && (b.is_empty() || b.len() > 255 || b.chars().any(|c| c.is_control()))
    {
        return Err(Error::InvalidArgument(format!("invalid branch name {b:?}")));
    }
    let api = Api { agent: agent(&opts.http), base, platform: target.platform() };

    let desc = store.get_descriptor(snapshot)?;
    let manifest = store.get_manifest(&desc.manifest)?;
    desc.check_manifest(&manifest)?;
    let files = site_files(&manifest)?;
    if files.is_empty() {
        return Err(Error::InvalidArgument("the snapshot has no files to publish".into()));
    }
    let mut report = HostingReport {
        snapshot: *snapshot,
        platform: target.platform(),
        preview: opts.preview,
        files: files.len() as u64,
        ..Default::default()
    };
    let r = match &target {
        Target::Netlify { site } => netlify(store, &api, &token, site, &files, opts, &mut report),
        Target::Vercel { team, project } => {
            vercel(store, &api, &token, team.as_deref(), project, &files, opts, &mut report)
        }
        Target::Pages { account, project } => pages(store, &api, &token, account, project, &files, opts, &mut report),
    };
    if let Err(e) = r {
        // Once a deployment may exist, trying the whole deploy again would
        // create another one.
        return Err(if report.creating && e.is_transient() {
            Error::Protocol(format!(
                "{e}; a {} deployment may already have been created, so this is not retried: \
                 check it before deploying again",
                target.platform()
            ))
        } else {
            e
        });
    }
    let total: u64 = files.iter().map(|f| f.source.size).sum();
    report.reused_bytes = total.saturating_sub(report.uploaded_bytes);
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(report)
}

/// Uploads `items` (indexes into `files`) with `put`, counting bytes and
/// reporting progress.
fn upload(
    store: &Store,
    files: &[SiteFile],
    items: &[usize],
    report: &mut HostingReport,
    put: impl Fn(&SiteFile, Vec<u8>) -> Result<()> + Sync,
) -> Result<()> {
    let total: u64 = items.iter().map(|&i| files[i].source.size).sum();
    store.control().begin(Phase::Send, total);
    let sent = AtomicU64::new(0);
    parallel(store, items, |&i| {
        let mut first = Some(files[i].source.read(store)?);
        let n = first.as_ref().map_or(0, |d| d.len() as u64);
        // A retry reads the file again rather than keeping a copy.
        store.control().retry_request(|| {
            let data = match first.take() {
                Some(d) => d,
                None => files[i].source.read(store)?,
            };
            put(&files[i], data)
        })?;
        sent.fetch_add(n, Ordering::Relaxed);
        store.control().advance(n)
    })?;
    report.uploaded_files += items.len() as u64;
    report.uploaded_bytes += sent.into_inner();
    Ok(())
}

fn encode_path(path: &str) -> String {
    use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
    const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'_').remove(b'.').remove(b'~');
    path.split('/').map(|s| utf8_percent_encode(s, SEGMENT).to_string()).collect::<Vec<_>>().join("/")
}

fn netlify(
    store: &Store,
    api: &Api,
    token: &str,
    site: &str,
    files: &[SiteFile],
    opts: &HostingOptions,
    report: &mut HostingReport,
) -> Result<()> {
    if let Some(f) = files.iter().find(|f| f.path.contains(['#', '?'])) {
        return Err(Error::InvalidPath { path: f.path.clone(), reason: "Netlify paths cannot contain # or ?".into() });
    }
    let shas = digests(store, files, |_, data| sha1_hex(data))?;
    let manifest: serde_json::Map<String, Value> =
        files.iter().zip(&shas).map(|(f, s)| (format!("/{}", f.path), Value::from(s.clone()))).collect();
    let mut body = json!({"files": manifest, "async": true, "draft": opts.preview});
    if let Some(b) = &opts.branch {
        body["branch"] = b.clone().into();
    }
    report.creating = true;
    let created = api.ok("POST", &format!("/sites/{site}/deploys"), token, Body::Json(body))?;
    let id = created["id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
        .ok_or_else(|| Error::Protocol("netlify: the deploy has no valid id".into()))?
        .to_string();
    report.deployment = id.clone();
    let state_of = |d: &Value| -> Result<Option<Value>> {
        match d["state"].as_str().unwrap_or("") {
            "error" => Err(Error::Protocol(format!(
                "netlify: deploy {id} failed: {}",
                d["error_message"].as_str().unwrap_or("no reason given")
            ))),
            _ => Ok(None),
        }
    };
    let poll = |states: &[&str]| -> Result<Value> {
        wait(opts, store, "the Netlify deploy", || {
            let d = api.ok("GET", &format!("/sites/{site}/deploys/{id}"), token, Body::None)?;
            state_of(&d)?;
            Ok(states.contains(&d["state"].as_str().unwrap_or("")).then_some(d))
        })
    };
    state_of(&created)?;
    let diffed = ["prepared", "uploading", "uploaded", "ready"];
    let deploy = if diffed.contains(&created["state"].as_str().unwrap_or("")) { created } else { poll(&diffed)? };
    let required: std::collections::HashSet<&str> =
        deploy["required"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let items: Vec<usize> = (0..files.len()).filter(|&i| required.contains(shas[i].as_str())).collect();
    upload(store, files, &items, report, |f, data| {
        api.ok(
            "PUT",
            &format!("/deploys/{id}/files/{}", encode_path(&f.path)),
            token,
            Body::Bytes("application/octet-stream", data),
        )
        .map(drop)
    })?;
    let ready = poll(&["ready"])?;
    let url = if opts.preview { &ready["deploy_ssl_url"] } else { &ready["ssl_url"] };
    report.url = url.as_str().or(ready["deploy_ssl_url"].as_str()).map(String::from);
    Ok(())
}

/// Vercel deployments are published through the Build Output API, so
/// Vercel serves the files as they are, without running a build.
#[allow(clippy::too_many_arguments)]
fn vercel(
    store: &Store,
    api: &Api,
    token: &str,
    team: Option<&str>,
    project: &str,
    files: &[SiteFile],
    opts: &HostingOptions,
    report: &mut HostingReport,
) -> Result<()> {
    let team_query = team.map(|t| format!("teamId={t}"));
    let query = |extra: &[&str]| {
        let parts: Vec<&str> = extra.iter().copied().chain(team_query.as_deref()).collect();
        if parts.is_empty() { String::new() } else { format!("?{}", parts.join("&")) }
    };
    let shas = digests(store, files, |_, data| sha1_hex(data))?;
    const CONFIG: &[u8] = b"{\"version\":3}\n";
    let config_sha = sha1_hex(CONFIG);
    let mut listed: Vec<Value> = files
        .iter()
        .zip(&shas)
        .map(|(f, s)| json!({"file": format!(".vercel/output/static/{}", f.path), "sha": s, "size": f.source.size}))
        .collect();
    listed.push(json!({"file": ".vercel/output/config.json", "sha": config_sha, "size": CONFIG.len()}));
    let mut body = json!({"name": project, "project": project, "files": listed});
    if !opts.preview {
        body["target"] = "production".into();
    }
    let created = {
        let mut attempt = 0;
        report.creating = true;
        loop {
            let reply = api.call(
                "POST",
                &format!("/v13/deployments{}", query(&["prebuilt=1"])),
                token,
                Body::Json(body.clone()),
            )?;
            let missing = (reply.status == 400 && reply.value["error"]["code"] == "missing_files")
                .then(|| reply.value["error"]["missing"].as_array().cloned().unwrap_or_default());
            let Some(missing) = missing else { break reply.ok()? };
            attempt += 1;
            if attempt > 3 {
                return Err(Error::Protocol("vercel: files were still missing after uploading them".into()));
            }
            let missing: std::collections::HashSet<&str> = missing.iter().filter_map(Value::as_str).collect();
            let put = |sha: &str, data: Vec<u8>| -> Result<()> {
                let n = data.len().to_string();
                let url = format!("{}/v2/files{}", api.base, query(&[]));
                let resp = api
                    .agent
                    .post(&url)
                    .header("Authorization", &format!("Bearer {token}"))
                    .header("Content-Type", "application/octet-stream")
                    .header("x-now-digest", sha)
                    .header("x-now-size", &n)
                    .send(&data[..])
                    .map_err(|e| call_error("vercel POST /v2/files", e))?;
                match resp.status().as_u16() {
                    200..=299 => Ok(()),
                    401 | 403 => Err(Error::Authentication("vercel POST /v2/files: access denied".into())),
                    s if s >= 500 || s == 429 || s == 408 => {
                        Err(Error::Transport(format!("vercel POST /v2/files: HTTP {s}")))
                    }
                    s => Err(Error::Protocol(format!("vercel POST /v2/files: HTTP {s}"))),
                }
            };
            // Each missing digest once, from the first file that has it.
            let mut seen = std::collections::HashSet::new();
            let items: Vec<usize> =
                (0..files.len()).filter(|&i| missing.contains(shas[i].as_str()) && seen.insert(&shas[i])).collect();
            upload(store, files, &items, report, |_, data| put(&sha1_hex(&data), data))?;
            if missing.contains(config_sha.as_str()) {
                put(&config_sha, CONFIG.to_vec())?;
            }
        }
    };
    let id = created["id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'))
        .ok_or_else(|| Error::Protocol("vercel: the deployment has no valid id".into()))?
        .to_string();
    report.deployment = id.clone();
    let ready = wait(opts, store, "the Vercel deployment", || {
        let d = api.ok("GET", &format!("/v13/deployments/{id}{}", query(&[])), token, Body::None)?;
        match d["readyState"].as_str().unwrap_or("") {
            "READY" => Ok(Some(d)),
            s @ ("ERROR" | "CANCELED") => Err(Error::Protocol(format!(
                "vercel: deployment {id} is {s}: {}",
                d["errorMessage"].as_str().unwrap_or("no reason given")
            ))),
            _ => Ok(None),
        }
    })?;
    report.url =
        ready["url"].as_str().map(|u| if u.starts_with("https://") { u.to_string() } else { format!("https://{u}") });
    Ok(())
}

fn multipart(parts: &[(&str, Option<&str>, &[u8])]) -> (String, Vec<u8>) {
    let mut rnd = [0u8; 12];
    let _ = getrandom::fill(&mut rnd);
    let boundary = format!("websnap-{}", hex(&rnd));
    let mut body = Vec::new();
    for (name, filename, data) in parts {
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes());
        if let Some(f) = filename {
            body.extend_from_slice(format!("; filename=\"{f}\"\r\nContent-Type: application/octet-stream").as_bytes());
        }
        body.extend_from_slice(b"\r\n\r\n");
        body.extend_from_slice(data);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

/// Cloudflare's API wraps results as `{success, errors, result}`.
fn cf_result(v: Value) -> Result<Value> {
    if v["success"] == false {
        return Err(Error::Protocol(format!(
            "cloudflare: {}",
            error_message(&v).unwrap_or_else(|| "request failed".into())
        )));
    }
    Ok(v["result"].clone())
}

#[allow(clippy::too_many_arguments)]
fn pages(
    store: &Store,
    api: &Api,
    token: &str,
    account: &str,
    project: &str,
    files: &[SiteFile],
    opts: &HostingOptions,
    report: &mut HostingReport,
) -> Result<()> {
    let project_path = format!("/accounts/{account}/pages/projects/{project}");
    // `_headers` and `_redirects` at the top are configuration, sent with the
    // deployment; the rest are assets. Functions need Wrangler's bundler.
    let mut config: Vec<(&str, &SiteFile)> = Vec::new();
    let mut assets: Vec<&SiteFile> = Vec::new();
    for f in files {
        let top = f.path.split('/').next().unwrap_or("");
        match f.path.as_str() {
            "_headers" | "_redirects" => config.push((f.path.as_str(), f)),
            "_worker.js" | "_routes.json" => {
                return Err(Error::Unsupported(format!(
                    "{}: Pages Functions are not published by websnap; deploy them with Wrangler",
                    f.path
                )));
            }
            _ if top == "functions" => {}
            _ if f.path.split('/').any(|s| s == ".DS_Store" || s == "node_modules" || s == ".git") => {}
            _ => assets.push(f),
        }
    }
    if let Some(f) = assets.iter().find(|f| f.source.size > PAGES_MAX_FILE) {
        return Err(Error::LimitExceeded(format!("{}: Cloudflare Pages accepts files up to 25 MiB", f.path)));
    }
    let owned: Vec<SiteFile> =
        assets.iter().map(|f| SiteFile { path: f.path.clone(), source: f.source.clone() }).collect();
    let hashes = digests(store, &owned, |f, data| pages_hash(&f.path, data))?;

    let jwt = std::sync::Mutex::new(String::new());
    let refresh = || -> Result<()> {
        let r = cf_result(api.ok("GET", &format!("{project_path}/upload-token"), token, Body::None)?)?;
        let t = r["jwt"].as_str().ok_or_else(|| Error::Protocol("cloudflare: no upload token".into()))?;
        *jwt.lock().unwrap() = t.to_string();
        Ok(())
    };
    // Upload tokens expire; one refresh per failed call.
    let with_jwt = |method: &str, path: &str, body: &Value| -> Result<Value> {
        let send = || {
            let t = jwt.lock().unwrap().clone();
            api.ok(method, path, &t, Body::Json(body.clone())).and_then(cf_result)
        };
        match send() {
            Err(Error::Authentication(_)) => {
                refresh()?;
                send()
            }
            r => r,
        }
    };
    refresh()?;
    let mut unique: Vec<String> = hashes.clone();
    unique.sort();
    unique.dedup();
    let missing = with_jwt("POST", "/pages/assets/check-missing", &json!({"hashes": unique}))?;
    let missing: std::collections::HashSet<String> =
        missing.as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let mut seen = std::collections::HashSet::new();
    let items: Vec<usize> =
        (0..owned.len()).filter(|&i| missing.contains(&hashes[i]) && seen.insert(hashes[i].clone())).collect();
    // Batches by size and count; each batch is one request.
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let (mut size, mut current) = (0u64, Vec::new());
    for &i in &items {
        let n = owned[i].source.size;
        if !current.is_empty() && (size + n > PAGES_BATCH_BYTES || current.len() >= PAGES_BATCH_FILES) {
            batches.push(std::mem::take(&mut current));
            size = 0;
        }
        size += n;
        current.push(i);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    let total: u64 = items.iter().map(|&i| owned[i].source.size).sum();
    store.control().begin(Phase::Send, total);
    let sent = AtomicU64::new(0);
    parallel(store, &batches, |batch| {
        let mut payload = Vec::with_capacity(batch.len());
        let mut n = 0u64;
        for &i in batch {
            let data = owned[i].source.read(store)?;
            n += data.len() as u64;
            let content_type = mime_guess::from_path(&owned[i].path).first_raw().unwrap_or("application/octet-stream");
            payload.push(json!({
                "key": hashes[i],
                "value": base64::engine::general_purpose::STANDARD.encode(&data),
                "metadata": {"contentType": content_type},
                "base64": true,
            }));
        }
        with_jwt("POST", "/pages/assets/upload", &Value::Array(payload))?;
        sent.fetch_add(n, Ordering::Relaxed);
        store.control().advance(n)
    })?;
    report.uploaded_files = items.len() as u64;
    report.uploaded_bytes = sent.into_inner();
    // Marks every asset as recently used; a failure only slows later uploads.
    let _ = with_jwt("POST", "/pages/assets/upsert-hashes", &json!({"hashes": unique}));

    let manifest: serde_json::Map<String, Value> =
        owned.iter().zip(&hashes).map(|(f, h)| (format!("/{}", f.path), Value::from(h.clone()))).collect();
    let manifest = Value::Object(manifest).to_string();
    let branch = opts.branch.clone().or_else(|| opts.preview.then(|| "preview".to_string()));
    let mut data: Vec<(String, Option<String>, Vec<u8>)> = vec![("manifest".into(), None, manifest.into_bytes())];
    if let Some(b) = &branch {
        data.push(("branch".into(), None, b.clone().into_bytes()));
    }
    for (name, f) in &config {
        data.push(((*name).into(), Some((*name).into()), f.source.read(store)?));
    }
    let parts: Vec<(&str, Option<&str>, &[u8])> =
        data.iter().map(|(n, f, d)| (n.as_str(), f.as_deref(), d.as_slice())).collect();
    let (boundary, body) = multipart(&parts);
    report.creating = true;
    let created =
        cf_result(api.ok("POST", &format!("{project_path}/deployments"), token, Body::Multipart(boundary, body))?)?;
    let id = created["id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .ok_or_else(|| Error::Protocol("cloudflare: the deployment has no valid id".into()))?
        .to_string();
    report.deployment = id.clone();
    let done = wait(opts, store, "the Cloudflare Pages deployment", || {
        let d = cf_result(api.ok("GET", &format!("{project_path}/deployments/{id}"), token, Body::None)?)?;
        let stage = &d["latest_stage"];
        match (stage["name"].as_str().unwrap_or(""), stage["status"].as_str().unwrap_or("")) {
            ("deploy", "success") => Ok(Some(d)),
            (name, s @ ("failure" | "canceled")) => {
                Err(Error::Protocol(format!("cloudflare: deployment {id} stage {name} ended with {s}")))
            }
            _ => Ok(None),
        }
    })?;
    report.url = done["url"].as_str().or(created["url"].as_str()).map(String::from);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destinations_parse() {
        assert!(
            matches!(Target::parse("netlify://my-site.netlify.app").unwrap(), Target::Netlify { site } if site == "my-site.netlify.app")
        );
        assert!(matches!(Target::parse("vercel://web").unwrap(), Target::Vercel { team: None, .. }));
        assert!(
            matches!(Target::parse("vercel://team_1/web").unwrap(), Target::Vercel { team: Some(t), .. } if t == "team_1")
        );
        assert!(matches!(Target::parse("cloudflare-pages://abc/site").unwrap(), Target::Pages { .. }));
        for bad in [
            "netlify://",
            "netlify://a/b",
            "netlify://a?x",
            "vercel://a/b/c",
            "cloudflare-pages://abc",
            "netlify://..",
            "netlify://a%2f",
        ] {
            assert!(Target::parse(bad).is_err(), "{bad}");
        }
        assert!(is_hosting("cloudflare-pages://a/b") && !is_hosting("s3://b"));
    }

    #[test]
    fn links_resolve_inside_the_snapshot() {
        assert_eq!(resolve_link(b"a/b", b"c").unwrap(), b"a/c");
        assert_eq!(resolve_link(b"a/b", b"../c/./d").unwrap(), b"c/d");
        assert!(resolve_link(b"a", b"../x").is_none());
        assert!(resolve_link(b"a", b"/etc/passwd").is_none());
    }

    #[test]
    fn digests_match_the_platforms() {
        // SHA-1 of "hello\n", as `sha1sum` prints it.
        assert_eq!(sha1_hex(b"hello\n"), "f572d396fae9206628714fb2ce00f72e94f2258f");
        // Computed independently from Wrangler's definition.
        assert_eq!(pages_hash("a/index.html", b"hello\n"), "051240d22ab9086ec5997a6d1ad35ec1");
        assert_eq!(pages_hash("LICENSE", b"<h1>x</h1>"), "7fd90af98cec7672c1abce33540f9c39");
        assert_eq!(pages_hash(".hidden", b"<h1>x</h1>"), "7fd90af98cec7672c1abce33540f9c39");
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(pages_hash("app.min.js", &all), "5acd0110bcd0a620251e5d9ef5dd6b02");
        assert_eq!(encode_path("a b/ü#.html"), "a%20b/%C3%BC%23.html");
    }
}
