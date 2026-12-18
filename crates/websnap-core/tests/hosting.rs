#![cfg(feature = "http")]
//! Publishing to Netlify, Vercel and Cloudflare Pages, against a local server
//! that follows each platform's deploy API: content-addressed uploads, a
//! list of what is missing, then a deployment that names every file.

mod common;

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use common::*;
use serde_json::{Value, json};
use sha1::{Digest as _, Sha1};
use websnap_core::hosting::{self, HostingOptions};
use websnap_core::http::HttpOptions;
use websnap_core::{ErrorKind, PackOptions, create_snapshot};

const TOKEN: &str = "test-token";

#[derive(Default)]
struct Platform {
    /// Content the platform holds, by its digest.
    blobs: HashMap<String, Vec<u8>>,
    /// Bytes uploaded, and files.
    uploads: usize,
    /// The files of the most recent deployment: path to digest.
    live: BTreeMap<String, String>,
    deploys: Vec<Value>,
    /// Uploads to answer with HTTP 503 before accepting any.
    failing_uploads: usize,
    /// Netlify: required digests of the pending deploy.
    pending: Vec<String>,
    config: BTreeMap<String, Vec<u8>>,
}

#[derive(Default)]
struct Mock {
    netlify: Platform,
    vercel: Platform,
    pages: Platform,
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn sha1_hex(data: &[u8]) -> String {
    Sha1::digest(data).iter().map(|b| format!("{b:02x}")).collect()
}

fn decode(p: &str) -> String {
    let bytes = p.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            out.push(u8::from_str_radix(&p[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

/// The parts of a multipart/form-data body, by name.
fn multipart(content_type: &str, body: &[u8]) -> HashMap<String, Vec<u8>> {
    let boundary = format!("--{}", content_type.split("boundary=").nth(1).unwrap());
    let text = unsafe_latin1(body);
    let mut out = HashMap::new();
    for part in text.split(&boundary).skip(1) {
        if part.starts_with("--") {
            break;
        }
        let (head, data) = part.split_once("\r\n\r\n").unwrap();
        let name = head.split("name=\"").nth(1).unwrap().split('"').next().unwrap().to_string();
        let data = data.strip_suffix("\r\n").unwrap();
        out.insert(name, data.chars().map(|c| c as u8).collect());
    }
    out
}

/// Bytes as chars one to one, so binary parts survive splitting.
fn unsafe_latin1(b: &[u8]) -> String {
    b.iter().map(|&c| c as char).collect()
}

fn handle(mock: &Mutex<Mock>, r: Request) -> (u16, Value) {
    let auth = r.headers.get("authorization").cloned().unwrap_or_default();
    let mut m = mock.lock().unwrap();
    let json_body = || serde_json::from_slice::<Value>(&r.body).unwrap_or(Value::Null);
    let parts: Vec<&str> = r.path.trim_start_matches('/').split('/').collect();
    let denied = (401, json!({"message": "unauthorized"}));
    match parts.as_slice() {
        // Netlify
        ["netlify", ..] if auth != format!("Bearer {TOKEN}") => denied,
        ["netlify", "sites", "missing-site", "deploys"] => (404, json!({"message": "Not Found"})),
        ["netlify", "sites", "site1", "deploys"] if r.method == "POST" => {
            let b = json_body();
            assert_eq!(b["async"], true);
            let files: BTreeMap<String, String> = serde_json::from_value(b["files"].clone()).unwrap();
            let p = &mut m.netlify;
            let mut required: Vec<String> = files.values().filter(|s| !p.blobs.contains_key(*s)).cloned().collect();
            required.sort();
            required.dedup();
            p.pending = required;
            p.live = files;
            let id = format!("d{}", p.deploys.len() + 1);
            p.deploys.push(json!({"id": id, "draft": b["draft"], "branch": b["branch"]}));
            (200, json!({"id": id, "state": "preparing"}))
        }
        ["netlify", "sites", "site1", "deploys", id] => {
            let p = &m.netlify;
            let state = if p.pending.iter().all(|s| p.blobs.contains_key(s)) { "ready" } else { "prepared" };
            (
                200,
                json!({"id": id, "state": state, "required": p.pending,
                    "ssl_url": "https://site1.netlify.app", "deploy_ssl_url": format!("https://{id}--site1.netlify.app")}),
            )
        }
        ["netlify", "deploys", _, "files", ..] if r.method == "PUT" && m.netlify.failing_uploads > 0 => {
            m.netlify.failing_uploads -= 1;
            (503, json!({"message": "try again"}))
        }
        ["netlify", "deploys", _, "files", ..] if r.method == "PUT" => {
            let path = format!("/{}", decode(r.path.splitn(5, '/').nth(4).unwrap().split_once('/').unwrap().1));
            let p = &mut m.netlify;
            let sha = sha1_hex(&r.body);
            assert_eq!(p.live.get(&path), Some(&sha), "{path}");
            p.blobs.insert(sha, r.body);
            p.uploads += 1;
            (200, json!({"id": path}))
        }
        // Vercel
        ["vercel", ..] if auth != format!("Bearer {TOKEN}") => denied,
        ["vercel", "v2", "files"] => {
            assert_eq!(r.query, "teamId=team1");
            let sha = r.headers["x-now-digest"].clone();
            assert_eq!(sha1_hex(&r.body), sha);
            assert_eq!(r.headers["x-now-size"], r.body.len().to_string());
            m.vercel.blobs.insert(sha, r.body);
            m.vercel.uploads += 1;
            (200, json!({}))
        }
        ["vercel", "v13", "deployments"] if r.method == "POST" => {
            assert_eq!(r.query, "prebuilt=1&teamId=team1");
            let b = json_body();
            let p = &mut m.vercel;
            let files = b["files"].as_array().unwrap();
            let missing: Vec<String> = files
                .iter()
                .filter_map(|f| f["sha"].as_str())
                .filter(|s| !p.blobs.contains_key(*s))
                .map(String::from)
                .collect();
            if !missing.is_empty() {
                return (
                    400,
                    json!({"error": {"code": "missing_files", "message": "Missing files", "missing": missing}}),
                );
            }
            p.live = files
                .iter()
                .map(|f| (f["file"].as_str().unwrap().to_string(), f["sha"].as_str().unwrap().to_string()))
                .collect();
            let id = format!("dpl_{}", p.deploys.len() + 1);
            p.deploys.push(json!({"id": id, "target": b["target"], "name": b["name"]}));
            (200, json!({"id": id, "url": "web-abc.vercel.app", "readyState": "QUEUED"}))
        }
        ["vercel", "v13", "deployments", id] => {
            (200, json!({"id": id, "url": "web-abc.vercel.app", "readyState": "READY"}))
        }
        // Cloudflare Pages
        ["cf", "accounts", "acc", "pages", "projects", "site", "upload-token"] => {
            if auth != format!("Bearer {TOKEN}") {
                return (
                    403,
                    json!({"success": false, "errors": [{"code": 10000, "message": "Authentication error"}]}),
                );
            }
            (200, json!({"success": true, "errors": [], "result": {"jwt": "jwt-1"}}))
        }
        ["cf", "pages", "assets", op] => {
            assert_eq!(auth, "Bearer jwt-1");
            let p = &mut m.pages;
            match *op {
                "check-missing" => {
                    let hashes: Vec<String> = serde_json::from_value(json_body()["hashes"].clone()).unwrap();
                    let missing: Vec<String> = hashes.into_iter().filter(|h| !p.blobs.contains_key(h)).collect();
                    (200, json!({"success": true, "errors": [], "result": missing}))
                }
                "upload" => {
                    for item in json_body().as_array().unwrap() {
                        assert_eq!(item["base64"], true);
                        assert!(item["metadata"]["contentType"].is_string());
                        let data =
                            base64::engine::general_purpose::STANDARD.decode(item["value"].as_str().unwrap()).unwrap();
                        p.blobs.insert(item["key"].as_str().unwrap().to_string(), data);
                        p.uploads += 1;
                    }
                    (200, json!({"success": true, "errors": [], "result": null}))
                }
                _ => (200, json!({"success": true, "errors": [], "result": null})),
            }
        }
        ["cf", "accounts", "acc", "pages", "projects", "site", "deployments"] => {
            assert_eq!(auth, format!("Bearer {TOKEN}"));
            let form = multipart(&r.headers["content-type"], &r.body);
            let manifest: BTreeMap<String, String> = serde_json::from_slice(&form["manifest"]).unwrap();
            let p = &mut m.pages;
            for h in manifest.values() {
                assert!(p.blobs.contains_key(h), "deployment names an asset that was not uploaded");
            }
            p.live = manifest;
            p.config = form.iter().filter(|(k, _)| k.starts_with('_')).map(|(k, v)| (k.clone(), v.clone())).collect();
            let id = format!("dep-{}", p.deploys.len() + 1);
            let branch = form.get("branch").map(|b| String::from_utf8(b.clone()).unwrap());
            p.deploys.push(json!({"id": id, "branch": branch}));
            (200, json!({"success": true, "errors": [], "result": {"id": id, "url": "https://abc.site.pages.dev"}}))
        }
        ["cf", "accounts", "acc", "pages", "projects", "site", "deployments", id] => (
            200,
            json!({"success": true, "errors": [], "result": {"id": id, "url": "https://abc.site.pages.dev",
                "latest_stage": {"name": "deploy", "status": "success"}}}),
        ),
        _ => panic!("unexpected request {} {}", r.method, r.path),
    }
}

fn serve() -> (String, Arc<Mutex<Mock>>) {
    let mock = Arc::new(Mutex::new(Mock::default()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let state = mock.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let state = state.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let mut it = line.split_whitespace();
                let method = it.next().unwrap().to_string();
                let target = it.next().unwrap().to_string();
                let mut headers = HashMap::new();
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" {
                        break;
                    }
                    let (k, v) = h.split_once(':').unwrap();
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
                let len: usize = headers.get("content-length").map(|v| v.parse().unwrap()).unwrap_or(0);
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                let req = Request { method, path: path.into(), query: query.into(), headers, body };
                let (status, value) = handle(&state, req);
                let text = value.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            });
        }
    });
    (format!("http://{addr}"), mock)
}

fn options(api: String) -> HostingOptions {
    HostingOptions {
        http: HttpOptions { allow_insecure: true, authorization: None },
        token: Some(TOKEN.into()),
        api_url: Some(api),
        poll_interval: Duration::from_millis(5),
        timeout: Duration::from_secs(20),
        ..Default::default()
    }
}

fn site(root: &Path, version: u32) {
    sample_app(root, version);
    write(root, "docs/guide/index.html", b"<h1>Guide</h1>");
    write(root, "_headers", b"/*\n  X-Frame-Options: DENY\n");
    write(root, "café menu.html", b"<p>menu</p>");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("index.html", root.join("home.html")).unwrap();
        std::os::unix::fs::symlink("docs/guide", root.join("manual")).unwrap();
    }
}

