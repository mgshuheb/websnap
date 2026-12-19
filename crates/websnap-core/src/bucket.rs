//! Object storage: publishing snapshots to, and fetching them from, a bucket
//! laid out as described in `spec/bucket.md`.
//!
//! A bucket holds each blob under its own key, so publishing uploads only the
//! objects the bucket lacks and fetching downloads only the objects the local
//! store lacks. Supported buckets:
//!
//! - `s3://bucket/prefix`: Amazon S3 and S3-compatible stores (Cloudflare R2,
//!   MinIO, ...), signed with the standard `AWS_*` environment variables.
//! - `gs://bucket/prefix`: Google Cloud Storage through its S3-compatible
//!   XML API, with HMAC keys in the same variables or an OAuth 2.0 access
//!   token in `GOOGLE_OAUTH_ACCESS_TOKEN`.
//! - `azure://account/container/prefix`: Azure Blob Storage with a SAS token.
//! - `oci://registry/repository`: an OCI registry, each key an artifact
//!   ([`crate::oci`]).
//! - `file:///path`: a local directory, for example one to upload to a
//!   static host or CDN afterwards.
//! - `https://host/prefix/refs/<name>.snap.json`: read-only, any web server.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::codec::{self, Codec};
use crate::control::Phase;
use crate::deploy::{ActivateReport, ReleaseRoot};
use crate::http::{HttpOptions, call_error, redact};
use crate::release::{Admitted, Published, ReleaseOptions, ReleaseState};
use crate::sign::TrustPolicy;
use crate::store::{Compression, validate_ref_name};
use crate::sync::SyncReport;
use crate::{Descriptor, Error, Manifest, ObjectId, Result, Store};

pub(crate) const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const IMMUTABLE: &str = "public, max-age=31536000, immutable";
const MUTABLE: &str = "no-cache";
const DESCRIPTOR_LIMIT: u64 = 1 << 20;
/// Concurrent requests per transfer, unless `WEBSNAP_BUCKET_CONCURRENCY`
/// (1 to 64) says otherwise.
const CONCURRENCY: usize = 16;

fn concurrency() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("WEBSNAP_BUCKET_CONCURRENCY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .map_or(CONCURRENCY, |n| n.clamp(1, 64))
    })
}

/// Whether a key may change after it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mutability {
    Immutable,
    Mutable,
}

/// A key-value store holding a bucket layout.
pub trait Bucket: Send + Sync {
    /// Reads `key`, or `None` if it does not exist. Fails if the object is
    /// larger than `limit` bytes.
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>>;
    /// Writes `key`. `content_type` and the cache policy are advisory.
    fn put(&self, key: &str, body: &[u8], content_type: &str, mutability: Mutability) -> Result<()>;
    /// A description safe to print: no credentials.
    fn describe(&self) -> String;
    /// Fetches the content-addressed objects `wanted` (identity and length)
    /// of `snapshot`, handing each to `put` in the bucket encoding as it
    /// arrives. `put` checks what it is given and fails with
    /// [`Error::CorruptObject`] without storing anything if it is not the
    /// object; other errors end the fetch. The default asks for each object
    /// with [`Bucket::get`], several at a time.
    fn get_objects(
        &self,
        store: &Store,
        snapshot: &Descriptor,
        wanted: &[(ObjectId, u64)],
        put: &(dyn Fn(ObjectId, u64, Vec<u8>) -> Result<()> + Sync),
    ) -> Result<()> {
        let _ = snapshot;
        parallel(store, wanted, |&(id, len)| {
            let body = self.get(&object_key(&id), object_limit(len))?.ok_or(Error::MissingObject(id))?;
            put(id, len, body)
        })
    }
}

/// Whether `location` names a bucket that can be published to.
pub fn is_bucket(location: &str) -> bool {
    ["s3://", "gs://", "azure://", "oci://", "file://"].iter().any(|p| location.starts_with(p))
}

/// Whether `location` is the HTTPS URL of a bucket descriptor.
pub fn is_descriptor_url(location: &str) -> bool {
    (location.starts_with("https://") || location.starts_with("http://"))
        && location.split(['?', '#']).next().is_some_and(|p| p.ends_with(".snap.json"))
}

/// Opens a bucket named by an `s3://`, `gs://`, `azure://` or `file://`
/// location.
pub fn open(location: &str, http: &HttpOptions) -> Result<Box<dyn Bucket>> {
    if let Some(rest) = location.strip_prefix("s3://") {
        Ok(Box::new(S3Bucket::new(rest, None, http)?))
    } else if let Some(rest) = location.strip_prefix("gs://") {
        let mut b = S3Bucket::gcs(rest, http)?;
        // HMAC keys sign requests; without them, an OAuth access token (for
        // example from `gcloud auth print-access-token`) is sent as a bearer
        // token, which require_https has already limited to https endpoints
        // unless insecure transport was explicitly allowed.
        if b.credentials.is_none() {
            b.bearer = env("GOOGLE_OAUTH_ACCESS_TOKEN").map(|t| format!("Bearer {t}"));
        }
        Ok(Box::new(b))
    } else if let Some(rest) = location.strip_prefix("azure://") {
        Ok(Box::new(AzureBucket::new(rest, http)?))
    } else if let Some(rest) = location.strip_prefix("oci://") {
        Ok(Box::new(crate::oci::OciBucket::new(rest, http)?))
    } else if location.starts_with("file://") {
        Ok(Box::new(DirBucket::new(file_url_path(location)?)))
    } else {
        Err(Error::InvalidArgument(format!("{location} is not an s3://, gs://, azure://, oci:// or file:// location")))
    }
}

