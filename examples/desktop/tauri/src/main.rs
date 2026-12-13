//! A minimal Tauri app that serves its web content from a WebSnap release
//! through a custom `app://` protocol and follows a signed update channel.
//! It loads the active release (or the content it shipped with), then
//! installs an update, which takes effect at the next start.
//!
//! Configuration comes from the environment:
//!   WEBSNAP_CHANNEL      bucket (file://, s3://, ...) or descriptor URL
//!   WEBSNAP_REFERENCE    reference name in the bucket (default: stable)
//!   WEBSNAP_TRUSTED_KEY  ed25519:<hex> public key releases must be signed with
//!   WEBSNAP_DATA_DIR     optional: release root (default: the app data directory)
//!   WEBSNAP_REPORT       optional: write what happened as JSON and quit
//!   WEBSNAP_ROLLBACK=1   optional: activate the previous release instead

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use tauri::http::{Response, StatusCode, header::CONTENT_TYPE};
use tauri::webview::PageLoadEvent;
use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};
use websnap_core::channel::{Channel, resolve_asset};
use websnap_core::sign::TrustPolicy;

/// The page reports what it rendered by navigating here; the navigation is
/// intercepted and never loads.
const REPORT: &str = "app://localhost/__report";

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript",
        Some("css") => "text/css",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    }
}

fn open_channel(root: PathBuf) -> websnap_core::Result<Channel> {
    let source = env("WEBSNAP_CHANNEL").unwrap_or_default();
    let reference = env("WEBSNAP_REFERENCE").unwrap_or_else(|| "stable".into());
    let keys: Vec<String> = env("WEBSNAP_TRUSTED_KEY").into_iter().collect();
    let trust = TrustPolicy::from_specs(&keys, true)?;
    Channel::open(&source, Some(&reference), root, trust)
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let root = match env("WEBSNAP_DATA_DIR") {
                Some(dir) => PathBuf::from(dir),
                None => app.path().app_data_dir()?.join("updates"),
            };
            let channel = Arc::new(open_channel(root)?);
            // Resolved once: this process keeps serving the release it started with.
            // A packaged app would resolve its shipped content as a resource instead.
            let bundled = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("bundled");
            let dir = channel.current()?.map(|r| r.dir).unwrap_or(bundled);
            app.manage(Content(dir.clone()));

            let handle = app.handle().clone();
            let report_dir = dir.clone();
            WebviewWindowBuilder::new(app, "main", WebviewUrl::CustomProtocol("app://localhost/".parse()?))
                .visible(env("WEBSNAP_REPORT").is_none())
                .on_page_load(|webview, payload| {
                    if payload.event() == PageLoadEvent::Finished && env("WEBSNAP_REPORT").is_some() {
                        let js = format!(
                            "location.href = '{REPORT}?version=' + encodeURIComponent(document.getElementById('version').textContent) + '&script=' + encodeURIComponent(document.body.dataset.script || '')"
                        );
                        let _ = webview.eval(&js);
                    }
                })
                .on_navigation(move |url| {
                    if !url.as_str().starts_with(REPORT) {
                        return true;
                    }
                    let q: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
                    let shown = json!({ "version": q.get("version"), "script": q.get("script").filter(|s| !s.is_empty()) });
                    let (channel, handle, dir) = (channel.clone(), handle.clone(), report_dir.clone());
                    std::thread::spawn(move || {
                        let mut report = json!({ "dir": dir, "shown": shown });
                        let outcome = if env("WEBSNAP_ROLLBACK").as_deref() == Some("1") {
                            channel.rollback().map(|r| ("rollback", json!({ "snapshot": r.snapshot.to_string() })))
                        } else {
                            channel.update().map(|u| {
                                let u = u.map(|u| (u.snapshot.to_string(), u.fetched.map(|f| f.payload_bytes)));
                                ("update", json!({
                                    "changed": u.is_some(),
                                    "snapshot": u.as_ref().map(|u| &u.0),
                                    "fetchedBytes": u.and_then(|u| u.1),
                                }))
                            })
                        };
                        match outcome {
                            Ok((k, v)) => report[k] = v,
                            Err(e) => report["error"] = json!(e.to_string()),
                        }
                        if let Some(path) = env("WEBSNAP_REPORT") {
                            let _ = std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap_or_default());
                        }
                        handle.exit(0);
                    });
                    false
                })
                .build()?;
            Ok(())
        })
        .register_uri_scheme_protocol("app", |ctx, request| {
            let dir = &ctx.app_handle().state::<Content>().0;
            let Some(file) = resolve_asset(dir, request.uri().path()) else {
                return Response::builder().status(StatusCode::NOT_FOUND).body(Cow::Borrowed(&b""[..])).unwrap();
            };
            match std::fs::read(&file) {
                Ok(body) => Response::builder().header(CONTENT_TYPE, content_type(&file)).body(Cow::Owned(body)).unwrap(),
                Err(_) => Response::builder().status(StatusCode::NOT_FOUND).body(Cow::Borrowed(&b""[..])).unwrap(),
            }
        })
        .run(tauri::generate_context!())
        .expect("error while running the app");
}

/// The release directory this process serves.
struct Content(PathBuf);
