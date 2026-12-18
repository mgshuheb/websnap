//! Local content-addressed store.
//!
//! Layout (all paths relative to the store root):
//!
//! ```text
//! objects/ab/<62 hex>        blob stored raw
//! objects/ab/<62 hex>.zst    blob stored as a zstd frame
//! manifests/<64 hex>.zst     manifest, zstd-compressed canonical CBOR
//! snapshots/<64 hex>.snap.json  retained snapshot descriptors
//! refs/<name>                named references ("b3:<hex>\n")
//! pins/<64 hex>              pinned snapshots (empty files)
//! transfers/<64 hex>         manifests of incomplete transfers
//! leases/<64 hex>.<holder>   manifests protected until a time (unix
//!                            seconds), for content being served to peers
//! history.jsonl              append-only snapshot history
//! tmp/                       staging area for atomic publication
//! lock                       advisory lock: shared for normal operations,
//!                            exclusive for garbage collection
//! ```
//!
//! Objects are written to `tmp/` and renamed into place, so a reader never
//! observes a partially written object under its final name. Every read
//! verifies the BLAKE3 identity, so damaged objects are detected rather than
//! trusted.
//!
//! Durability is batched. A writer first creates a locked marker in
//! `sessions/`, writes objects without individual syncs, and before any
//! snapshot descriptor is published it makes all of them durable at once
//! (`syncfs` on Linux, per-file sync elsewhere) and removes the marker. If
//! the process dies first, the marker survives unlocked; the next process
//! to open the store re-verifies every object written since the marker was
//! created and removes damaged ones, so a crash cannot leave a corrupt
//! object that later operations would trust because it exists.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rayon::prelude::*;

use crate::codec::{self, Codec};
use crate::descriptor::Descriptor;
use crate::manifest::Manifest;
use crate::{Error, Limits, ObjectId, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Normal operation. Many shared holders may use a store concurrently.
    Shared,
    /// Required for garbage collection and snapshot removal.
    Exclusive,
}

/// How long the content of an interrupted transfer is kept for resuming.
pub const TRANSFER_RESUME_WINDOW: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone)]
pub struct StoreOptions {
    /// Sync object data and directories before publishing snapshots.
    pub durable: bool,
    /// Wait for the lock instead of failing when the store is busy.
    pub wait: bool,
    pub limits: Limits,
    /// Cancellation and progress for operations using this store.
    pub control: crate::control::Control,
}

impl Default for StoreOptions {
    fn default() -> Self {
        StoreOptions { durable: true, wait: true, limits: Limits::default(), control: Default::default() }
    }
}

pub struct Store {
    root: PathBuf,
    opts: StoreOptions,
    _lock: File,
    access: Access,
    session: std::sync::Mutex<Option<Session>>,
    /// Held shared by each object write from joining the session until its
    /// rename, and exclusively by [`Store::commit`], so that a commit never
    /// ends a session while one of its writes is still landing.
    writes: std::sync::RwLock<()>,
}

/// Objects written since the last durability point.
struct Session {
    marker: PathBuf,
    _file: File,
    #[cfg_attr(target_os = "linux", allow(dead_code))]
    pending: Vec<PathBuf>,
}