/// The local directory a `file://` location names. Only absolute paths on
/// this machine are accepted (`file:///srv/bucket`, `file:///C:/bucket`).
fn file_url_path(location: &str) -> Result<PathBuf> {
    let bad = || {
        Error::InvalidArgument(format!(
            "{location}: a file:// location is an absolute local path, such as file:///srv/updates"
        ))
    };
    let url = url::Url::parse(location).map_err(|_| bad())?;
    // A host would name a network share on Windows and nothing elsewhere.
    if url.query().is_some() || url.fragment().is_some() || url.host_str().is_some_and(|h| !h.is_empty()) {
        return Err(bad());
    }
    url.to_file_path().map_err(|()| bad())
}

/// Opens the bucket a descriptor URL belongs to and returns the
/// descriptor's key within it.
pub fn open_descriptor_url(url: &str, http: &HttpOptions) -> Result<(Box<dyn Bucket>, String)> {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    let path = path.split('#').next().unwrap_or(path);
    let cut = ["/refs/", "/snapshots/"].iter().filter_map(|m| path.rfind(m)).max().ok_or_else(|| {
        Error::InvalidArgument(format!(
            "{}: a bucket descriptor URL ends in /refs/<name>.snap.json or /snapshots/<id>.snap.json",
            redact(url)
        ))
    })?;
    let base = &path[..cut];
    let key = path[cut + 1..].to_string();
    Ok((Box::new(HttpBucket::new(base, query, http)?), key))
}

/// The descriptor key for a reference name or a full snapshot identity.
pub fn descriptor_key(spec: &str) -> Result<String> {
    let hex = spec.strip_prefix("b3:").unwrap_or(spec);
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(format!("snapshots/{}.snap.json", hex.to_ascii_lowercase()));
    }
    validate_ref_name(spec)?;
    Ok(format!("refs/{spec}.snap.json"))
}

pub(crate) fn object_key(id: &ObjectId) -> String {
    let hex = id.to_hex();
    format!("objects/{}/{hex}", &hex[..2])
}

pub(crate) fn manifest_key(id: &ObjectId) -> String {
    format!("manifests/{}", id.to_hex())
}

fn snapshot_key(id: &ObjectId) -> String {
    format!("snapshots/{}.snap.json", id.to_hex())
}

/// The bytes stored for content given in a store's representation: canonical
/// zstd frames as they are, raw content unless it could be mistaken for zstd.
fn object_body(codec: Codec, payload: &[u8], raw_len: u64, id: ObjectId) -> Result<Cow<'_, [u8]>> {
    match codec {
        Codec::Zstd => Ok(Cow::Borrowed(payload)),
        Codec::Raw if !payload.starts_with(&ZSTD_MAGIC) => Ok(Cow::Borrowed(payload)),
        Codec::Raw => Ok(Cow::Owned(codec::encode(Codec::Zstd, payload))),
        c => Ok(Cow::Owned(codec::encode(Codec::Zstd, &codec::decode(c, payload, raw_len as usize, id)?))),
    }
}

/// The largest object a blob of `raw_len` bytes may be stored as.
pub(crate) fn object_limit(raw_len: u64) -> u64 {
    raw_len + raw_len / 64 + 4096
}

/// Decodes a manifest object, bounded by the store's manifest limit, and
/// checks its identity.
fn decode_manifest(store: &Store, id: &ObjectId, body: &[u8]) -> Result<Vec<u8>> {
    let max = store.limits().max_manifest_bytes;
    let bytes = if body.starts_with(&ZSTD_MAGIC) {
        let size = codec::zstd_content_size(body).filter(|&s| s <= max).ok_or_else(|| Error::CorruptObject {
            id: *id,
            reason: "manifest frame size missing or too large".into(),
        })?;
        codec::decode(Codec::Zstd, body, size as usize, *id)?
    } else {
        body.to_vec()
    };
    if ObjectId::hash(crate::id::domain::MANIFEST, &bytes) != *id {
        return Err(Error::CorruptObject { id: *id, reason: "manifest does not match its identity".into() });
    }
    Ok(bytes)
}

/// Reads the descriptor at `key`. A descriptor stored under a snapshot
/// identity (`snapshots/<id>.snap.json`) must name that snapshot: anyone able
/// to write the bucket could otherwise serve a different snapshot, such as an
/// older signed release, to a pull by identity.
fn get_descriptor(bucket: &dyn Bucket, key: &str) -> Result<Option<Descriptor>> {
    let Some(desc) = bucket.get(key, DESCRIPTOR_LIMIT)?.map(|b| Descriptor::from_json(&b)).transpose()? else {
        return Ok(None);
    };
    if let Some(id) =
        key.strip_prefix("snapshots/").and_then(|k| k.strip_suffix(".snap.json")).and_then(ObjectId::from_hex)
        && desc.snapshot != id
    {
        return Err(Error::CorruptObject {
            id,
            reason: format!("{}/{key} describes snapshot {}", bucket.describe(), desc.snapshot),
        });
    }
    Ok(Some(desc))
}