/// Every file the site serves, symbolic links resolved.
fn expected(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    walk(root, root, &mut out);
    out
}

fn served(p: &Platform, strip: &str) -> BTreeMap<String, Vec<u8>> {
    p.live.iter().filter_map(|(path, d)| Some((path.strip_prefix(strip)?.to_string(), p.blobs[d].clone()))).collect()
}

#[test]
fn deploys_upload_only_what_each_platform_lacks() {
    let t = TempDir::new("hosting");
    let src = t.join("src");
    site(&src, 1);
    let store = store_at(&t.join("store"));
    let (m1, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let v1 = expected(&src);
    let (api, mock) = serve();

    let n = hosting::deploy(&store, &m1.snapshot_id(), "netlify://site1", &options(format!("{api}/netlify"))).unwrap();
    assert_eq!((n.platform, n.deployment.as_str(), n.files as usize), ("netlify", "d1", v1.len()));
    assert_eq!(n.url.as_deref(), Some("https://site1.netlify.app"));
    assert_eq!(n.uploaded_files as usize, v1.len());
    let vercel = |id| hosting::deploy(&store, &id, "vercel://team1/web", &options(format!("{api}/vercel")));
    let v = vercel(m1.snapshot_id()).unwrap();
    assert_eq!(v.url.as_deref(), Some("https://web-abc.vercel.app"));
    let pages = |id, o: &HostingOptions| hosting::deploy(&store, &id, "cloudflare-pages://acc/site", o);
    let c = pages(m1.snapshot_id(), &options(format!("{api}/cf"))).unwrap();
    assert_eq!((c.deployment.as_str(), c.url.as_deref()), ("dep-1", Some("https://abc.site.pages.dev")));
    {
        let m = mock.lock().unwrap();
        assert_eq!(served(&m.netlify, "/"), v1);
        assert_eq!(served(&m.vercel, ".vercel/output/static/"), v1);
        assert_eq!(m.vercel.blobs[&m.vercel.live[".vercel/output/config.json"]], b"{\"version\":3}\n");
        assert_eq!(m.vercel.deploys[0]["target"], "production");
        // Pages takes _headers with the deployment, not as an asset.
        let mut pages_files = served(&m.pages, "/");
        pages_files.insert("_headers".into(), m.pages.config["_headers"].clone());
        assert_eq!(pages_files, v1);
        #[cfg(unix)]
        {
            assert_eq!(m.netlify.live["/home.html"], m.netlify.live["/index.html"]);
            assert_eq!(m.netlify.live["/manual/index.html"], m.netlify.live["/docs/guide/index.html"]);
        }
    }

    // A new release changes one file: each platform receives that file only.
    site_v2(&src);
    let (m2, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let v2 = expected(&src);
    let before: Vec<usize> = {
        let m = mock.lock().unwrap();
        vec![m.netlify.uploads, m.vercel.uploads, m.pages.uploads]
    };
    let mut preview = options(format!("{api}/netlify"));
    preview.preview = true;
    preview.branch = Some("feature-x".into());
    let n2 = hosting::deploy(&store, &m2.snapshot_id(), "netlify://site1", &preview).unwrap();
    // Netlify takes every path of a missing digest; home.html links to index.html.
    let netlify_paths = if cfg!(unix) { 2 } else { 1 };
    assert_eq!((n2.uploaded_files, n2.url.as_deref()), (netlify_paths, Some("https://d2--site1.netlify.app")));
    assert!(n2.reused_bytes > 600_000);
    assert_eq!(vercel(m2.snapshot_id()).unwrap().uploaded_files, 1);
    let mut cf_preview = options(format!("{api}/cf"));
    cf_preview.preview = true;
    assert_eq!(pages(m2.snapshot_id(), &cf_preview).unwrap().uploaded_files, 1);
    let m = mock.lock().unwrap();
    assert_eq!(
        vec![m.netlify.uploads, m.vercel.uploads, m.pages.uploads],
        vec![before[0] + netlify_paths as usize, before[1] + 1, before[2] + 1]
    );
    assert_eq!(served(&m.netlify, "/"), v2);
    assert_eq!(served(&m.vercel, ".vercel/output/static/"), v2);
    assert_eq!((&m.netlify.deploys[1]["draft"], &m.netlify.deploys[1]["branch"]), (&json!(true), &json!("feature-x")));
    assert_eq!(m.pages.deploys[0]["branch"], Value::Null);
    assert_eq!(m.pages.deploys[1]["branch"], "preview");
}

fn site_v2(src: &Path) {
    write(src, "index.html", b"<!doctype html><title>v2</title>");
}

#[test]
fn deploys_fail_clearly() {
    let t = TempDir::new("hosting-errors");
    let src = t.join("src");
    write(&src, "index.html", b"<h1>hi</h1>");
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let id = m.snapshot_id();
    let (api, _mock) = serve();

    let mut bad_token = options(format!("{api}/netlify"));
    bad_token.token = Some("wrong".into());
    let e = hosting::deploy(&store, &id, "netlify://site1", &bad_token).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Authentication);
    assert!(!e.to_string().contains("wrong"), "the token must not appear in errors: {e}");

    let e = hosting::deploy(&store, &id, "netlify://missing-site", &options(format!("{api}/netlify"))).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidInput);

    // Plain http is refused unless allowed.
    let mut strict = options(format!("{api}/netlify"));
    strict.http.allow_insecure = false;
    assert_eq!(hosting::deploy(&store, &id, "netlify://site1", &strict).unwrap_err().kind(), ErrorKind::InvalidInput);

    let mut no_token = options(format!("{api}/netlify"));
    no_token.token = None;
    if std::env::var_os("NETLIFY_AUTH_TOKEN").is_none() {
        assert_eq!(
            hosting::deploy(&store, &id, "netlify://site1", &no_token).unwrap_err().kind(),
            ErrorKind::Authentication
        );
    }

    // Pages Functions need Wrangler.
    write(&src, "_worker.js", b"export default {}");
    let (m2, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let e = hosting::deploy(&store, &m2.snapshot_id(), "cloudflare-pages://acc/site", &options(format!("{api}/cf")))
        .unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported);

    for bad in ["netlify://", "vercel://a/b/c", "cloudflare-pages://only-account"] {
        assert_eq!(
            hosting::deploy(&store, &id, bad, &options(api.clone())).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }
}

#[test]
fn a_failed_upload_is_retried_alone_and_a_created_deploy_is_not_repeated() {
    let t = TempDir::new("hosting-retry");
    let src = t.join("src");
    site(&src, 1);
    let store = store_at(&t.join("store"));
    let id = create_snapshot(&store, &src, &PackOptions::default()).unwrap().0.snapshot_id();
    let (api, mock) = serve();
    let opts = options(format!("{api}/netlify"));

    // One upload refused: it is tried again on its own, in the same deploy.
    mock.lock().unwrap().netlify.failing_uploads = 1;
    hosting::deploy(&store, &id, "netlify://site1", &opts).unwrap();
    assert_eq!(mock.lock().unwrap().netlify.deploys.len(), 1);

    // Uploads keep failing after the deploy was created: the error says so
    // and is not one that callers retry, which would create another deploy.
    let mut m = mock.lock().unwrap();
    m.netlify = Default::default();
    m.netlify.failing_uploads = usize::MAX;
    drop(m);
    let e = hosting::deploy(&store, &id, "netlify://site1", &opts).unwrap_err();
    assert!(!e.is_transient(), "{e}");
    assert!(e.to_string().contains("may already have been created"), "{e}");
    let mut calls = 0;
    let r = websnap_core::remote::with_retries(
        |_, _, _| {},
        || {
            calls += 1;
            hosting::deploy(&store, &id, "netlify://site1", &opts)
        },
    );
    assert!(r.is_err());
    assert_eq!(calls, 1);
    assert_eq!(mock.lock().unwrap().netlify.deploys.len(), 2);
}
