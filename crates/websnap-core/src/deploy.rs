//! Release directories with atomic activation and rollback.
//!
//! ```text
//! <root>/store/              content store
//! <root>/releases/<hex>/     materialized, verified snapshots
//! <root>/current             symlink to releases/<hex>
//! ```
//!
//! Activation replaces the `current` symlink with a rename, which POSIX
//! guarantees is atomic: readers see either the old or the new release.
//!
//! The most recently activated release directories are kept (three by
//! default) so that rollback is instant. Once that many exist, activating a
//! new release recycles the oldest one that is not current: it is moved to a
//! private staging name and patched into the new release, so only changed
//! files are written. Every kept file is hashed again first.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::pack::{PackOptions, scan};
use crate::restore::{RestoreOptions, ReuseSource, patch_tree, restore};
use crate::store::{Access, Store, StoreOptions};
use crate::{Error, ObjectId, Result};

pub struct ReleaseRoot {
    root: PathBuf,
    keep: usize,
}

/// Release directories kept by default, the current one included.
pub const DEFAULT_KEEP_RELEASES: usize = 3;

const RECYCLE_PREFIX: &str = ".websnap-recycle-";

#[derive(Debug, Clone, serde::Serialize)]
pub struct ActivateReport {
    pub snapshot: ObjectId,
    pub previous: Option<ObjectId>,
    /// Whether the release had to be reconstructed (false: an existing
    /// verified release directory was reused).
    pub materialized: bool,
    /// The older release directory that was patched into this one, if any.
    pub recycled: Option<ObjectId>,
    /// File bytes written to build the release directory.
    pub written_bytes: u64,
    /// Release directories removed to honor the retention limit.
    pub removed: Vec<ObjectId>,
    pub elapsed_ms: u64,
}

impl ReleaseRoot {
    pub fn new(root: impl Into<PathBuf>) -> ReleaseRoot {
        ReleaseRoot { root: root.into(), keep: DEFAULT_KEEP_RELEASES }
    }