/// Runs `f` over `items` on up to `WEBSNAP_BUCKET_CONCURRENCY` (default 16) threads, stopping at the
/// first error or cancellation.
fn parallel<T: Sync>(store: &Store, items: &[T], f: impl Fn(&T) -> Result<()> + Sync) -> Result<()> {
    let next = AtomicUsize::new(0);
    let failed: Mutex<Option<Error>> = Mutex::new(None);
    let threads = concurrency().min(items.len());
    std::thread::scope(|s| {
        for _ in 0..threads {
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

/// Uploads a snapshot and, with `name`, points the bucket's reference at it
/// with a release statement (signed by each of `release`'s keys) whose
/// sequence follows both the one the reference held and the last one this
/// store published there, so a stale read cannot reuse a number.
pub fn publish(
    store: &Store,
    bucket: &dyn Bucket,
    snapshot: &ObjectId,
    name: Option<&str>,
    release: &ReleaseOptions,
) -> Result<SyncReport> {
    let start = Instant::now();
    if let Some(n) = name {
        validate_ref_name(n)?;
    }
    let mut desc = store.get_descriptor(snapshot)?;
    desc.release = None;
    let prev = name.map(|n| get_descriptor(bucket, &format!("refs/{n}.snap.json"))).transpose()?.flatten();
    let manifest = store.get_manifest(&desc.manifest)?;
    let blobs = manifest.unique_blobs();
    let mut report = SyncReport { snapshot: *snapshot, artifact_bytes: desc.size, ..Default::default() };

    // A descriptor naming another snapshot is replaced, along with any
    // content it claimed was complete.
    let complete = match get_descriptor(bucket, &snapshot_key(snapshot)) {
        Ok(d) => d.is_some(),
        Err(Error::CorruptObject { .. }) => false,
        Err(e) => return Err(e),
    };
    let mut wanted: Vec<(ObjectId, u64)> = Vec::new();
    if !complete {
        let mut present = std::collections::HashSet::new();
        if let Some(prev) = &prev {
            let m = if store.has_manifest(&prev.manifest) {
                store.get_manifest(&prev.manifest)?
            } else {
                match bucket.get(&manifest_key(&prev.manifest), store.limits().max_manifest_bytes + 4096)? {
                    Some(body) => Manifest::decode(&decode_manifest(store, &prev.manifest, &body)?, store.limits())?,
                    None => Manifest { entries: Vec::new(), ..manifest.clone() },
                }
            };
            present.extend(m.unique_blobs().into_iter().map(|(id, _)| id));
        }
        wanted = blobs.iter().copied().filter(|(id, _)| !present.contains(id)).collect();
    }

    let sent_bytes = AtomicU64::new(0);
    store.control().begin(Phase::Send, wanted.iter().map(|(_, n)| n).sum());
    parallel(store, &wanted, |&(id, len)| {
        let (c, payload) = store.read_stored(&id)?;
        let body = object_body(c, &payload, len, id)?;
        let key = object_key(&id);
        store.control().retry_request(|| bucket.put(&key, &body, "application/octet-stream", Mutability::Immutable))?;
        sent_bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
        store.control().advance(len)
    })?;
    report.objects_sent = wanted.len() as u64;
    report.missing_bytes = wanted.iter().map(|(_, n)| n).sum();
    report.reused_bytes = desc.size.saturating_sub(report.missing_bytes);
    report.payload_bytes = sent_bytes.into_inner();

    let descriptor = desc.to_json();
    if !complete {
        let encoded = codec::encode(Codec::Zstd, &store.get_manifest_bytes(&desc.manifest)?);
        bucket.put(&manifest_key(&desc.manifest), &encoded, "application/octet-stream", Mutability::Immutable)?;
        report.manifest_bytes = encoded.len() as u64;
        bucket.put(&snapshot_key(snapshot), descriptor.as_bytes(), "application/json", Mutability::Immutable)?;
    }
    let mut sent = descriptor.len() as u64;
    if let Some(n) = name {
        let published = Published::in_store(store.root());
        let channel = format!("{}#{n}", bucket.describe());
        let read = prev.as_ref().and_then(|d| d.release.as_ref()).map_or(0, |r| r.sequence);
        let statement = crate::release::statement_after(snapshot, n, read.max(published.last(&channel)?), release)?;
        let sequence = statement.sequence;
        let reference = Descriptor { release: Some(statement), ..desc.clone() }.to_json();
        bucket.put(&format!("refs/{n}.snap.json"), reference.as_bytes(), "application/json", Mutability::Mutable)?;
        published.record(&channel, sequence)?;
        sent += reference.len() as u64;
    }
    report.up_to_date = complete;
    report.protocol_bytes = report.payload_bytes + report.manifest_bytes + sent;
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(report)
}

/// Adds signatures by `keys` to the release statement of the bucket
/// reference `name`, so that a threshold of release keys can sign one
/// statement. Existing signatures must be valid; the statement is otherwise
/// unchanged. Returns the statement as written.
///
/// Buckets have no compare-and-swap: if the publisher replaces the reference
/// at the same time, one of the two writes is lost and co-signing is
/// repeated on the new statement.
pub fn cosign(bucket: &dyn Bucket, name: &str, keys: &[&crate::sign::SecretKey]) -> Result<crate::release::Release> {
    validate_ref_name(name)?;
    let key = format!("refs/{name}.snap.json");
    let mut d =
        get_descriptor(bucket, &key)?.ok_or_else(|| Error::SnapshotNotFound(format!("{}/{key}", bucket.describe())))?;
    let r = d.release.as_mut().ok_or_else(|| {
        Error::InvalidArgument(format!("{key} has no release statement; publish it with push --name first"))
    })?;
    r.validate()?;
    if r.channel != name {
        return Err(Error::Signature(format!("{key} holds a statement for channel {}", r.channel)));
    }
    r.tally(&d.snapshot, &[], 1)?;
    for k in keys {
        r.sign(&d.snapshot, k);
    }
    r.validate()?;
    let out = r.clone();
    bucket.put(&key, d.to_json().as_bytes(), "application/json", Mutability::Mutable)?;
    Ok(out)
}

/// Publishes a trust root as `roots/<version>.root.json`. It must be signed
/// by its own root threshold and, past version 1, follow `previous` (or the
/// version the bucket holds). An existing different root of that version is
/// never replaced.
pub fn publish_root(bucket: &dyn Bucket, root: &crate::root::Root, previous: Option<&crate::root::Root>) -> Result<()> {
    use crate::root::Root;
    root.verify_self()?;
    if root.version > 1 {
        let held;
        let prev = match previous {
            Some(p) => p,
            None => {
                held = bucket.get(&Root::key(root.version - 1), 1 << 20)?.map(|b| Root::from_json(&b)).transpose()?;
                held.as_ref().ok_or_else(|| {
                    Error::InvalidArgument(format!(
                        "the bucket does not hold trust root version {}; pass it as the previous root",
                        root.version - 1
                    ))
                })?
            }
        };
        prev.verify_successor(root)?;
    }
    let key = Root::key(root.version);
    if let Some(b) = bucket.get(&key, 1 << 20)? {
        return match Root::from_json(&b) {
            Ok(existing) if existing.digest()? == root.digest()? => {
                // The same root, perhaps with other signatures: keep the
                // union so no signer is lost.
                let mut merged = existing;
                for s in &root.signatures {
                    if !merged.signatures.contains(s) {
                        merged.signatures.retain(|x| x.key != s.key);
                        merged.signatures.push(s.clone());
                    }
                }
                merged.verify_self()?;
                bucket.put(&key, merged.to_json().as_bytes(), "application/json", Mutability::Mutable)
            }
            _ => Err(Error::Conflict(format!(
                "{} already holds a different trust root version {}",
                bucket.describe(),
                root.version
            ))),
        };
    }
    bucket.put(&key, root.to_json().as_bytes(), "application/json", Mutability::Mutable)
}

/// Fetches the snapshot a bucket descriptor names into `store`. `expected`,
/// when given, is an identity or prefix the snapshot must match. With
/// `name`, the store's reference of that name is set.
///
/// `policy` is applied to the descriptor before anything else is fetched:
/// its signatures and, for a reference, its release statement (channel,
/// expiry, order, platform). A trusted release is recorded in the store so
/// that an older one is refused later.
pub fn fetch(
    store: &Store,
    bucket: &dyn Bucket,
    descriptor: &str,
    expected: Option<&str>,
    name: Option<&str>,
    policy: &TrustPolicy,
) -> Result<SyncReport> {
    let start = Instant::now();
    let (mut desc, admitted, state) = read_admitted(&store.root().join("state"), bucket, descriptor, expected, policy)?;
    desc.release = None;
    let mut report = SyncReport { snapshot: desc.snapshot, artifact_bytes: desc.size, ..Default::default() };

    store.begin_transfer(&desc.manifest)?;
    let result = (|| {
        let manifest = if store.has_manifest(&desc.manifest) {
            let m = store.get_manifest(&desc.manifest)?;
            desc.check_manifest(&m)?;
            m
        } else {
            let body = bucket
                .get(&manifest_key(&desc.manifest), store.limits().max_manifest_bytes + 4096)?
                .ok_or(Error::MissingObject(desc.manifest))?;
            report.manifest_bytes = body.len() as u64;
            store.put_manifest_for(&desc, &decode_manifest(store, &desc.manifest, &body)?)?
        };
        let wanted: Vec<(ObjectId, u64)> =
            manifest.unique_blobs().into_iter().filter(|(id, _)| !store.has_blob(id)).collect();
        let fetched = AtomicU64::new(0);
        store.control().begin(Phase::Receive, wanted.iter().map(|(_, n)| n).sum());
        bucket.get_objects(store, &desc, &wanted, &|id, len, body| {
            if body.starts_with(&ZSTD_MAGIC) {
                store.put_encoded_untrusted(&id, Codec::Zstd, &body, len)?;
            } else if body.len() as u64 != len {
                return Err(Error::CorruptObject { id, reason: "length differs from manifest".into() });
            } else {
                store.put_blob_untrusted(&id, &body, Compression::Auto)?;
            }
            fetched.fetch_add(body.len() as u64, Ordering::Relaxed);
            store.control().advance(len)
        })?;
        report.objects_sent = wanted.len() as u64;
        report.missing_bytes = wanted.iter().map(|(_, n)| n).sum();
        report.reused_bytes = desc.size.saturating_sub(report.missing_bytes);
        report.payload_bytes = fetched.into_inner();
        report.up_to_date = wanted.is_empty() && report.manifest_bytes == 0;
        store.commit()?;
        store.put_descriptor(&desc)?;
        if let Some(n) = name {
            store.set_ref(n, &desc.snapshot)?;
        }
        store.record_history(&desc.snapshot, "pull")
    })();
    // A failed fetch keeps its marker, so what arrived is kept for a retry
    // to resume (see Store::begin_transfer).
    result?;
    store.end_transfer(&desc.manifest)?;
    state.record(admitted)?;
    report.protocol_bytes = report.payload_bytes + report.manifest_bytes;
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok(report)
}

/// Reads a descriptor and applies `policy` to it, keeping receiver state in
/// the policy's state directory or else `default_state`. With a pinned trust
/// root, the bucket's root rotations are followed first and the newest
/// root's release role decides which keys, and how many, must sign.
fn read_admitted(
    default_state: &Path,
    bucket: &dyn Bucket,
    descriptor: &str,
    expected: Option<&str>,
    policy: &TrustPolicy,
) -> Result<(Descriptor, Option<Admitted>, ReleaseState)> {
    let dir = crate::release::state_dir(policy, default_state);
    let now = crate::release::now();
    let rooted;
    let policy = match &policy.root {
        Some(pinned) => {
            let root = crate::root::follow(bucket, pinned, &dir, now)?;
            rooted = policy.under_root(&root)?;
            &rooted
        }
        None => policy,
    };
    let state = ReleaseState::in_dir(&dir);
    let desc = get_descriptor(bucket, descriptor)?
        .ok_or_else(|| Error::SnapshotNotFound(format!("{}/{descriptor}", bucket.describe())))?;
    check_expected(&desc, descriptor, expected)?;
    policy.enforce_descriptor(&desc)?;
    let admitted = state.admit(policy, &bucket.describe(), descriptor, &desc, now)?;
    Ok((desc, admitted, state))
}

fn check_expected(desc: &Descriptor, key: &str, expected: Option<&str>) -> Result<()> {
    if let Some(s) = expected {
        let hex = s.trim_start_matches("b3:");
        if hex.len() < 8 || !desc.snapshot.to_hex().starts_with(hex) {
            return Err(Error::InvalidArgument(format!("{key} names {}, not {s}", desc.snapshot)));
        }
    }
    Ok(())
}

/// What [`update_release`] did.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ReleaseUpdate {
    /// The snapshot the release root serves afterwards.
    pub snapshot: ObjectId,
    /// False when the release root already served it: nothing was fetched,
    /// activated or recorded.
    pub changed: bool,
    pub fetched: Option<SyncReport>,
    pub activated: Option<ActivateReport>,
}

/// Reports the snapshot a bucket descriptor names and whether
/// [`update_release`] would change the release root, after applying
/// `policy` to the descriptor. Fetches only the descriptor and writes nothing.
pub fn check_release(
    root: &ReleaseRoot,
    bucket: &dyn Bucket,
    descriptor: &str,
    expected: Option<&str>,
    policy: &TrustPolicy,
) -> Result<ReleaseUpdate> {
    let (desc, ..) = read_admitted(&root.root().join("store").join("state"), bucket, descriptor, expected, policy)?;
    let changed = root.current()? != Some(desc.snapshot);
    Ok(ReleaseUpdate { snapshot: desc.snapshot, changed, fetched: None, activated: None })
}

/// Fails when `snapshot` is the release root's quarantined release.
fn refuse_quarantined(root: &ReleaseRoot, snapshot: &ObjectId) -> Result<()> {
    match root.quarantined()? {
        Some(q) if q.snapshot == *snapshot => Err(Error::Hook(format!(
            "{snapshot} is quarantined: its activation hooks failed ({}); publish another release, or release \
             the quarantine to try it again",
            q.reason
        ))),
        _ => Ok(()),
    }
}

/// Brings a release root up to the snapshot a bucket descriptor names: when
/// it differs from the current release, fetches only the objects the release
/// root's store lacks and activates it atomically. `policy` is applied to
/// every descriptor before anything is fetched or activated.
///
/// When the current release already matches, this costs one small GET and
/// writes nothing, so it can be called on a timer. A release whose
/// activation hooks fail is quarantined ([`ReleaseRoot::quarantined`]) and
/// refused, before anything is fetched, until the reference names another
/// release or the quarantine is released.
pub fn update_release(
    root: &ReleaseRoot,
    store: &Store,
    bucket: &dyn Bucket,
    descriptor: &str,
    expected: Option<&str>,
    name: Option<&str>,
    policy: &TrustPolicy,
) -> Result<ReleaseUpdate> {
    let (desc, ..) = read_admitted(&store.root().join("state"), bucket, descriptor, expected, policy)?;
    if root.current()? == Some(desc.snapshot) && store.has_snapshot(&desc.snapshot) {
        return Ok(ReleaseUpdate { snapshot: desc.snapshot, changed: false, fetched: None, activated: None });
    }
    refuse_quarantined(root, &desc.snapshot)?;
    // The reference may move between the two reads; whatever `fetch`
    // verified is what gets activated.
    let fetched = fetch(store, bucket, descriptor, expected, name, policy)?;
    refuse_quarantined(root, &fetched.snapshot)?;
    let activated = match root.activate(store, &fetched.snapshot, false) {
        Err(e) if e.kind() == crate::ErrorKind::Hook => {
            root.quarantine(&fetched.snapshot, &e.to_string())?;
            return Err(e);
        }
        Err(e) => return Err(e),
        Ok(a) => a,
    };
    if root.quarantined()?.is_some() {
        root.release_quarantine()?;
    }
    Ok(ReleaseUpdate { snapshot: fetched.snapshot, changed: true, fetched: Some(fetched), activated: Some(activated) })
}

fn join_key(prefix: &str, key: &str) -> String {
    if prefix.is_empty() { key.to_string() } else { format!("{prefix}/{key}") }
}

/// Splits `bucket/prefix` and normalizes the prefix.
fn split_location(rest: &str) -> Result<(String, String)> {
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (name, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    if name.is_empty() {
        return Err(Error::InvalidArgument("bucket name is missing".into()));
    }
    let prefix = prefix.trim_matches('/');
    check_key_chars(prefix)?;
    Ok((name.to_string(), prefix.to_string()))
}

/// Keys are kept to characters every store and URL accepts unescaped.
fn check_key_chars(key: &str) -> Result<()> {
    let ok = key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        && !key.split('/').any(|c| c == "." || c == "..");
    if ok { Ok(()) } else { Err(Error::InvalidArgument(format!("bucket prefix {key:?} must use [A-Za-z0-9._/-]"))) }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn require_https(url: &str, http: &HttpOptions) -> Result<()> {
    if url.starts_with("https://") || (http.allow_insecure && url.starts_with("http://")) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!(
            "{}: object storage requires https:// (plain http needs an explicit insecure opt-in)",
            redact(url)
        )))
    }
}

/// Sends a request and maps the response status. Returns the body of a
/// successful GET, `None` for 404.
fn send(
    agent: &ureq::Agent,
    display: &str,
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limit: u64,
) -> Result<Option<Vec<u8>>> {
    let resp = match (method, body) {
        ("PUT", Some(b)) => {
            let mut req = agent.put(url);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            req.send(b)
        }
        _ => {
            let mut req = agent.get(url);
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            req.call()
        }
    };
    let mut resp = resp.map_err(|e| call_error(display, e))?;
    read_reply(display, method, &mut resp, limit)
}

/// What a GET from a peer came back with.
pub(crate) enum PeerReply {
    Found(Vec<u8>),
    Missing,
    /// The peer is at its connection limit (HTTP 503) or asks for less
    /// (HTTP 429): worth asking again shortly, unlike a peer that is down.
    Busy,
    /// The connection was refused or reset at once. A peer that is not
    /// running answers so, but so does one whose queue of new connections
    /// is full (Windows refuses rather than delays them).
    Refused,
}

/// Status and body of a response, mapped to the bucket's results.
fn read_reply(
    display: &str,
    method: &str,
    resp: &mut ureq::http::Response<ureq::Body>,
    limit: u64,
) -> Result<Option<Vec<u8>>> {
    let status = resp.status().as_u16();
    match status {
        200..=299 => {}
        404 => {
            // A missing bucket or container, unlike a missing key, is an
            // error even for a read: nothing can be published or fetched.
            let text = resp.body_mut().with_config().limit(4096).read_to_string().unwrap_or_default();
            if names_missing_bucket(&text) {
                return Err(Error::Io {
                    op: "open bucket",
                    path: display.into(),
                    source: std::io::Error::new(std::io::ErrorKind::NotFound, "the bucket or container does not exist"),
                });
            }
            if method == "GET" {
                return Ok(None);
            }
            let detail: String = text.chars().filter(|c| !c.is_control()).take(300).collect();
            return Err(Error::Protocol(format!("{display}: unexpected HTTP 404 {detail}")));
        }
        401 | 403 => return Err(Error::Authentication(format!("{display}: access denied (HTTP {status})"))),
        s if s >= 500 || s == 429 || s == 408 => {
            return Err(Error::Transport(format!("{display}: server error HTTP {s}")));
        }
        s => {
            let text = resp.body_mut().with_config().limit(4096).read_to_string().unwrap_or_default();
            let detail: String = text.chars().filter(|c| !c.is_control()).take(300).collect();
            return Err(Error::Protocol(format!("{display}: unexpected HTTP {s} {detail}")));
        }
    }
    if method != "GET" {
        return Ok(None);
    }
    let data = resp.body_mut().with_config().limit(limit + 1).read_to_vec().map_err(|e| match e {
        ureq::Error::BodyExceedsLimit(_) => {
            Error::LimitExceeded(format!("{display}: object larger than {limit} bytes"))
        }
        e => Error::Transport(format!("{display}: reading body: {e}")),
    })?;
    if data.len() as u64 > limit {
        return Err(Error::LimitExceeded(format!("{display}: object larger than {limit} bytes")));
    }
    Ok(Some(data))
}

/// Whether an error body says the bucket itself is missing: `NoSuchBucket`
/// from S3, MinIO and Google Cloud Storage, `ContainerNotFound` from Azure.
fn names_missing_bucket(body: &str) -> bool {
    body.contains("<Code>NoSuchBucket</Code>") || body.contains("<Code>ContainerNotFound</Code>")
}

/// Amazon S3 and S3-compatible stores, with presigned requests.
pub struct S3Bucket {
    agent: ureq::Agent,
    bucket: rusty_s3::Bucket,
    credentials: Option<rusty_s3::Credentials>,
    /// `Authorization` header for Google Cloud Storage OAuth access tokens.
    bearer: Option<String>,
    prefix: String,
    display: String,
}

impl S3Bucket {
    /// `rest` is `bucket/prefix`. The endpoint comes from
    /// `AWS_ENDPOINT_URL_S3` or `AWS_ENDPOINT_URL`, else `default_endpoint`,
    /// else AWS in `AWS_REGION`. Credentials come from `AWS_ACCESS_KEY_ID`,
    /// `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`; without them requests
    /// are unsigned (public buckets).
    pub fn new(rest: &str, default_endpoint: Option<&str>, http: &HttpOptions) -> Result<S3Bucket> {
        let custom = env("AWS_ENDPOINT_URL_S3").or_else(|| env("AWS_ENDPOINT_URL"));
        let region = env("AWS_REGION").or_else(|| env("AWS_DEFAULT_REGION")).unwrap_or_else(|| {
            if custom.is_some() || default_endpoint.is_some() { "auto" } else { "us-east-1" }.into()
        });
        let aws = custom.is_none() && default_endpoint.is_none();
        let endpoint = custom
            .or_else(|| default_endpoint.map(String::from))
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        S3Bucket::at(rest, &endpoint, region, aws, "s3", http)
    }

    /// Google Cloud Storage through its S3-compatible API, at
    /// `storage.googleapis.com` or `WEBSNAP_GCS_ENDPOINT` (for an emulator).
    /// The AWS endpoint variables do not apply: they may name another
    /// service, which must not receive Google credentials.
    pub fn gcs(rest: &str, http: &HttpOptions) -> Result<S3Bucket> {
        let endpoint = env("WEBSNAP_GCS_ENDPOINT").unwrap_or_else(|| "https://storage.googleapis.com".into());
        S3Bucket::at(rest, &endpoint, "auto".into(), false, "gs", http)
    }

    fn at(rest: &str, endpoint: &str, region: String, aws: bool, scheme: &str, http: &HttpOptions) -> Result<S3Bucket> {
        let (name, prefix) = split_location(rest)?;
        require_https(endpoint, http)?;
        let url: url::Url = endpoint
            .parse()
            .map_err(|e| Error::InvalidArgument(format!("object storage endpoint {}: {e}", redact(endpoint))))?;
        // Virtual-hosted addressing on AWS (required for new buckets there),
        // path-style elsewhere, which every compatible store accepts.
        let style = if aws && !name.contains('.') { rusty_s3::UrlStyle::VirtualHost } else { rusty_s3::UrlStyle::Path };
        let bucket = rusty_s3::Bucket::new(url, style, name.clone(), region)
            .map_err(|e| Error::InvalidArgument(format!("bucket {name}: {e}")))?;
        let credentials = match (env("AWS_ACCESS_KEY_ID"), env("AWS_SECRET_ACCESS_KEY")) {
            (Some(k), Some(s)) => Some(match env("AWS_SESSION_TOKEN") {
                Some(t) => rusty_s3::Credentials::new_with_token(k, s, t),
                None => rusty_s3::Credentials::new(k, s),
            }),
            _ => None,
        };
        let display =
            if prefix.is_empty() { format!("{scheme}://{name}") } else { format!("{scheme}://{name}/{prefix}") };
        Ok(S3Bucket { agent: crate::http::agent(http), bucket, credentials, bearer: None, prefix, display })
    }
}

/// Presigned URLs need only live for the request they are made for.
const SIGNATURE_LIFETIME: Duration = Duration::from_secs(15 * 60);

impl Bucket for S3Bucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        use rusty_s3::S3Action;
        let shown = format!("{}/{key}", self.display);
        let key = join_key(&self.prefix, key);
        let url = self.bucket.get_object(self.credentials.as_ref(), &key).sign(SIGNATURE_LIFETIME);
        let auth = self.bearer.as_deref().map(|b| ("Authorization", b));
        send(&self.agent, &shown, "GET", url.as_str(), auth.as_slice(), None, limit)
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str, mutability: Mutability) -> Result<()> {
        use rusty_s3::S3Action;
        let shown = format!("{}/{key}", self.display);
        let key = join_key(&self.prefix, key);
        let url = self.bucket.put_object(self.credentials.as_ref(), &key).sign(SIGNATURE_LIFETIME);
        let cache = if mutability == Mutability::Immutable { IMMUTABLE } else { MUTABLE };
        let mut headers = vec![("Content-Type", content_type), ("Cache-Control", cache)];
        headers.extend(self.bearer.as_deref().map(|b| ("Authorization", b)));
        send(&self.agent, &shown, "PUT", url.as_str(), &headers, Some(body), 0).map(|_| ())
    }

    fn describe(&self) -> String {
        self.display.clone()
    }
}

