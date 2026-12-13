//! Release directories with atomic activation and rollback.
//!
//! ```text
//! <root>/store/              content store
//! <root>/releases/<hex>/     materialized, verified snapshots
//! <root>/current             symlink to releases/<hex>
//! <root>/previous            symlink to the release `current` replaced
//! ```
//!
//! Activation replaces the `current` symlink with a rename, which POSIX
//! guarantees is atomic: readers see either the old or the new release.
//! On Windows, where creating symbolic links needs a privilege, `current`
//! and `previous` are small files holding the line `releases/<hex>`,
//! replaced the same way; applications find the release with
//! [`ReleaseRoot::current_dir`].
//! `previous` is updated first, so a web server can fall back to it for
//! files referenced by pages served just before the switch; the release it
//! names is never recycled or removed.
//!
//! The most recently activated release directories are kept (three by
//! default) so that rollback is instant. Once that many exist, activating a
//! new release recycles the oldest one that is not current: it is moved to a
//! private staging name and patched into the new release, so only changed
//! files are written. Every kept file is hashed again first.
//!
//! With [`Hooks`] configured, commands run before the switch (a failure
//! leaves the current release active) and after it; see [`crate::hooks`].
//!
//! A hooks file may also name shared paths: each release gets a relative
//! symbolic link at that path to the same path under `<root>/shared/`, made
//! before the before-activation hooks run, replacing whatever the snapshot
//! has there. What an application writes through them (logs, uploads, a
//! database) outlives the release. Verification of an existing release
//! directory leaves shared paths out.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::hooks::{Event, Hooks, OnFailure, Shared};

use crate::pack::{PackOptions, scan};
use crate::restore::{ReuseSource, TreeBuilder};
use crate::store::{Access, Store, StoreOptions};
use crate::{Error, ObjectId, Result};

pub struct ReleaseRoot {
    root: PathBuf,
    keep: usize,
    hooks: Option<Arc<Hooks>>,
}

/// Release directories kept by default, the current one included.
pub const DEFAULT_KEEP_RELEASES: usize = 3;

const STAGING_PREFIX: &str = ".websnap-staging-";

/// An activation in progress: its release directory is built in a staging
/// directory while the root's activation lock is held.
pub(crate) struct Activation {
    snapshot: ObjectId,
    staging: PathBuf,
    target: PathBuf,
    recycled: Option<ObjectId>,
    reuse: Option<ReuseSource>,
    current: Option<ObjectId>,
    published: bool,
    _lock: fs::File,
    start: Instant,
}

impl Drop for Activation {
    /// An activation that is not completed leaves no staging directory.
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.staging);
        }
    }
}

impl Activation {
    /// A builder for the staging directory: patch mode for a recycled
    /// directory, otherwise a fresh tree.
    pub(crate) fn builder<'a>(&'a self, store: &'a Store, manifest: &'a crate::Manifest) -> TreeBuilder<'a> {
        TreeBuilder::new(store, manifest, self.staging.clone(), self.reuse.as_ref(), self.recycled.is_some())
    }

    /// Abandons the activation and removes its staging directory.
    pub(crate) fn discard(self) {}
}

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

/// A release that failed its activation hooks; see [`ReleaseRoot::quarantined`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Quarantine {
    pub snapshot: ObjectId,
    /// The hook failure.
    pub reason: String,
    /// Seconds since the Unix epoch.
    pub at: u64,
}

impl ReleaseRoot {
    pub fn new(root: impl Into<PathBuf>) -> ReleaseRoot {
        ReleaseRoot { root: root.into(), keep: DEFAULT_KEEP_RELEASES, hooks: None }
    }

