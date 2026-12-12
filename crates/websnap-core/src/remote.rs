//! Destinations: resolving a user-supplied location to a local release root
//! or an SSH target, and the default store location.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::deploy::ReleaseRoot;
use crate::ssh::{SshOptions, SshSession, SshTarget};
use crate::store::{Access, StoreOptions};
use crate::sync::{self, ReceiveOptions, SendOptions, SyncReport};
use crate::{Error, ObjectId, Result, Store};

/// The store used when none is configured: `$WEBSNAP_STORE`, else the
/// platform's per-user cache directory.
pub fn default_store_dir() -> PathBuf {
    if let Some(s) = std::env::var_os("WEBSNAP_STORE") {
        return PathBuf::from(s);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(windows) {
        if let Some(d) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(d).join("websnap");
        }
    } else if cfg!(target_os = "macos") {
        if let Some(h) = home {
            return h.join("Library/Caches/websnap");
        }
    } else if let Some(d) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(d).join("websnap");
    } else if let Some(h) = home {
        return h.join(".cache/websnap");
    }
    PathBuf::from(".websnap")
}

/// Whether a location names an SSH release root (`ssh://host/path` or the
/// scp-like `host:path`) rather than a local directory. As with scp, a colon
/// counts only before the first slash, and a path that exists locally is
/// local (write `./a:b` for a new local directory with a colon).
pub fn is_ssh(dest: &str) -> bool {
    if dest.starts_with("ssh://") {
        return true;
    }
    !cfg!(windows)
        && !dest.contains("://")
        && !Path::new(dest).exists()
        && dest.split_once(':').is_some_and(|(host, _)| host.len() >= 2 && !host.contains('/'))
}

/// Sends a snapshot to a release root, optionally activating and naming it.
pub fn push_to(
    store: &Store,
    id: &ObjectId,
    dest: &str,
    send: &SendOptions,
    opts: &StoreOptions,
) -> Result<SyncReport> {
    #[cfg(feature = "http")]
    if crate::bucket::is_bucket(dest) {
        if send.activate {
            return Err(Error::InvalidArgument(
                "buckets have no current release to activate; publish a reference and pull it".into(),
            ));
        }
        let bucket = crate::bucket::open(dest, &crate::http::HttpOptions::from_env(false))?;
        return crate::bucket::publish(store, bucket.as_ref(), id, send.name.as_deref());
    }
    if is_ssh(dest) {
        let target = SshTarget::parse(dest)?;
        let (session, mut conn) = SshSession::connect(&target, &SshOptions::default())?;
        let res = sync::push(&mut conn, store, id, send.clone());
        session.finish(conn, res)
    } else {
        let root = Path::new(dest);
        std::fs::create_dir_all(root).map_err(|e| Error::Io {
            op: "create directory",
            path: root.into(),
            source: e,
        })?;
        let rr = ReleaseRoot::new(root);
        // The destination reports no progress of its own; cancelling the
        // sender ends the transfer.
        let dst = rr.open_store(Access::Shared, StoreOptions { control: Default::default(), ..opts.clone() })?;
        let ropts = ReceiveOptions { release_root: Some(root.to_path_buf()), ..Default::default() };
        sync::push_local(store, &dst, id, &ropts, send.clone())
    }
}

/// Fetches a snapshot (named by identity or prefix, or by a reference the
/// source holds) from a release root into `store`.
pub fn pull_from(
    store: &Store,
    source: &str,
    spec: &str,
    recv: &ReceiveOptions,
    opts: &StoreOptions,
) -> Result<SyncReport> {
    #[cfg(feature = "http")]
    if crate::bucket::is_bucket(source) {
        let bucket = crate::bucket::open(source, &crate::http::HttpOptions::from_env(false))?;
        let key = crate::bucket::descriptor_key(spec)?;
        let name = key.starts_with("refs/").then_some(spec);
        let policy =
            crate::sign::TrustPolicy { trusted: recv.trusted_keys.clone(), require_signature: recv.require_signature };
        return crate::bucket::fetch(store, bucket.as_ref(), &key, None, name, |d| {
            policy.enforce(&d.snapshot, &d.signatures).map(|_| ())
        });
    }
    if is_ssh(source) {
        let target = SshTarget::parse(source)?;
        let (session, mut conn) = SshSession::connect(&target, &SshOptions::default())?;
        let res = sync::pull(&mut conn, store, spec, recv);
        session.finish(conn, res)
    } else {
        let rr = ReleaseRoot::new(source);
        let src = rr.open_store(Access::Shared, StoreOptions { control: Default::default(), ..opts.clone() })?;
        let id = src.resolve(spec)?;
        sync::push_local(&src, store, &id, recv, false)
    }
}