/// Azure Blob Storage, authorized with a shared access signature.
pub struct AzureBucket {
    agent: ureq::Agent,
    base: String,
    sas: Option<String>,
    prefix: String,
    display: String,
}

impl AzureBucket {
    /// `rest` is `account/container/prefix`. The SAS token comes from
    /// `AZURE_STORAGE_SAS_TOKEN`; `AZURE_STORAGE_BLOB_ENDPOINT` overrides
    /// `https://<account>.blob.core.windows.net` (for example for Azurite).
    pub fn new(rest: &str, http: &HttpOptions) -> Result<AzureBucket> {
        let (account, rest) = rest
            .split_once('/')
            .ok_or_else(|| Error::InvalidArgument("azure:// locations are azure://account/container/prefix".into()))?;
        let (container, prefix) = split_location(rest)?;
        if account.is_empty() || !account.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err(Error::InvalidArgument(format!("storage account name {account:?} is invalid")));
        }
        let endpoint =
            env("AZURE_STORAGE_BLOB_ENDPOINT").unwrap_or_else(|| format!("https://{account}.blob.core.windows.net"));
        require_https(&endpoint, http)?;
        let base = format!("{}/{container}", endpoint.trim_end_matches('/'));
        let sas = env("AZURE_STORAGE_SAS_TOKEN").map(|s| s.trim_start_matches('?').to_string());
        let display = format!("azure://{account}/{container}{}{prefix}", if prefix.is_empty() { "" } else { "/" });
        Ok(AzureBucket { agent: crate::http::agent(http), base, sas, prefix, display })
    }

    fn url(&self, key: &str) -> String {
        let mut url = format!("{}/{key}", self.base);
        if let Some(s) = &self.sas {
            url.push('?');
            url.push_str(s);
        }
        url
    }
}