/// Where and how a blob is stored.
#[derive(Debug, Clone)]
pub struct StoredBlob {
    pub path: PathBuf,
    pub codec: Codec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// Decide per blob from a content sample.
    Auto,
    None,
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct GcReport {
    pub snapshots_removed: u64,
    pub objects_removed: u64,
    pub bytes_removed: u64,
    pub manifests_removed: u64,
    pub objects_retained: u64,
    pub temp_files_removed: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct GcOptions {
    /// Report what would be removed without removing anything.
    pub dry_run: bool,
    /// Keep only this many most recent unpinned, unreferenced snapshots.
    pub keep_last: Option<usize>,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct VerifyReport {
    pub objects_checked: u64,
    pub bytes_checked: u64,
    pub corrupt: Vec<ObjectId>,
    pub removed: u64,
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct StoreStats {
    pub snapshots: u64,
    pub objects: u64,
    pub stored_bytes: u64,
    pub manifests: u64,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct HistoryEntry {
    pub time: u64,
    pub snapshot: ObjectId,
    pub event: String,
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
static PID: std::sync::LazyLock<u32> = std::sync::LazyLock::new(std::process::id);

impl Drop for Store {
    fn drop(&mut self) {
        // Reach a durability point so the next open need not re-verify.
        let _ = self.commit();
    }
}

impl Store {
    pub fn open(root: impl Into<PathBuf>) -> Result<Store> {
        Self::open_with(root, Access::Shared, StoreOptions::default())
    }

    pub fn open_with(root: impl Into<PathBuf>, access: Access, opts: StoreOptions) -> Result<Store> {
        let root = root.into();
        for d in ["objects", "manifests", "snapshots", "refs", "pins", "transfers", "leases", "tmp", "sessions"] {
            let p = root.join(d);
            fs::create_dir_all(&p).map_err(Error::io("create directory", &p))?;
        }
        let lock_path = root.join("lock");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(Error::io("open", &lock_path))?;
        let busy = || Error::Conflict(format!("store {} is in use by another operation", root.display()));
        // Shared openers pass through a gate that an exclusive opener holds
        // while it waits, so a steady stream of short shared uses (a busy
        // peer server, say) cannot keep it waiting for ever.
        let gate_path = root.join("lock.gate");
        let gate = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&gate_path)
            .map_err(Error::io("open", &gate_path))?;
        match (access, opts.wait) {
            (Access::Shared, true) => {
                gate.lock_shared().map_err(Error::io("lock", &gate_path))?;
                lock.lock_shared().map_err(Error::io("lock", &lock_path))?;
            }
            (Access::Exclusive, true) => exclusive(&gate, &lock).map_err(Error::io("lock", &lock_path))?,
            (Access::Shared, false) => {
                gate.try_lock_shared().map_err(|_| busy())?;
                lock.try_lock_shared().map_err(|_| busy())?;
            }
            (Access::Exclusive, false) => lock.try_lock().map_err(|_| busy())?,
        }
        drop(gate);
        let store = Store {
            root,
            opts,
            _lock: lock,
            access,
            session: std::sync::Mutex::new(None),
            writes: std::sync::RwLock::new(()),
        };
        store.recover_sessions()?;
        Ok(store)
    }

    /// Re-verifies objects written by sessions that ended without reaching a
    /// durability point (see the module documentation).
    fn recover_sessions(&self) -> Result<()> {
        let dir = self.root.join("sessions");
        for e in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
            let path = e.map_err(Error::io("read directory", &dir))?.path();
            let Ok(f) = OpenOptions::new().write(true).open(&path) else {
                continue;
            };
            if f.try_lock().is_err() {
                continue; // a live session in another process
            }
            let since = f
                .metadata()
                .and_then(|m| m.modified())
                .map(|t| t - std::time::Duration::from_secs(2))
                .unwrap_or(UNIX_EPOCH);
            let mut suspect = Vec::new();
            self.for_each_object(|id, p, _| {
                if fs::metadata(&p).and_then(|m| m.modified()).is_ok_and(|m| m >= since) {
                    suspect.push(id);
                }
            })?;
            for id in suspect {
                if self.get_blob(&id).is_err() {
                    self.remove_blob(&id)?;
                }
            }
            for m in list_hex_dir_suffix(&self.root.join("manifests"), ".zst")? {
                if self.get_manifest_bytes(&m).is_err() {
                    let p = self.manifest_path(&m);
                    fs::remove_file(&p).map_err(Error::io("remove", &p))?;
                }
            }
            drop(f);
            let _ = fs::remove_file(&path);
        }
        Ok(())
    }

    fn note_written(&self, path: &Path) -> Result<()> {
        if !self.opts.durable {
            return Ok(());
        }
        let mut s = self.session.lock().unwrap();
        if s.is_none() {
            let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let marker = self.root.join("sessions").join(format!("{}-{n}", std::process::id()));
            let file =
                OpenOptions::new().write(true).create_new(true).open(&marker).map_err(Error::io("create", &marker))?;
            file.lock().map_err(Error::io("lock", &marker))?;
            file.sync_all().map_err(Error::io("sync", &marker))?;
            sync_dir(&self.root.join("sessions"))?;
            *s = Some(Session { marker, _file: file, pending: Vec::new() });
        }
        #[cfg(not(target_os = "linux"))]
        s.as_mut().unwrap().pending.push(path.to_path_buf());
        let _ = path;
        Ok(())
    }

    /// Makes every object written so far durable. Called automatically
    /// before a snapshot descriptor is published.
    pub fn commit(&self) -> Result<()> {
        let _writes = self.writes.write().unwrap_or_else(|e| e.into_inner());
        let mut s = self.session.lock().unwrap();
        let Some(session) = s.take() else { return Ok(()) };
        if !sync_filesystem(&self.root)? {
            crate::par::install(|| {
                session
                    .pending
                    .par_iter()
                    // Windows flushes only handles opened with write access.
                    .try_for_each(|p| {
                        OpenOptions::new().write(true).open(p).and_then(|f| f.sync_all()).map_err(Error::io("sync", p))
                    })
            })?;
            let dirs: HashSet<PathBuf> =
                session.pending.iter().filter_map(|p| p.parent().map(Path::to_path_buf)).collect();
            crate::par::install(|| dirs.par_iter().try_for_each(|d| sync_dir(d)))?;
        }
        drop(session._file);
        let _ = fs::remove_file(&session.marker);
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn control(&self) -> &crate::control::Control {
        &self.opts.control
    }

    pub fn limits(&self) -> &Limits {
        &self.opts.limits
    }

    pub fn durable(&self) -> bool {
        self.opts.durable
    }

    fn blob_base(&self, id: &ObjectId) -> PathBuf {
        let hex = id.to_hex();
        self.root.join("objects").join(&hex[..2]).join(&hex[2..])
    }

    pub fn locate_blob(&self, id: &ObjectId) -> Option<StoredBlob> {
        let raw = self.blob_base(id);
        if raw.is_file() {
            return Some(StoredBlob { path: raw, codec: Codec::Raw });
        }
        let zst = raw.with_extension("zst");
        if zst.is_file() {
            return Some(StoredBlob { path: zst, codec: Codec::Zstd });
        }
        None
    }

    pub fn has_blob(&self, id: &ObjectId) -> bool {
        self.locate_blob(id).is_some()
    }

    /// Stores `data` under `id` unless already present. `id` must be the blob
    /// identity of `data`; callers that did not compute it themselves must use
    /// [`Store::put_blob_untrusted`]. Returns the number of bytes written.
    pub fn put_blob(&self, id: &ObjectId, data: &[u8], compression: Compression) -> Result<u64> {
        debug_assert_eq!(ObjectId::blob(data), *id);
        if self.has_blob(id) {
            return Ok(0);
        }
        if compression == Compression::Auto
            && let Some(enc) = codec::compress_if_worthwhile(data)
        {
            self.publish(&self.blob_base(id).with_extension("zst"), &enc)?;
            return Ok(enc.len() as u64);
        }
        self.publish(&self.blob_base(id), data)?;
        Ok(data.len() as u64)
    }

    /// Verifies and stores bytes received from an untrusted source.
    pub fn put_blob_untrusted(&self, id: &ObjectId, data: &[u8], compression: Compression) -> Result<u64> {
        if ObjectId::blob(data) != *id {
            return Err(Error::CorruptObject { id: *id, reason: "content does not match its identity".into() });
        }
        self.put_blob(id, data, compression)
    }

    /// Stores an already-encoded blob after decoding and verifying it. A zstd
    /// payload in canonical form is kept as received to avoid recompression;
    /// any other framing is re-encoded, since a stored object that decodes
    /// here but not on read would never be fetched again.
    pub fn put_encoded_untrusted(&self, id: &ObjectId, codec: Codec, payload: &[u8], raw_len: u64) -> Result<u64> {
        if raw_len > self.opts.limits.max_object_size {
            return Err(Error::LimitExceeded(format!(
                "object {id} declares {raw_len} bytes; limit is {}",
                self.opts.limits.max_object_size
            )));
        }
        let raw = codec::decode(codec, payload, raw_len as usize, *id)?;
        if ObjectId::blob(&raw) != *id {
            return Err(Error::CorruptObject { id: *id, reason: "content does not match its identity".into() });
        }
        if self.has_blob(id) {
            return Ok(0);
        }
        match codec {
            Codec::Zstd if payload.len() < raw.len() && codec::is_canonical_zstd(payload, raw_len) => {
                self.publish(&self.blob_base(id).with_extension("zst"), payload)?;
                Ok(payload.len() as u64)
            }
            _ => self.put_blob(id, &raw, Compression::Auto),
        }
    }

    /// Reads and verifies a blob.
    pub fn get_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        let loc = self.locate_blob(id).ok_or(Error::MissingObject(*id))?;
        let payload = self.read_limited(&loc.path)?;
        let data = match loc.codec {
            Codec::Raw => payload,
            c => {
                let size = codec::zstd_content_size(&payload).ok_or_else(|| Error::CorruptObject {
                    id: *id,
                    reason: "zstd frame does not declare its size".into(),
                })?;
                if size > self.opts.limits.max_object_size {
                    return Err(Error::CorruptObject {
                        id: *id,
                        reason: "declared size exceeds the object size limit".into(),
                    });
                }
                codec::decode(c, &payload, size as usize, *id)?
            }
        };
        if ObjectId::blob(&data) != *id {
            return Err(Error::CorruptObject { id: *id, reason: "stored content does not match its identity".into() });
        }
        Ok(data)
    }

    /// Returns the stored representation of a blob without decoding it.
    pub fn read_stored(&self, id: &ObjectId) -> Result<(Codec, Vec<u8>)> {
        let loc = self.locate_blob(id).ok_or(Error::MissingObject(*id))?;
        Ok((loc.codec, self.read_limited(&loc.path)?))
    }

    fn read_limited(&self, path: &Path) -> Result<Vec<u8>> {
        let f = File::open(path).map_err(Error::io("open", path))?;
        let limit = self.opts.limits.max_object_size + 1024;
        let hint = f.metadata().map_or(0, |m| m.len().min(limit) as usize);
        let mut buf = Vec::with_capacity(hint + 1);
        f.take(limit + 1).read_to_end(&mut buf).map_err(Error::io("read", path))?;
        if buf.len() as u64 > limit {
            return Err(Error::LimitExceeded(format!("{} exceeds the object size limit", path.display())));
        }
        Ok(buf)
    }

    /// Removes a blob, for example after it failed verification.
    pub fn remove_blob(&self, id: &ObjectId) -> Result<()> {
        while let Some(loc) = self.locate_blob(id) {
            fs::remove_file(&loc.path).map_err(Error::io("remove", &loc.path))?;
        }
        Ok(())
    }

    fn manifest_path(&self, id: &ObjectId) -> PathBuf {
        self.root.join("manifests").join(format!("{}.zst", id.to_hex()))
    }

    pub fn has_manifest(&self, id: &ObjectId) -> bool {
        self.manifest_path(id).is_file()
    }

    pub fn put_manifest(&self, manifest: &Manifest) -> Result<ObjectId> {
        let bytes = manifest.encode();
        let id = ObjectId::hash(crate::id::domain::MANIFEST, &bytes);
        self.put_manifest_bytes(&id, &bytes)?;
        Ok(id)
    }

    /// Stores canonical manifest bytes after validating them.
    /// Stores a received manifest only once it is known to describe the
    /// descriptor's snapshot, so content that fails that check is never kept.
    pub fn put_manifest_for(&self, desc: &crate::Descriptor, bytes: &[u8]) -> Result<Manifest> {
        if ObjectId::hash(crate::id::domain::MANIFEST, bytes) != desc.manifest {
            return Err(Error::CorruptObject {
                id: desc.manifest,
                reason: "manifest does not match its identity".into(),
            });
        }
        let manifest = Manifest::decode(bytes, &self.opts.limits)?;
        desc.check_manifest(&manifest)?;
        let path = self.manifest_path(&desc.manifest);
        if !path.is_file() {
            self.publish(&path, &codec::encode(Codec::Zstd, bytes))?;
        }
        Ok(manifest)
    }

    pub fn put_manifest_bytes(&self, id: &ObjectId, bytes: &[u8]) -> Result<Manifest> {
        if ObjectId::hash(crate::id::domain::MANIFEST, bytes) != *id {
            return Err(Error::CorruptObject { id: *id, reason: "manifest does not match its identity".into() });
        }
        let manifest = Manifest::decode(bytes, &self.opts.limits)?;
        let path = self.manifest_path(id);
        if !path.is_file() {
            self.publish(&path, &codec::encode(Codec::Zstd, bytes))?;
        }
        Ok(manifest)
    }

    pub fn get_manifest_bytes(&self, id: &ObjectId) -> Result<Vec<u8>> {
        let path = self.manifest_path(id);
        let payload = match fs::read(&path) {
            Ok(p) => p,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Error::MissingObject(*id)),
            Err(e) => return Err(Error::io("read", &path)(e)),
        };
        let size = codec::zstd_content_size(&payload)
            .filter(|&s| s <= self.opts.limits.max_manifest_bytes)
            .ok_or_else(|| Error::CorruptObject { id: *id, reason: "invalid stored manifest frame".into() })?;
        let bytes = codec::decode(Codec::Zstd, &payload, size as usize, *id)?;
        if ObjectId::hash(crate::id::domain::MANIFEST, &bytes) != *id {
            return Err(Error::CorruptObject { id: *id, reason: "stored manifest does not match its identity".into() });
        }
        Ok(bytes)
    }

    pub fn get_manifest(&self, id: &ObjectId) -> Result<Manifest> {
        Manifest::decode(&self.get_manifest_bytes(id)?, &self.opts.limits)
    }

    fn descriptor_path(&self, snapshot: &ObjectId) -> PathBuf {
        self.root.join("snapshots").join(format!("{}.snap.json", snapshot.to_hex()))
    }

    /// Retains a snapshot. The manifest must already be stored.
    pub fn put_descriptor(&self, d: &Descriptor) -> Result<()> {
        self.commit()?;
        let path = self.descriptor_path(&d.snapshot);
        self.publish_replace(&path, d.to_json().as_bytes())
    }

    pub fn get_descriptor(&self, snapshot: &ObjectId) -> Result<Descriptor> {
        let path = self.descriptor_path(snapshot);
        match fs::read(&path) {
            Ok(b) => Descriptor::from_json(&b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(Error::SnapshotNotFound(snapshot.to_string())),
            Err(e) => Err(Error::io("read", &path)(e)),
        }
    }

    pub fn has_snapshot(&self, snapshot: &ObjectId) -> bool {
        self.descriptor_path(snapshot).is_file()
    }

    pub fn list_snapshots(&self) -> Result<Vec<ObjectId>> {
        let dir = self.root.join("snapshots");
        let mut out = Vec::new();
        for e in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
            let e = e.map_err(Error::io("read directory", &dir))?;
            if let Some(id) =
                e.file_name().to_str().and_then(|n| n.strip_suffix(".snap.json")).and_then(ObjectId::from_hex)
            {
                out.push(id);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Stops retaining a snapshot. Its content is reclaimed by the next
    /// garbage collection unless another snapshot references it.
    pub fn remove_snapshot(&self, snapshot: &ObjectId) -> Result<()> {
        if self.is_pinned(snapshot) {
            return Err(Error::Conflict(format!("snapshot {snapshot} is pinned; unpin it first")));
        }
        let path = self.descriptor_path(snapshot);
        fs::remove_file(&path).map_err(Error::io("remove", &path))
    }

    /// Resolves a reference name, a full identity or an unambiguous hex
    /// prefix of at least 8 digits to a retained snapshot.
    pub fn resolve(&self, spec: &str) -> Result<ObjectId> {
        if let Ok(id) = spec.parse::<ObjectId>() {
            return Ok(id);
        }
        if let Some(id) = self.get_ref(spec)? {
            return Ok(id);
        }
        let prefix = spec.strip_prefix("b3:").unwrap_or(spec);
        if prefix.len() >= 8 && prefix.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            let matches: Vec<_> =
                self.list_snapshots()?.into_iter().filter(|id| id.to_hex().starts_with(prefix)).collect();
            match matches.len() {
                1 => return Ok(matches[0]),
                0 => {}
                _ => return Err(Error::InvalidArgument(format!("snapshot prefix {spec:?} is ambiguous"))),
            }
        }
        Err(Error::SnapshotNotFound(spec.to_string()))
    }

    pub fn set_ref(&self, name: &str, snapshot: &ObjectId) -> Result<()> {
        validate_ref_name(name)?;
        self.publish_replace(&self.root.join("refs").join(name), format!("{snapshot}\n").as_bytes())
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<ObjectId>> {
        if validate_ref_name(name).is_err() {
            return Ok(None);
        }
        let path = self.root.join("refs").join(name);
        match fs::read_to_string(&path) {
            Ok(s) => {
                s.trim().parse().map(Some).map_err(|_| Error::InvalidArgument(format!("reference {name} is malformed")))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read", &path)(e)),
        }
    }

    pub fn delete_ref(&self, name: &str) -> Result<()> {
        validate_ref_name(name)?;
        let path = self.root.join("refs").join(name);
        fs::remove_file(&path).map_err(Error::io("remove", &path))
    }

    pub fn list_refs(&self) -> Result<Vec<(String, ObjectId)>> {
        let dir = self.root.join("refs");
        let mut out = Vec::new();
        for e in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
            let e = e.map_err(Error::io("read directory", &dir))?;
            if let Some(name) = e.file_name().to_str()
                && let Some(id) = self.get_ref(name)?
            {
                out.push((name.to_string(), id));
            }
        }
        out.sort();
        Ok(out)
    }

    pub fn pin(&self, snapshot: &ObjectId) -> Result<()> {
        if !self.has_snapshot(snapshot) {
            return Err(Error::SnapshotNotFound(snapshot.to_string()));
        }
        self.publish_replace(&self.root.join("pins").join(snapshot.to_hex()), b"")
    }

    pub fn unpin(&self, snapshot: &ObjectId) -> Result<()> {
        let path = self.root.join("pins").join(snapshot.to_hex());
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", &path)(e)),
            _ => Ok(()),
        }
    }

    pub fn is_pinned(&self, snapshot: &ObjectId) -> bool {
        self.root.join("pins").join(snapshot.to_hex()).is_file()
    }

    fn pinned(&self) -> Result<HashSet<ObjectId>> {
        list_hex_dir(&self.root.join("pins"))
    }

    /// Records that a transfer of `manifest` is in progress, protecting the
    /// content received so far from garbage collection.
    pub fn begin_transfer(&self, manifest: &ObjectId) -> Result<()> {
        self.publish_replace(&self.root.join("transfers").join(manifest.to_hex()), b"")
    }

    /// Transfers whose marker was refreshed within [`TRANSFER_RESUME_WINDOW`].
    /// Older markers belong to transfers that were abandoned; they are removed
    /// so that repeated failed pushes cannot keep content alive for ever. The
    /// marker's age only decides how long resumable content is kept; it is
    /// never used to decide what content is.
    fn live_transfers(&self, dry_run: bool) -> Result<HashSet<ObjectId>> {
        let dir = self.root.join("transfers");
        let mut live = HashSet::new();
        for id in list_hex_dir(&dir)? {
            let path = dir.join(id.to_hex());
            let stale = fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > TRANSFER_RESUME_WINDOW);
            if stale {
                if !dry_run {
                    self.end_transfer(&id)?;
                }
            } else {
                live.insert(id);
            }
        }
        Ok(live)
    }

    /// Protects the content of `manifest` from garbage collection for
    /// `ttl` on behalf of `holder`, replacing that holder's earlier lease on
    /// it. Content stays protected while any holder's lease runs. Leases
    /// expire on their own, so a holder that stops renewing (or dies)
    /// cannot keep content alive. `holder` is lowercase letters, digits and
    /// `-`, at most 64 of them.
    pub fn lease(&self, manifest: &ObjectId, holder: &str, ttl: std::time::Duration) -> Result<()> {
        let until = now_secs().saturating_add(ttl.as_secs().max(1));
        self.publish_replace(&self.lease_path(manifest, holder)?, until.to_string().as_bytes())
    }

    /// Ends `holder`'s lease early; other holders' leases stay.
    pub fn release_lease(&self, manifest: &ObjectId, holder: &str) -> Result<()> {
        let path = self.lease_path(manifest, holder)?;
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", &path)(e)),
            _ => Ok(()),
        }
    }

    fn lease_path(&self, manifest: &ObjectId, holder: &str) -> Result<PathBuf> {
        let valid = !holder.is_empty()
            && holder.len() <= 64
            && holder.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !valid {
            return Err(Error::InvalidArgument(format!("invalid lease holder {holder:?}")));
        }
        Ok(self.root.join("leases").join(format!("{}.{holder}", manifest.to_hex())))
    }

    /// Manifests under an unexpired lease of any holder. Expired and
    /// unreadable leases are removed.
    fn live_leases(&self, dry_run: bool) -> Result<HashSet<ObjectId>> {
        let dir = self.root.join("leases");
        let now = now_secs();
        let mut live = HashSet::new();
        for e in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
            let e = e.map_err(Error::io("read directory", &dir))?;
            let name = e.file_name();
            let Some(id) = name.to_str().and_then(|n| ObjectId::from_hex(n.split('.').next().unwrap_or(n))) else {
                continue;
            };
            let until = fs::read_to_string(e.path()).ok().and_then(|s| s.trim().parse::<u64>().ok());
            match until {
                Some(t) if t > now => {
                    live.insert(id);
                }
                _ if dry_run => {}
                _ => match fs::remove_file(e.path()) {
                    Err(err) if err.kind() != io::ErrorKind::NotFound => {
                        return Err(Error::io("remove", &e.path())(err));
                    }
                    _ => {}
                },
            }
        }
        Ok(live)
    }

    pub fn end_transfer(&self, manifest: &ObjectId) -> Result<()> {
        let path = self.root.join("transfers").join(manifest.to_hex());
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(Error::io("remove", &path)(e)),
            _ => Ok(()),
        }
    }

    pub fn record_history(&self, snapshot: &ObjectId, event: &str) -> Result<()> {
        let entry = HistoryEntry { time: now_secs(), snapshot: *snapshot, event: event.to_string() };
        let mut line = serde_json::to_string(&entry).expect("history entry serializes");
        line.push('\n');
        let path = self.root.join("history.jsonl");
        let mut f = OpenOptions::new().create(true).append(true).open(&path).map_err(Error::io("open", &path))?;
        f.write_all(line.as_bytes()).map_err(Error::io("write", &path))
    }

    pub fn history(&self) -> Result<Vec<HistoryEntry>> {
        let path = self.root.join("history.jsonl");
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(Error::io("read", &path)(e)),
        };
        // A torn final line after a crash is ignored rather than fatal.
        Ok(text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect())
    }

