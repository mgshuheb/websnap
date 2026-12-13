//! Update channels for applications that install part of themselves from
//! published snapshots: the web content of an Electron or Tauri app, a
//! plugin directory, a model.
//!
//! The publisher pushes signed snapshots to a bucket under a reference such
//! as `stable` (`websnap push app file:///out --name stable`, then uploads
//! the directory to any static host, or pushes to `s3://` directly). Each
//! installation keeps a [`ReleaseRoot`] in its own data directory and
//! follows the reference: an update fetches only the objects it lacks,
//! verifies them and the signature, builds the release beside the running
//! one and switches atomically. The application loads
//! [`Channel::current`] at start and falls back to the files it shipped
//! with while there is none.
//!
//! ```no_run
//! use websnap_core::channel::Channel;
//! use websnap_core::sign::TrustPolicy;
//!
//! let trust = TrustPolicy::from_specs(&["ed25519:0f3a...".into()], true)?;
//! let channel = Channel::open(
//!     "https://updates.example.com/app/refs/stable.snap.json",
//!     None,
//!     "/home/me/.local/share/app/updates",
//!     trust,
//! )?;
//! if let Some(update) = channel.update()? {
//!     println!("installed {}; it is used from the next start", update.snapshot);
//! }
//! let web_root = channel.current()?.map(|r| r.dir);
//! # Ok::<(), websnap_core::Error>(())
//! ```

use std::path::{Path, PathBuf};

use crate::bucket::{self, Bucket, ReleaseUpdate};
use crate::deploy::{ActivateReport, ReleaseRoot};
use crate::http::HttpOptions;
use crate::sign::TrustPolicy;
use crate::store::{Access, GcOptions, StoreOptions};
use crate::{Error, ObjectId, Result};

/// Release directories an installation keeps unless told otherwise: the
/// current one and the one before it, for rollback.
pub const DEFAULT_KEEP_RELEASES: usize = 2;

/// A release an installation has activated.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Release {
    pub snapshot: ObjectId,
    /// The release directory: load the application's files from here.
    pub dir: PathBuf,
}

/// An installation following a published reference.
pub struct Channel {
    bucket: Box<dyn Bucket>,
    key: String,
    expected: Option<String>,
    name: Option<String>,
    root: PathBuf,
    keep: usize,
    policy: TrustPolicy,
    store: StoreOptions,
    retry: bool,
}

impl Channel {
    /// Follows `source` into the release root `root`.
    ///
    /// `source` is a descriptor URL (`https://host/app/refs/stable.snap.json`)
    /// or a bucket (`s3://`, `gs://`, `azure://`, `file://`) together with a
    /// `reference` name. `trust` must name at least one key and require
    /// signatures: whoever can write the bucket could otherwise replace the
    /// application. A reference must also carry a release statement signed
    /// by a trusted key (`websnap push --sign`), so that an older release
    /// or another channel's cannot be served in its place.
    pub fn open(
        source: &str,
        reference: Option<&str>,
        root: impl Into<PathBuf>,
        trust: TrustPolicy,
    ) -> Result<Channel> {
        Channel::open_with(source, reference, root, trust, &HttpOptions::from_env(false))
    }

    /// [`Channel::open`] with explicit HTTP options (for example to permit
    /// `http://` against a local test server).
    pub fn open_with(
        source: &str,
        reference: Option<&str>,
        root: impl Into<PathBuf>,
        mut trust: TrustPolicy,
        http: &HttpOptions,
    ) -> Result<Channel> {
        trust.require_release = true;
        if trust.trusted.is_empty() || !trust.require_signature {
            return Err(Error::InvalidArgument(
                "an update channel needs trusted keys and required signatures; anyone who can write the bucket \
                 could otherwise change the application"
                    .into(),
            ));
        }
        let (bucket, key, expected, name) = if bucket::is_bucket(source) {
            let spec = reference.ok_or_else(|| {
                Error::InvalidArgument("following a bucket needs a reference name or snapshot identity".into())
            })?;
            let key = bucket::descriptor_key(spec)?;
            let name = key.starts_with("refs/").then(|| spec.to_string());
            (bucket::open(source, http)?, key, None, name)
        } else if bucket::is_descriptor_url(source) {
            let (b, key) = bucket::open_descriptor_url(source, http)?;
            let name = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json")).map(String::from);
            (b, key, reference.map(String::from), name)
        } else {
            return Err(Error::InvalidArgument(format!(
                "{source}: a channel follows a bucket (s3://, gs://, azure://, file://) or a descriptor URL \
                 (https://.../refs/NAME.snap.json)"
            )));
        };
        Ok(Channel {
            bucket,
            key,
            expected,
            name,
            root: root.into(),
            keep: DEFAULT_KEEP_RELEASES,
            policy: trust,
            store: StoreOptions::default(),
            retry: true,
        })
    }

    /// Release directories to keep, the current one included (at least 1).
    pub fn keep_releases(mut self, keep: usize) -> Channel {
        self.keep = keep.max(1);
        self
    }

    /// Store options for updates, for example a [`crate::control::Control`]
    /// to report progress and cancel.
    pub fn store_options(mut self, opts: StoreOptions) -> Channel {
        self.store = opts;
        self
    }