impl Bucket for AzureBucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let shown = format!("{}/{key}", self.display);
        let key = join_key(&self.prefix, key);
        let headers = [("x-ms-version", "2021-12-02")];
        send(&self.agent, &shown, "GET", &self.url(&key), &headers, None, limit)
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str, mutability: Mutability) -> Result<()> {
        let shown = format!("{}/{key}", self.display);
        let key = join_key(&self.prefix, key);
        let cache = if mutability == Mutability::Immutable { IMMUTABLE } else { MUTABLE };
        let headers = [
            ("x-ms-version", "2021-12-02"),
            ("x-ms-blob-type", "BlockBlob"),
            ("x-ms-blob-content-type", content_type),
            ("x-ms-blob-cache-control", cache),
        ];
        send(&self.agent, &shown, "PUT", &self.url(&key), &headers, Some(body), 0).map(|_| ())
    }

    fn describe(&self) -> String {
        self.display.clone()
    }
}

/// A bucket served by any web server: read-only.
pub struct HttpBucket {
    agent: ureq::Agent,
    base: String,
    query: Option<String>,
    auth: Option<String>,
    display: String,
}

impl HttpBucket {
    /// `base` is the bucket's URL; `query`, if any, is appended to every
    /// request (for example a signed-URL token). Credentials for an
    /// `Authorization` header come from `http`.
    pub fn new(base: &str, query: Option<&str>, http: &HttpOptions) -> Result<HttpBucket> {
        require_https(base, http)?;
        Ok(HttpBucket {
            agent: crate::http::agent(http),
            base: base.trim_end_matches('/').to_string(),
            query: query.map(String::from),
            auth: http.authorization.clone(),
            display: redact(base),
        })
    }
}