    /// Writes `data` to `dest` atomically. If `dest` already exists the new
    /// copy is discarded: content-addressed files are immutable.
    fn publish(&self, dest: &Path, data: &[u8]) -> Result<()> {
        let _writes = self.writes.read().unwrap_or_else(|e| e.into_inner());
        self.note_written(dest)?;
        let tmp = self.write_temp(data, false)?;
        // The fan-out directory usually exists; create it only when needed.
        let mut placed = place_new(&tmp, dest);
        if let (Err(e), Some(parent)) = (&placed, dest.parent())
            && e.kind() == std::io::ErrorKind::NotFound
        {
            if let Err(e) = fs::create_dir_all(parent) {
                let _ = fs::remove_file(&tmp);
                return Err(Error::io("create directory", parent)(e));
            }
            placed = place_new(&tmp, dest);
        }
        match placed {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = fs::remove_file(&tmp);
                if e.kind() == std::io::ErrorKind::AlreadyExists { Ok(()) } else { Err(Error::io("rename", dest)(e)) }
            }
        }
    }

    /// Atomically replaces a mutable metadata file.
    fn publish_replace(&self, dest: &Path, data: &[u8]) -> Result<()> {
        let tmp = self.write_temp(data, self.opts.durable)?;
        fs::rename(&tmp, dest).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            Error::io("rename", dest)(e)
        })?;
        if self.opts.durable
            && let Some(parent) = dest.parent()
        {
            sync_dir(parent)?;
        }
        Ok(())
    }

    fn write_temp(&self, data: &[u8], sync: bool) -> Result<PathBuf> {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        let tmp = self.root.join("tmp").join(format!("{}-{n}-{nanos}", *PID));
        let mut f = OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(Error::io("create", &tmp))?;
        let res = f.write_all(data).and_then(|_| if sync { f.sync_data() } else { Ok(()) });
        if let Err(e) = res {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(Error::io("write", &tmp)(e));
        }
        Ok(tmp)
    }

    pub fn stats(&self) -> Result<StoreStats> {
        let mut s = StoreStats { snapshots: self.list_snapshots()?.len() as u64, ..Default::default() };
        self.for_each_object(|_, _, size| {
            s.objects += 1;
            s.stored_bytes += size;
        })?;
        s.manifests = list_hex_dir_suffix(&self.root.join("manifests"), ".zst")?.len() as u64;
        Ok(s)
    }

    fn for_each_object(&self, mut f: impl FnMut(ObjectId, PathBuf, u64)) -> Result<()> {
        let objects = self.root.join("objects");
        for fan in fs::read_dir(&objects).map_err(Error::io("read directory", &objects))? {
            let fan = fan.map_err(Error::io("read directory", &objects))?;
            let prefix = fan.file_name().to_string_lossy().into_owned();
            if prefix.len() != 2 {
                continue;
            }
            let dir = fan.path();
            for e in fs::read_dir(&dir).map_err(Error::io("read directory", &dir))? {
                let e = e.map_err(Error::io("read directory", &dir))?;
                let name = e.file_name().to_string_lossy().into_owned();
                let stem = name.strip_suffix(".zst").unwrap_or(&name);
                if let Some(id) = ObjectId::from_hex(&format!("{prefix}{stem}")) {
                    let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                    f(id, e.path(), size);
                }
            }
        }
        Ok(())
    }

    /// Verifies every stored blob and manifest. With `repair`, damaged
    /// objects are removed so that they can be fetched again from a trusted
    /// source.
    pub fn verify_all(&self, repair: bool) -> Result<VerifyReport> {
        let mut ids = Vec::new();
        self.for_each_object(|id, _, size| ids.push((id, size)))?;
        let results: Vec<(ObjectId, u64, bool)> =
            crate::par::install(|| ids.par_iter().map(|(id, size)| (*id, *size, self.get_blob(id).is_ok())).collect());
        let mut report = VerifyReport::default();
        for (id, size, ok) in results {
            report.objects_checked += 1;
            report.bytes_checked += size;
            if !ok {
                report.corrupt.push(id);
            }
        }
        for m in list_hex_dir_suffix(&self.root.join("manifests"), ".zst")? {
            report.objects_checked += 1;
            if self.get_manifest_bytes(&m).is_err() {
                report.corrupt.push(m);
                if repair {
                    let p = self.manifest_path(&m);
                    fs::remove_file(&p).map_err(Error::io("remove", &p))?;
                    report.removed += 1;
                }
            }
        }
        if repair {
            for id in &report.corrupt {
                if self.has_blob(id) {
                    self.remove_blob(id)?;
                    report.removed += 1;
                }
            }
        }
        Ok(report)
    }

    /// Removes unreferenced content. Requires exclusive access, so it cannot
    /// race with packing, transfers or restores using the same store.
    pub fn gc(&self, opts: GcOptions) -> Result<GcReport> {
        if self.access != Access::Exclusive {
            return Err(Error::InvalidArgument("garbage collection requires exclusive store access".into()));
        }
        let mut report = GcReport::default();
        let pinned = self.pinned()?;
        let referenced: HashSet<ObjectId> = self.list_refs()?.into_iter().map(|(_, id)| id).collect();
        let mut snapshots = self.list_snapshots()?;

        if let Some(keep) = opts.keep_last {
            // Snapshots that were activated come first, most recently activated
            // first, so that a release root keeps its current and previous
            // releases ahead of ones pulled but never activated (such as one
            // quarantined by a hook); then the rest, most recently used first.
            let mut last_seen: HashMap<ObjectId, u64> = HashMap::new();
            let mut last_activated: HashMap<ObjectId, u64> = HashMap::new();
            for (i, h) in self.history()?.into_iter().enumerate() {
                last_seen.insert(h.snapshot, i as u64 + 1);
                if h.event == "activate" {
                    last_activated.insert(h.snapshot, i as u64 + 1);
                }
            }
            let mut candidates: Vec<ObjectId> =
                snapshots.iter().copied().filter(|s| !pinned.contains(s) && !referenced.contains(s)).collect();
            candidates.sort_by_key(|s| {
                std::cmp::Reverse((last_activated.get(s).copied().unwrap_or(0), last_seen.get(s).copied().unwrap_or(0)))
            });
            for s in candidates.into_iter().skip(keep) {
                if !opts.dry_run {
                    let p = self.descriptor_path(&s);
                    fs::remove_file(&p).map_err(Error::io("remove", &p))?;
                }
                snapshots.retain(|x| *x != s);
                report.snapshots_removed += 1;
            }
        }

        let mut live_manifests: HashSet<ObjectId> = HashSet::new();
        for s in &snapshots {
            live_manifests.insert(self.get_descriptor(s)?.manifest);
        }
        // A transfer or lease may begin before its manifest arrives (and a
        // transfer killed then leaves its marker behind); it protects nothing
        // until the manifest is there.
        live_manifests.extend(self.live_transfers(opts.dry_run)?.into_iter().filter(|m| self.has_manifest(m)));
        live_manifests.extend(self.live_leases(opts.dry_run)?.into_iter().filter(|m| self.has_manifest(m)));

        let mut live_blobs: HashSet<ObjectId> = HashSet::new();
        for m in &live_manifests {
            match self.get_manifest(m) {
                Ok(manifest) => live_blobs.extend(manifest.unique_blobs().into_iter().map(|(id, _)| id)),
                // A retained snapshot whose manifest is missing or damaged keeps
                // nothing alive; refuse to continue rather than reclaim content
                // that a repaired manifest would need.
                Err(e) => {
                    return Err(Error::Conflict(format!(
                        "cannot read manifest {m} of a retained snapshot ({e}); run `websnap cache verify` first"
                    )));
                }
            }
        }

        let mut dead = Vec::new();
        self.for_each_object(|id, path, size| {
            if live_blobs.contains(&id) {
                report.objects_retained += 1;
            } else {
                dead.push(path);
                report.objects_removed += 1;
                report.bytes_removed += size;
            }
        })?;
        for m in list_hex_dir_suffix(&self.root.join("manifests"), ".zst")? {
            if !live_manifests.contains(&m) {
                report.manifests_removed += 1;
                dead.push(self.manifest_path(&m));
            }
        }
        let tmp = self.root.join("tmp");
        for e in fs::read_dir(&tmp).map_err(Error::io("read directory", &tmp))? {
            let e = e.map_err(Error::io("read directory", &tmp))?;
            report.temp_files_removed += 1;
            dead.push(e.path());
        }
        if !opts.dry_run {
            for p in dead {
                match fs::remove_file(&p) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(Error::io("remove", &p)(e)),
                    _ => {}
                }
            }
        }
        Ok(report)
    }
}