    /// Whether transient network failures are retried (default true).
    pub fn retry(mut self, retry: bool) -> Channel {
        self.retry = retry;
        self
    }

    fn release_root(&self) -> ReleaseRoot {
        ReleaseRoot::new(&self.root).with_keep_releases(self.keep)
    }

    fn attempt<T>(&self, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        if self.retry { crate::remote::with_retries(|_, _, _| {}, f) } else { f() }
    }

    /// The active release, if an update has been installed.
    pub fn current(&self) -> Result<Option<Release>> {
        let rr = self.release_root();
        Ok(rr.current()?.map(|snapshot| Release { snapshot, dir: rr.release_dir(&snapshot) }))
    }

    /// The snapshot the reference names, if it differs from the active one.
    /// Reads only the descriptor and checks its signature.
    pub fn check_for_update(&self) -> Result<Option<ObjectId>> {
        let rr = self.release_root();
        let u = self.attempt(|| {
            bucket::check_release(&rr, self.bucket.as_ref(), &self.key, self.expected.as_deref(), &self.policy)
        })?;
        Ok(u.changed.then_some(u.snapshot))
    }

    /// Installs and activates the snapshot the reference names, fetching
    /// only missing content, then removes content no kept release needs.
    /// Returns `None` when it is already active.
    pub fn update(&self) -> Result<Option<ReleaseUpdate>> {
        std::fs::create_dir_all(&self.root).map_err(Error::io("create directory", &self.root))?;
        let rr = self.release_root();
        let u = self.attempt(|| {
            let store = rr.open_store(Access::Shared, self.store.clone())?;
            bucket::update_release(
                &rr,
                &store,
                self.bucket.as_ref(),
                &self.key,
                self.expected.as_deref(),
                self.name.as_deref(),
                &self.policy,
            )
        })?;
        if !u.changed {
            return Ok(None);
        }
        let store = rr.open_store(Access::Exclusive, self.store.clone())?;
        store.gc(GcOptions { dry_run: false, keep_last: Some(self.keep) })?;
        Ok(Some(u))
    }

    /// Activates the release that was active before the current one.
    pub fn rollback(&self) -> Result<ActivateReport> {
        let rr = self.release_root();
        let store = rr.open_store(Access::Shared, self.store.clone())?;
        let prev = rr.previous(&store)?.ok_or_else(|| Error::SnapshotNotFound("no earlier release".into()))?;
        rr.activate(&store, &prev, false)
    }
}

/// Maps the path of a request URL (`/assets/app.js?v=2`) to a file in a
/// release directory, for an application's custom protocol handler.
///
/// The path is percent-decoded; `..`, `.`, backslashes, colons and NUL bytes
/// are refused, so a request cannot reach outside `dir`. A path ending in
/// `/` (or empty) names its `index.html`. Returns `None` when the request is
/// refused or names no regular file.
pub fn resolve_asset(dir: &Path, url_path: &str) -> Option<PathBuf> {
    let path = url_path.split(['?', '#']).next().unwrap_or("");
    let decoded = percent_decode(path)?;
    let mut out = dir.to_path_buf();
    let mut last = "";
    for part in decoded.split('/') {
        last = part;
        if part.is_empty() {
            continue;
        }
        if part == "." || part == ".." || part.contains(['\\', ':', '\0']) {
            return None;
        }
        out.push(part);
    }
    if last.is_empty() {
        out.push("index.html");
    }
    std::fs::metadata(&out).ok().filter(|m| m.is_file()).map(|_| out)
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_can_update_from_another_thread() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<Channel>();
    }

    #[test]
    fn assets_resolve_inside_the_release_only() {
        let dir = std::env::temp_dir().join(format!("websnap-assets-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("assets/a b")).unwrap();
        std::fs::write(dir.join("index.html"), "i").unwrap();
        std::fs::write(dir.join("assets/a b/app.js"), "a").unwrap();
        std::fs::write(dir.join("assets/index.html"), "x").unwrap();

        assert_eq!(resolve_asset(&dir, "/"), Some(dir.join("index.html")));
        assert_eq!(resolve_asset(&dir, ""), Some(dir.join("index.html")));
        assert_eq!(resolve_asset(&dir, "/assets/"), Some(dir.join("assets/index.html")));
        assert_eq!(resolve_asset(&dir, "/assets/a%20b/app.js?v=1#x"), Some(dir.join("assets/a b/app.js")));
        assert_eq!(resolve_asset(&dir, "//assets//a%20b/app.js"), Some(dir.join("assets/a b/app.js")));
        for bad in [
            "/../secret",
            "/assets/%2e%2e/%2e%2e/secret",
            "/assets/..%2F..%2Fsecret",
            "/assets\\..\\index.html",
            "/C:/Windows/win.ini",
            "/assets/%00",
            "/assets/%zz",
            "/assets",
            "/missing.js",
        ] {
            assert_eq!(resolve_asset(&dir, bad), None, "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn channels_require_signatures() {
        let none = TrustPolicy::from_specs(&[], false).unwrap();
        let e = Channel::open("file:///srv/updates", Some("stable"), "/tmp/x", none).err().unwrap();
        assert!(e.to_string().contains("trusted keys"), "{e}");
    }
}