impl Bucket for HttpBucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let mut url = format!("{}/{key}", self.base);
        if let Some(q) = &self.query {
            url.push('?');
            url.push_str(q);
        }
        let auth = self.auth.as_deref().map(|a| [("Authorization", a)]);
        let headers: &[(&str, &str)] = auth.as_ref().map_or(&[], |h| &h[..]);
        send(&self.agent, &format!("{}/{key}", self.display), "GET", &url, headers, None, limit)
    }

    fn put(&self, _: &str, _: &[u8], _: &str, _: Mutability) -> Result<()> {
        Err(Error::Unsupported(format!(
            "{} is read-only over plain HTTP; publish with s3://, gs://, azure:// or file://",
            self.display
        )))
    }

    fn describe(&self) -> String {
        self.display.clone()
    }
}

impl HttpBucket {
    /// A GET that tells a busy server apart from a failing one, for peers.
    pub(crate) fn get_from_peer(&self, key: &str, limit: u64) -> Result<PeerReply> {
        let display = format!("{}/{key}", self.display);
        let mut req = self.agent.get(&format!("{}/{key}", self.base));
        if let Some(a) = &self.auth {
            req = req.header("Authorization", a);
        }
        let mut resp = match req.call() {
            Ok(r) => r,
            Err(ureq::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                return Ok(PeerReply::Refused);
            }
            Err(e) => return Err(call_error(&display, e)),
        };
        if matches!(resp.status().as_u16(), 503 | 429) {
            return Ok(PeerReply::Busy);
        }
        Ok(match read_reply(&display, "GET", &mut resp, limit)? {
            Some(b) => PeerReply::Found(b),
            None => PeerReply::Missing,
        })
    }
}