pub fn validate_ref_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidArgument(format!(
            "reference name {name:?} must be 1-128 characters of [A-Za-z0-9._-] and not start with '.'"
        )))
    }
}

fn list_hex_dir(dir: &Path) -> Result<HashSet<ObjectId>> {
    Ok(list_hex_dir_suffix(dir, "")?.into_iter().collect())
}

fn list_hex_dir_suffix(dir: &Path, suffix: &str) -> Result<Vec<ObjectId>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).map_err(Error::io("read directory", dir))? {
        let e = e.map_err(Error::io("read directory", dir))?;
        if let Some(id) = e.file_name().to_str().and_then(|n| n.strip_suffix(suffix)).and_then(ObjectId::from_hex) {
            out.push(id);
        }
    }
    Ok(out)
}

/// Takes `lock` exclusively, holding `gate` while waiting so that no new
/// shared user starts meanwhile. The gate is let go now and then, so that a
/// process waiting at it while holding a shared lock of its own cannot
/// deadlock with this one; it then only delays it.
fn exclusive(gate: &fs::File, lock: &fs::File) -> std::io::Result<()> {
    loop {
        gate.lock()?;
        let held_since = std::time::Instant::now();
        while held_since.elapsed() < std::time::Duration::from_secs(2) {
            match lock.try_lock() {
                Ok(()) => return gate.unlock(),
                Err(fs::TryLockError::WouldBlock) => std::thread::sleep(std::time::Duration::from_millis(20)),
                Err(fs::TryLockError::Error(e)) => {
                    let _ = gate.unlock();
                    return Err(e);
                }
            }
        }
        gate.unlock()?;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Moves `tmp` to `dest` unless `dest` exists, failing with `AlreadyExists`
/// then. A copy already in place may be durable where the new one is not
/// yet, so it is never replaced.
fn place_new(tmp: &Path, dest: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use rustix::fs::{CWD, RenameFlags, renameat_with};
        match renameat_with(CWD, tmp, CWD, dest, RenameFlags::NOREPLACE) {
            Ok(()) => return Ok(()),
            // Filesystems without RENAME_NOREPLACE fall through to a link.
            Err(e) if e == rustix::io::Errno::INVAL || e == rustix::io::Errno::NOSYS => {}
            Err(e) => return Err(e.into()),
        }
    }
    // A hard link never replaces its destination.
    match fs::hard_link(tmp, dest) {
        Ok(()) => fs::remove_file(tmp),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || e.kind() == std::io::ErrorKind::NotFound => Err(e),
        // No hard links here: check, then rename, leaving a small window.
        Err(_) if dest.exists() => Err(std::io::ErrorKind::AlreadyExists.into()),
        Err(_) => fs::rename(tmp, dest),
    }
}

pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        File::open(dir).and_then(|f| f.sync_all()).map_err(Error::io("sync directory", dir))
    }
    #[cfg(not(unix))]
    {
        // Directory handles cannot be synced on Windows; NTFS journals
        // metadata updates such as renames.
        let _ = dir;
        Ok(())
    }
}

