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

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::pack::{PackOptions, scan};
use crate::restore::{RestoreOptions, ReuseSource, restore};
use crate::store::{Access, Store, StoreOptions};
use crate::{Error, ObjectId, Result};

pub struct ReleaseRoot {
    root: PathBuf,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ActivateReport {
    pub snapshot: ObjectId,
    pub previous: Option<ObjectId>,
    /// Whether the release had to be reconstructed (false: an existing
    /// verified release directory was reused).
    pub materialized: bool,
    pub elapsed_ms: u64,
}

impl ReleaseRoot {
    pub fn new(root: impl Into<PathBuf>) -> ReleaseRoot {
        ReleaseRoot { root: root.into() }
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
            let manifest = store.get_manifest(&desc.manifest)?;
            // Unchanged files come from the active release when there is one.
            let reuse = self.current()?.and_then(|cur| {
                let d = store.get_descriptor(&cur).ok()?;
                Some(ReuseSource { dir: self.release_dir(&cur), manifest: store.get_manifest(&d.manifest).ok()? })
            });
            restore(store, &manifest, &dir, &RestoreOptions { replace: false, reuse })?;
            true
        };
        let previous = self.current()?;
        self.switch(snapshot)?;
        store.record_history(snapshot, "activate")?;
        Ok(ActivateReport {
            snapshot: *snapshot,
            previous,
            materialized,
            elapsed_ms: start.elapsed().as_millis() as u64,
        })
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