/// A bucket in a local directory, for example the document root of a web
/// server. Writes go through a temporary file and a rename.
pub struct DirBucket {
    root: PathBuf,
}

impl DirBucket {
    pub fn new(root: impl Into<PathBuf>) -> DirBucket {
        DirBucket { root: root.into() }
    }

    fn path(&self, key: &str) -> Result<PathBuf> {
        check_key_chars(key)?;
        Ok(self.root.join(key))
    }
}

impl Bucket for DirBucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let path = self.path(key)?;
        match std::fs::metadata(&path) {
            Ok(m) if m.len() > limit => {
                Err(Error::LimitExceeded(format!("{}: object larger than {limit} bytes", path.display())))
            }
            Ok(_) => std::fs::read(&path).map(Some).map_err(Error::io("read", &path)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read", &path)(e)),
        }
    }

    fn put(&self, key: &str, body: &[u8], _: &str, _: Mutability) -> Result<()> {
        let path = self.path(key)?;
        let dir = path.parent().unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
        let mut suffix = [0u8; 8];
        getrandom::fill(&mut suffix).map_err(|e| Error::Unsupported(format!("random: {e}")))?;
        let tmp = dir.join(format!(".tmp-{}", suffix.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        std::fs::write(&tmp, body).map_err(Error::io("write", &tmp))?;
        std::fs::rename(&tmp, &path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            Error::io("rename", &path)(e)
        })
    }

    fn describe(&self) -> String {
        self.root.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_bucket_is_not_found_for_reads_and_writes() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for c in listener.incoming() {
                let Ok(mut c) = c else { continue };
                let mut r = BufReader::new(c.try_clone().unwrap());
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                }
                let _ = std::io::copy(&mut std::io::Read::take(&mut r, len as u64), &mut std::io::sink());
                let body = "<?xml version=\"1.0\"?><Error><Code>NoSuchBucket</Code><Message>The specified bucket \
                            does not exist</Message></Error>";
                let _ = write!(
                    c,
                    "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        let http = HttpOptions { allow_insecure: true, authorization: None };
        let b = S3Bucket::at("missing/shop", &endpoint, "us-east-1".into(), false, "s3", &http).unwrap();
        for e in [
            b.get("refs/main.snap.json", 1 << 20).unwrap_err(),
            b.put("objects/aa/bb", b"x", "application/octet-stream", Mutability::Immutable).unwrap_err(),
        ] {
            assert_eq!(e.kind(), crate::ErrorKind::NotFound, "{e}");
            assert!(e.to_string().contains("does not exist") && !e.to_string().contains("<Code>"), "{e}");
        }
        assert!(names_missing_bucket("<Error><Code>ContainerNotFound</Code></Error>"));
        assert!(!names_missing_bucket("<Error><Code>NoSuchKey</Code></Error>"));
    }

    #[test]
    fn keys_and_locations() {
        let id = ObjectId::blob(b"x");
        let hex = id.to_hex();
        assert_eq!(object_key(&id), format!("objects/{}/{hex}", &hex[..2]));
        assert_eq!(descriptor_key("main").unwrap(), "refs/main.snap.json");
        assert_eq!(descriptor_key(&format!("b3:{hex}")).unwrap(), format!("snapshots/{hex}.snap.json"));
        assert!(descriptor_key("../x").is_err());
        assert_eq!(split_location("b/a/b/").unwrap(), ("b".into(), "a/b".into()));
        assert!(split_location("b/../x").is_err());
        assert!(split_location("b/a b").is_err());
        assert!(is_bucket("s3://b") && is_bucket("gs://b/p") && is_bucket("azure://a/c"));
        assert!(!is_bucket("https://x/y.snap"));
        assert!(is_bucket("file:///srv/b"));
        #[cfg(unix)]
        assert_eq!(file_url_path("file:///srv/my%20bucket").unwrap(), Path::new("/srv/my bucket"));
        #[cfg(windows)]
        assert_eq!(file_url_path("file:///C:/updates").unwrap(), Path::new("C:\\updates"));
        for bad in ["file://host/srv/b", "file://relative", "file:///srv/b?x=1"] {
            assert!(file_url_path(bad).is_err(), "{bad}");
        }
        assert!(is_descriptor_url("https://cdn.example.com/app/refs/main.snap.json?sig=1"));
        assert!(!is_descriptor_url("https://cdn.example.com/app.snap"));
    }

    #[test]
    fn descriptor_urls_name_their_bucket() {
        let http = HttpOptions::default();
        let (b, key) = open_descriptor_url("https://cdn.example.com/app/refs/main.snap.json?t=1", &http).unwrap();
        assert_eq!(key, "refs/main.snap.json");
        assert_eq!(b.describe(), "https://cdn.example.com/app");
        assert!(open_descriptor_url("https://cdn.example.com/app/main.snap.json", &http).is_err());
        assert!(open_descriptor_url("http://cdn.example.com/refs/main.snap.json", &http).is_err());
    }

    #[test]
    fn raw_content_that_looks_like_zstd_is_encoded() {
        let id = ObjectId::blob(b"");
        let plain = b"hello";
        assert!(matches!(object_body(Codec::Raw, plain, 5, id).unwrap(), Cow::Borrowed(_)));
        let tricky = [&ZSTD_MAGIC[..], b"not a frame"].concat();
        let body = object_body(Codec::Raw, &tricky, tricky.len() as u64, id).unwrap();
        assert!(body.starts_with(&ZSTD_MAGIC));
        assert_eq!(codec::decode(Codec::Zstd, &body, tricky.len(), id).unwrap(), tricky);
    }
}