/// Flushes all written data of the filesystem containing `path` with one
/// call where the platform supports it. Returns false when unsupported, in
/// which case callers sync files individually.
pub(crate) fn sync_filesystem(path: &Path) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        let f = File::open(path).map_err(Error::io("open", path))?;
        rustix::fs::syncfs(&f).map_err(|e| Error::io("sync filesystem", path)(e.into()))?;
        Ok(true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Ok(false)
    }
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_never_replaces_a_stored_copy() {
        let root = std::env::temp_dir().join(format!("websnap-place-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = Store::open(&root).unwrap();
        let dest = root.join("objects").join("ab").join("x");
        store.publish(&dest, b"first").unwrap();
        store.publish(&dest, b"second").unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"first");
        // The discarded copy does not linger in tmp.
        assert_eq!(fs::read_dir(root.join("tmp")).unwrap().count(), 0);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn overlapping_shared_users_do_not_keep_an_exclusive_one_waiting() {
        let root = std::env::temp_dir().join(format!("websnap-gate-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        Store::open(&root).unwrap();
        let opts = || StoreOptions { wait: true, durable: false, ..Default::default() };
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            // Independent short shared users, so many that one nearly
            // always holds the lock, as requests to a busy server do.
            for _ in 0..16 {
                s.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let st = Store::open_with(&root, Access::Shared, opts()).unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        drop(st);
                    }
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
            let start = std::time::Instant::now();
            let ex = Store::open_with(&root, Access::Exclusive, opts()).unwrap();
            let waited = start.elapsed();
            drop(ex);
            stop.store(true, Ordering::Relaxed);
            assert!(waited < std::time::Duration::from_secs(5), "waited {waited:?}");
        });
        fs::remove_dir_all(&root).unwrap();
    }
}