    /// Keeps this many most recently activated release directories, the
    /// current one included (at least 1). Older snapshots stay in the store
    /// and are rebuilt when activated again.
    pub fn with_keep_releases(mut self, keep: usize) -> ReleaseRoot {
        self.keep = keep.max(1);
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn open_store(&self, access: Access, opts: StoreOptions) -> Result<Store> {
        Store::open_with(self.root.join("store"), access, opts)
    }

    pub fn release_dir(&self, snapshot: &ObjectId) -> PathBuf {
        self.root.join("releases").join(snapshot.to_hex())
    }

    /// The currently active snapshot, if any.
    pub fn current(&self) -> Result<Option<ObjectId>> {
        let link = self.root.join("current");
        match fs::read_link(&link) {
            Ok(t) => Ok(t.file_name().and_then(|n| n.to_str()).and_then(ObjectId::from_hex)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read link", &link)(e)),
        }
    }

    /// Makes `snapshot` the current release, reconstructing it from the
    /// store unless a release directory for it already exists. An existing
    /// directory is re-verified unless `trust_existing` is set.
    pub fn activate(&self, store: &Store, snapshot: &ObjectId, trust_existing: bool) -> Result<ActivateReport> {
        let start = Instant::now();
        let desc = store.get_descriptor(snapshot)?;
        let dir = self.release_dir(snapshot);
        let releases = self.root.join("releases");
        fs::create_dir_all(&releases).map_err(Error::io("create directory", &releases))?;
        // Activations of one root run one at a time: they move, patch and
        // remove release directories.
        let lock_path = releases.join(".lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(Error::io("open", &lock_path))?;
        lock.lock().map_err(Error::io("lock", &lock_path))?;
        let current = self.current()?;
        let (mut recycled, mut written_bytes) = (None, 0);
        let materialized = if dir.is_dir() {
            if !trust_existing {
                let opts = PackOptions { default_excludes: false, ..Default::default() };
                let (m, _) = scan(&dir, &opts)?;
                if m.snapshot_id() != *snapshot {
                    return Err(Error::CorruptObject {
                        id: *snapshot,
                        reason: format!("release directory {} was modified; remove it to rebuild", dir.display()),
                    });
                }
            }
            false
        } else {
            self.remove_stale_staging();
            let manifest = store.get_manifest(&desc.manifest)?;
            // Unchanged files come from the active release when there is one.
            let reuse = current.and_then(|cur| {
                let d = store.get_descriptor(&cur).ok()?;
                Some(ReuseSource { dir: self.release_dir(&cur), manifest: store.get_manifest(&d.manifest).ok()? })
            });
            let retained = self.releases_oldest_first(store)?;
            let spare = retained.iter().find(|r| Some(**r) != current).copied();
            match spare.filter(|_| retained.len() >= self.keep) {
                Some(old) => match self.recycle(store, &manifest, &old, &dir, reuse.as_ref()) {
                    Ok(n) => {
                        recycled = Some(old);
                        written_bytes = n;
                    }
                    // A failed recycle leaves no trace; rebuild from scratch.
                    Err(_) => {
                        restore(store, &manifest, &dir, &RestoreOptions { replace: false, reuse })?;
                        written_bytes = manifest.stats().bytes;
                    }
                },
                None => {
                    restore(store, &manifest, &dir, &RestoreOptions { replace: false, reuse })?;
                    written_bytes = manifest.stats().bytes;
                }
            }
            true
        };
        self.switch(snapshot)?;
        store.record_history(snapshot, "activate")?;
        let removed = self.prune(store, snapshot)?;
        Ok(ActivateReport {
            snapshot: *snapshot,
            previous: current,
            materialized,
            recycled,
            written_bytes,
            removed,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
    }

    /// Moves the release directory of `old` aside and patches it into
    /// `dir`. On failure the partially patched directory is removed.
    fn recycle(
        &self,
        store: &Store,
        manifest: &crate::Manifest,
        old: &ObjectId,
        dir: &Path,
        reuse: Option<&ReuseSource>,
    ) -> Result<u64> {
        let mut rnd = [0u8; 6];
        getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
        let suffix: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let releases = self.root.join("releases");
        let staging = releases.join(format!("{RECYCLE_PREFIX}{suffix}"));
        let from = self.release_dir(old);
        if !from.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Err(Error::Conflict(format!("{} is not a directory", from.display())));
        }
        fs::rename(&from, &staging).map_err(Error::io("move aside", &from))?;
        let result = patch_tree(store, manifest, &staging, reuse).and_then(|n| {
            fs::rename(&staging, dir).map_err(Error::io("publish", dir))?;
            if store.durable() {
                crate::store::sync_dir(&releases)?;
            }
            Ok(n)
        });
        if result.is_err() {
            let _ = fs::remove_dir_all(&staging);
        }
        result
    }

    /// Release directories in this root, least recently activated first.
    fn releases_oldest_first(&self, store: &Store) -> Result<Vec<ObjectId>> {
        let releases = self.root.join("releases");
        let mut dirs = Vec::new();
        for e in fs::read_dir(&releases).map_err(Error::io("read directory", &releases))? {
            let e = e.map_err(Error::io("read directory", &releases))?;
            if let Some(id) = e.file_name().to_str().and_then(ObjectId::from_hex)
                && e.file_type().is_ok_and(|t| t.is_dir())
            {
                dirs.push(id);
            }
        }
        let mut last = std::collections::HashMap::new();
        for (i, h) in store.history()?.into_iter().enumerate() {
            if h.event == "activate" {
                last.insert(h.snapshot, i + 1);
            }
        }
        dirs.sort_by_key(|d| (last.get(d).copied().unwrap_or(0), *d));
        Ok(dirs)
    }

    /// Removes the oldest release directories beyond the retention limit.
    fn prune(&self, store: &Store, current: &ObjectId) -> Result<Vec<ObjectId>> {
        let mut dirs = self.releases_oldest_first(store)?;
        dirs.retain(|d| d != current);
        let excess = (dirs.len() + 1).saturating_sub(self.keep);
        let mut removed = Vec::new();
        for d in dirs.into_iter().take(excess) {
            let p = self.release_dir(&d);
            fs::remove_dir_all(&p).map_err(Error::io("remove", &p))?;
            removed.push(d);
        }
        Ok(removed)
    }

    /// Removes recycle staging directories left by an interrupted activation.
    fn remove_stale_staging(&self) {
        let Ok(entries) = fs::read_dir(self.root.join("releases")) else { return };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(RECYCLE_PREFIX) && e.file_type().is_ok_and(|t| t.is_dir()) {
                let _ = fs::remove_dir_all(e.path());
            }
        }
    }

    /// The most recently activated snapshot other than the current one.
    pub fn previous(&self, store: &Store) -> Result<Option<ObjectId>> {
        let current = self.current()?;
        Ok(store
            .history()?
            .into_iter()
            .rev()
            .filter(|h| h.event == "activate" && Some(h.snapshot) != current)
            .map(|h| h.snapshot)
            .next())
    }

    #[cfg(unix)]
    fn switch(&self, snapshot: &ObjectId) -> Result<()> {
        let mut rnd = [0u8; 6];
        getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
        let tmp = self.root.join(format!(".current-{}", rnd.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        let target = Path::new("releases").join(snapshot.to_hex());
        std::os::unix::fs::symlink(&target, &tmp).map_err(Error::io("create symlink", &tmp))?;
        let current = self.root.join("current");
        fs::rename(&tmp, &current).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            Error::io("activate", &current)(e)
        })?;
        crate::store::sync_dir(&self.root)
    }

    #[cfg(not(unix))]
    fn switch(&self, _: &ObjectId) -> Result<()> {
        Err(Error::Unsupported(
            "atomic release activation requires POSIX symlink semantics; use `websnap restore --replace` on Windows"
                .into(),
        ))
    }
}