/// The send options for pushing `spec`: when it is a reference name, the
/// destination gets the same reference.
pub fn send_options(store: &Store, spec: &str, id: &ObjectId, activate: bool) -> SendOptions {
    let name = store.get_ref(spec).ok().flatten().filter(|r| r == id).map(|_| spec.to_string());
    SendOptions { activate, name, ..Default::default() }
}

/// Retries transient transport failures with bounded exponential backoff and
/// jitter. Transfers resume, so a retry only sends what is still missing.
/// `on_retry` is told about each failure before the wait.
pub fn with_retries<T>(mut on_retry: impl FnMut(&Error, Duration, u32), mut f: impl FnMut() -> Result<T>) -> Result<T> {
    const ATTEMPTS: u32 = 4;
    let mut attempt = 1;
    loop {
        match f() {
            Err(e) if e.is_transient() && attempt < ATTEMPTS => {
                let mut j = [0u8; 1];
                let _ = getrandom::fill(&mut j);
                let delay = Duration::from_millis((500u64 << attempt) + j[0] as u64 * 2);
                on_retry(&e, delay, attempt + 1);
                std::thread::sleep(delay);
                attempt += 1;
            }
            r => return r,
        }
    }
}

/// Imports a published bundle, or a snapshot from a bucket descriptor URL
/// (`.../refs/<name>.snap.json`), over HTTPS, fetching only the objects the
/// store lacks. `expected`, when given, is an identity or prefix the bundle's
/// snapshot must match; `check` sees the descriptor before anything is
/// imported (for authenticity policy).
#[cfg(feature = "http")]
pub fn pull_http(
    store: &Store,
    url: &str,
    expected: Option<&str>,
    http: &crate::http::HttpOptions,
    check: impl Fn(&crate::Descriptor) -> Result<()>,
) -> Result<SyncReport> {
    if crate::bucket::is_descriptor_url(url) {
        let (bucket, key) = crate::bucket::open_descriptor_url(url, http)?;
        let name = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json"));
        return crate::bucket::fetch(store, bucket.as_ref(), &key, expected, name, check);
    }
    let start = std::time::Instant::now();
    let source = crate::http::HttpSource::new(url, http)?;
    let reader = crate::bundle::BundleReader::new(source, store.limits())?;
    let desc = reader.index.descriptor.clone();
    if let Some(s) = expected {
        let hex = s.trim_start_matches("b3:");
        if hex.len() < 8 || !desc.snapshot.to_hex().starts_with(hex) {
            return Err(Error::InvalidArgument(format!("bundle contains {}, not {s}", desc.snapshot)));
        }
    }
    check(&desc)?;
    let rep = reader.import(store)?;
    Ok(SyncReport {
        snapshot: desc.snapshot,
        artifact_bytes: desc.size,
        objects_sent: rep.objects,
        payload_bytes: rep.fetched_bytes,
        missing_bytes: rep.imported_bytes,
        reused_bytes: desc.size.saturating_sub(rep.imported_bytes),
        up_to_date: rep.objects == 0,
        elapsed_ms: start.elapsed().as_millis() as u64,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn tells_ssh_destinations_from_local_paths() {
        assert!(super::is_ssh("ssh://host/srv/app"));
        if !cfg!(windows) {
            assert!(super::is_ssh("deploy@host:/srv/app"));
            assert!(super::is_ssh("host:app"));
            for local in ["./new:dir", "dist/a:b", "/tmp/x:y", "c:dir"] {
                assert!(!super::is_ssh(local), "{local}");
            }
        }
    }
}