    /// Runs these hooks around each activation that changes the current
    /// release.
    pub fn with_hooks(mut self, hooks: Option<Arc<Hooks>>) -> ReleaseRoot {
        self.hooks = hooks.filter(|h| !h.is_empty());
        self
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

    fn quarantine_file(&self) -> PathBuf {
        self.root.join("state").join("quarantine.json")
    }

    /// The release whose activation hooks failed when it was last brought
    /// in by an update, if any. [`crate::bucket::update_release`] does not
    /// try it again until it is released (or a different release activates).
    pub fn quarantined(&self) -> Result<Option<Quarantine>> {
        let path = self.quarantine_file();
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map(Some)
                .map_err(|e| Error::InvalidManifest(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::Io { op: "read", path, source: e }),
        }
    }

    /// Records that `snapshot` failed its activation hooks.
    pub fn quarantine(&self, snapshot: &ObjectId, reason: &str) -> Result<()> {
        let q = Quarantine { snapshot: *snapshot, reason: reason.to_string(), at: crate::release::now() };
        crate::release::write_atomic(&self.quarantine_file(), &serde_json::to_vec_pretty(&q).expect("serializes"))
    }

    /// Allows a quarantined release to be tried again.
    pub fn release_quarantine(&self) -> Result<()> {
        let path = self.quarantine_file();
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::Io { op: "remove", path, source: e }),
        }
    }

    pub fn open_store(&self, access: Access, opts: StoreOptions) -> Result<Store> {
        Store::open_with(self.root.join("store"), access, opts)
    }

    pub fn release_dir(&self, snapshot: &ObjectId) -> PathBuf {
        self.root.join("releases").join(snapshot.to_hex())
    }

    /// The currently active snapshot, if any.
    pub fn current(&self) -> Result<Option<ObjectId>> {
        self.read_link("current")
    }

    /// The directory of the currently active release, if any: what an
    /// application or server should load. Works on every platform.
    pub fn current_dir(&self) -> Result<Option<PathBuf>> {
        Ok(self.current()?.map(|id| self.release_dir(&id)))
    }

    /// The snapshot the `previous` link names: the release that was current
    /// before the current one was activated.
    pub fn previous_release(&self) -> Result<Option<ObjectId>> {
        self.read_link("previous")
    }

    #[cfg(unix)]
    fn read_link(&self, name: &str) -> Result<Option<ObjectId>> {
        let link = self.root.join(name);
        match fs::read_link(&link) {
            Ok(t) => Ok(t.file_name().and_then(|n| n.to_str()).and_then(ObjectId::from_hex)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read link", &link)(e)),
        }
    }

    /// Reads a pointer file written by [`ReleaseRoot::set_link`].
    #[cfg(not(unix))]
    fn read_link(&self, name: &str) -> Result<Option<ObjectId>> {
        let link = self.root.join(name);
        match fs::read(&link) {
            Ok(b) if b.len() <= 256 => {
                let line = String::from_utf8_lossy(&b);
                Ok(line.trim().rsplit(['/', '\\']).next().and_then(ObjectId::from_hex))
            }
            Ok(_) => Err(Error::Conflict(format!("{} is not a release pointer", link.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read", &link)(e)),
        }
    }

    /// Makes `snapshot` the current release, reconstructing it from the
    /// store unless a release directory for it already exists. An existing
    /// directory is re-verified unless `trust_existing` is set.
    pub fn activate(&self, store: &Store, snapshot: &ObjectId, trust_existing: bool) -> Result<ActivateReport> {
        let start = Instant::now();
        let desc = store.get_descriptor(snapshot)?;
        let manifest = store.get_manifest(&desc.manifest)?;
        desc.check_manifest(&manifest)?;
        // The directory found by `begin` can be pruned or recycled by another
        // activation before this one takes the lock again; it is then built.
        let mut attempts = 0;
        let act = loop {
            match self.begin(store, snapshot, true)? {
                Some(act) => break act,
                None => {
                    if let Some(r) = self.activate_existing(store, snapshot, trust_existing, start)? {
                        return Ok(r);
                    }
                }
            }
            attempts += 1;
            if attempts == 8 {
                return Err(Error::Conflict(format!(
                    "the release directory of {snapshot} keeps being removed by other activations"
                )));
            }
        };
        let build = |act: &Activation| -> Result<u64> {
            let b = act.builder(store, &manifest);
            b.prepare()?;
            let n = b.build_all()?;
            b.finish()?;
            Ok(n)
        };
        match build(&act) {
            Ok(n) => self.complete(store, act, n),
            // A failed recycle leaves no trace; rebuild from scratch.
            Err(_) if act.recycled.is_some() => {
                act.discard();
                let act = self
                    .begin(store, snapshot, false)?
                    .ok_or_else(|| Error::Conflict("the release directory appeared during activation".into()))?;
                match build(&act) {
                    Ok(n) => self.complete(store, act, n),
                    Err(e) => {
                        act.discard();
                        Err(e)
                    }
                }
            }
            Err(e) => {
                act.discard();
                Err(e)
            }
        }
    }

    /// Switches to the existing release directory of `snapshot`, or returns
    /// `None` if it no longer exists once the lock is held.
    fn activate_existing(
        &self,
        store: &Store,
        snapshot: &ObjectId,
        trust_existing: bool,
        start: Instant,
    ) -> Result<Option<ActivateReport>> {
        let _lock = self.lock()?;
        let dir = self.release_dir(snapshot);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            return Ok(None);
        }
        let shared = self.shared();
        if !trust_existing {
            let opts = PackOptions {
                default_excludes: false,
                skip: shared.iter().map(|s| s.path.clone()).collect(),
                ..Default::default()
            };
            // A tree that is not a valid snapshot was modified too.
            let modified = |detail: String| Error::CorruptObject {
                id: *snapshot,
                reason: format!("release directory {} was modified{detail}; remove it to rebuild", dir.display()),
            };
            let (m, _) = scan(&dir, &opts).map_err(|e| match e {
                Error::InvalidPath { .. } => modified(format!(" ({e})")),
                e => e,
            })?;
            let expected = if shared.is_empty() {
                *snapshot
            } else {
                let desc = store.get_descriptor(snapshot)?;
                let mut manifest = store.get_manifest(&desc.manifest)?;
                manifest.entries.retain(|e| !shared.iter().any(|s| under(&e.path, &s.path)));
                manifest.snapshot_id()
            };
            if m.snapshot_id() != expected {
                return Err(modified(String::new()));
            }
        }
        self.link_shared(&dir)?;
        let previous = self.current()?;
        self.before_hooks(snapshot, previous)?;
        self.switch(snapshot, previous)?;
        store.record_history(snapshot, "activate")?;
        let removed = self.prune(store, snapshot)?;
        self.after_hooks(store, snapshot, previous)?;
        Ok(Some(ActivateReport {
            snapshot: *snapshot,
            previous,
            materialized: false,
            recycled: None,
            written_bytes: 0,
            removed,
            elapsed_ms: start.elapsed().as_millis() as u64,
        }))
    }

    fn event<'a>(
        &'a self,
        name: &'static str,
        snapshot: &'a ObjectId,
        previous: Option<&'a ObjectId>,
        release: &'a Path,
        rollback_from: Option<&'a ObjectId>,
    ) -> Event<'a> {
        Event { name, root: &self.root, snapshot, previous, release, rollback_from }
    }

    /// Runs the before-activation hooks for a switch to `snapshot`, unless it
    /// is already current. Called with the activation lock held.
    fn before_hooks(&self, snapshot: &ObjectId, current: Option<ObjectId>) -> Result<()> {
        match &self.hooks {
            Some(h) if current != Some(*snapshot) => {
                let dir = self.release_dir(snapshot);
                h.before(&self.event("before_activate", snapshot, current.as_ref(), &dir, None))
            }
            _ => Ok(()),
        }
    }

    /// Runs the after-activation hooks once `snapshot` replaced `previous`,
    /// applying the failed hook's `on_failure` policy. Called with the
    /// activation lock held.
    fn after_hooks(&self, store: &Store, snapshot: &ObjectId, previous: Option<ObjectId>) -> Result<()> {
        let Some(h) = self.hooks.as_ref().filter(|_| previous != Some(*snapshot)) else { return Ok(()) };
        let dir = self.release_dir(snapshot);
        let Some((err, policy)) = h.after(&self.event("after_activate", snapshot, previous.as_ref(), &dir, None))
        else {
            return Ok(());
        };
        if policy != OnFailure::Rollback {
            return Err(err);
        }
        let Some(prev) = previous.filter(|p| self.release_dir(p).symlink_metadata().is_ok_and(|m| m.is_dir())) else {
            return Err(Error::Hook(format!("{err}; there is no previous release to roll back to")));
        };
        // The previous release directory is never recycled or removed while
        // `previous` names it, so switching back needs no rebuild.
        self.switch(&prev, Some(*snapshot))?;
        store.record_history(&prev, "activate")?;
        let prev_dir = self.release_dir(&prev);
        let again = h.after(&self.event("after_activate", &prev, Some(snapshot), &prev_dir, Some(snapshot)));
        Err(Error::Hook(match again {
            None => format!("{err}; rolled back to {prev}"),
            Some((e, _)) => format!("{err}; rolled back to {prev}, where {e}"),
        }))
    }

    /// Starts activating `snapshot` when it has no release directory yet:
    /// takes the root's activation lock and picks a staging directory, which
    /// is the oldest non-current release directory moved aside once the
    /// retention limit is reached (if `recycle`), or a new one. Returns
    /// `None` if the release directory already exists.
    pub(crate) fn begin(&self, store: &Store, snapshot: &ObjectId, recycle: bool) -> Result<Option<Activation>> {
        let start = Instant::now();
        let lock = self.lock()?;
        let target = self.release_dir(snapshot);
        match target.symlink_metadata() {
            Ok(m) if m.is_dir() => return Ok(None),
            // Never treat a link (or anything else) planted under releases/
            // as a release.
            Ok(_) => {
                return Err(Error::Conflict(format!("{} exists and is not a release directory", target.display())));
            }
            Err(_) => {}
        }
        self.remove_stale_staging();
        let current = self.current()?;
        // Unchanged files come from the active release when there is one.
        let reuse = current.and_then(|cur| {
            let d = store.get_descriptor(&cur).ok()?;
            Some(ReuseSource { dir: self.release_dir(&cur), manifest: store.get_manifest(&d.manifest).ok()? })
        });
        let mut rnd = [0u8; 6];
        getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
        let suffix: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let staging = self.root.join("releases").join(format!("{STAGING_PREFIX}{suffix}"));
        let mut recycled = None;
        if recycle {
            let retained = self.releases_oldest_first(store)?;
            let previous = self.previous_release()?;
            if retained.len() >= self.keep
                && let Some(old) = retained.iter().find(|r| Some(**r) != current && Some(**r) != previous)
            {
                let from = self.release_dir(old);
                if from.symlink_metadata().is_ok_and(|m| m.is_dir()) && fs::rename(&from, &staging).is_ok() {
                    recycled = Some(*old);
                }
            }
        }
        Ok(Some(Activation {
            snapshot: *snapshot,
            staging,
            target,
            recycled,
            reuse,
            current,
            published: false,
            _lock: lock,
            start,
        }))
    }

    /// Publishes a fully built and synced staging directory and switches to it.
    pub(crate) fn complete(&self, store: &Store, mut act: Activation, written_bytes: u64) -> Result<ActivateReport> {
        // Links go in before publication, so a release directory is never
        // seen without them; a failure leaves no release directory.
        self.link_shared(&act.staging)?;
        fs::rename(&act.staging, &act.target).map_err(Error::io("publish", &act.target))?;
        act.published = true;
        if store.durable() {
            crate::store::sync_dir(&self.root.join("releases"))?;
        }
        self.before_hooks(&act.snapshot, act.current)?;
        self.switch(&act.snapshot, act.current)?;
        store.record_history(&act.snapshot, "activate")?;
        let removed = self.prune(store, &act.snapshot)?;
        self.after_hooks(store, &act.snapshot, act.current)?;
        Ok(ActivateReport {
            snapshot: act.snapshot,
            previous: act.current,
            materialized: true,
            recycled: act.recycled,
            written_bytes,
            removed,
            elapsed_ms: act.start.elapsed().as_millis() as u64,
        })
    }

    fn shared(&self) -> &[Shared] {
        self.hooks.as_ref().map(|h| &h.shared[..]).unwrap_or(&[])
    }

    /// Replaces each shared path in the release directory `dir` with a
    /// relative link to `<root>/shared/<path>`, creating shared directories
    /// as needed. Nothing is followed: a parent that is not a real directory
    /// of the release fails the activation.
    fn link_shared(&self, dir: &Path) -> Result<()> {
        let shared = self.shared();
        if shared.is_empty() {
            return Ok(());
        }
        if !cfg!(unix) {
            return Err(Error::Unsupported(
                "shared paths need symbolic links, which this platform does not offer".into(),
            ));
        }
        for s in shared {
            let source = self.root.join("shared").join(&s.path);
            if s.dir {
                fs::create_dir_all(&source).map_err(Error::io("create directory", &source))?;
            } else if !source.is_file() {
                return Err(Error::InvalidArgument(format!(
                    "shared file {} does not exist; create it before activating",
                    source.display()
                )));
            }
            let parts: Vec<&str> = s.path.split('/').collect();
            let mut parent = dir.to_path_buf();
            for p in &parts[..parts.len() - 1] {
                parent.push(p);
                if !parent.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    return Err(Error::InvalidPath {
                        path: s.path.clone(),
                        reason: format!("shared path needs the directory {} in the release", parent.display()),
                    });
                }
            }
            // From the link's directory up to the root: one level per
            // component of the path, plus `releases/<hex>`.
            let mut target = PathBuf::new();
            for _ in 0..parts.len() + 1 {
                target.push("..");
            }
            target.push("shared");
            target.push(&s.path);
            let link = dir.join(&s.path);
            match link.symlink_metadata() {
                Ok(m) if m.file_type().is_symlink() && fs::read_link(&link).is_ok_and(|t| t == target) => continue,
                Ok(m) if m.is_dir() => fs::remove_dir_all(&link).map_err(Error::io("remove", &link))?,
                Ok(_) => fs::remove_file(&link).map_err(Error::io("remove", &link))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io("inspect", &link)(e)),
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &link).map_err(Error::io("link", &link))?;
        }
        Ok(())
    }

    /// Activations of one root run one at a time: they move, patch and
    /// remove release directories.
    fn lock(&self) -> Result<fs::File> {
        let releases = self.root.join("releases");
        fs::create_dir_all(&releases).map_err(Error::io("create directory", &releases))?;
        let lock_path = releases.join(".lock");
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .map_err(Error::io("open", &lock_path))?;
        lock.lock().map_err(Error::io("lock", &lock_path))?;
        Ok(lock)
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

    /// Removes the oldest release directories beyond the retention limit,
    /// never the current one or the one `previous` names.
    fn prune(&self, store: &Store, current: &ObjectId) -> Result<Vec<ObjectId>> {
        let previous = self.previous_release()?;
        let dirs = self.releases_oldest_first(store)?;
        let excess = dirs.len().saturating_sub(self.keep);
        let mut removed = Vec::new();
        for d in dirs.into_iter().filter(|d| d != current && Some(*d) != previous).take(excess) {
            // The switch has happened. The directory is first renamed out of
            // the way, so a removal that fails part way never leaves a
            // partial release under its name. One that can't be moved now
            // (on Windows, one a running program still uses) is removed by a
            // later activation; leftovers of a failed removal go with stale
            // staging directories.
            let doomed = self.root.join("releases").join(format!("{STAGING_PREFIX}old-{}", d.to_hex()));
            let _ = fs::remove_dir_all(&doomed);
            if fs::rename(self.release_dir(&d), &doomed).is_ok() {
                let _ = fs::remove_dir_all(&doomed);
                removed.push(d);
            }
        }
        Ok(removed)
    }

    /// Removes staging directories left by an interrupted activation.
    fn remove_stale_staging(&self) {
        let Ok(entries) = fs::read_dir(self.root.join("releases")) else { return };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(STAGING_PREFIX) && e.file_type().is_ok_and(|t| t.is_dir()) {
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

    /// Makes `snapshot` current. `replaced`, the release that was current,
    /// becomes `previous` first, unless only one release is kept.
    fn switch(&self, snapshot: &ObjectId, replaced: Option<ObjectId>) -> Result<()> {
        match replaced {
            Some(old) if old == *snapshot => {}
            Some(old) if self.keep >= 2 => self.set_link("previous", &old)?,
            _ => {
                let p = self.root.join("previous");
                match fs::remove_file(&p) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io("remove", &p)(e)),
                }
            }
        }
        self.set_link("current", snapshot)
    }

    /// Atomically points the link `name` at a release directory: a
    /// symbolic link on Unix, a pointer file elsewhere.
    fn set_link(&self, name: &str, snapshot: &ObjectId) -> Result<()> {
        let mut rnd = [0u8; 6];
        getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
        let tmp = self.root.join(format!(".{name}-{}", rnd.iter().map(|b| format!("{b:02x}")).collect::<String>()));
        #[cfg(unix)]
        std::os::unix::fs::symlink(Path::new("releases").join(snapshot.to_hex()), &tmp)
            .map_err(Error::io("create symlink", &tmp))?;
        #[cfg(not(unix))]
        {
            use std::io::Write;
            let mut f = fs::File::create_new(&tmp).map_err(Error::io("create", &tmp))?;
            f.write_all(format!("releases/{}\n", snapshot.to_hex()).as_bytes()).and_then(|()| f.sync_all()).map_err(
                |e| {
                    let _ = fs::remove_file(&tmp);
                    Error::io("write", &tmp)(e)
                },
            )?;
        }
        let link = self.root.join(name);
        fs::rename(&tmp, &link).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            Error::io("activate", &link)(e)
        })?;
        crate::store::sync_dir(&self.root)
    }
}

/// Whether the manifest path `p` is `dir` or lies inside it.
fn under(p: &[u8], dir: &str) -> bool {
    p.strip_prefix(dir.as_bytes()).is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
}
