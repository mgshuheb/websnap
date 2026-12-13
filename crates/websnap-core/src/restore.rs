//! Artifact reconstruction and atomic publication.
//!
//! Content is reconstructed in a fresh staging directory next to the output,
//! every file is verified against its content identity while it is written,
//! and the complete tree is published with a rename. A failed or interrupted
//! restore leaves any previously published artifact untouched.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;

use crate::control::Phase;
use crate::manifest::{Entry, EntryKind, Manifest};
use crate::store::{Store, sync_dir, sync_filesystem};
use crate::{Error, ObjectId, Result};

#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    /// Replace an existing output directory. The previous directory is moved
    /// aside, the new one renamed into place, and the old one deleted.
    pub replace: bool,
    /// A previously materialized artifact to copy unchanged files from.
    pub reuse: Option<ReuseSource>,
}

/// An existing directory believed to match `manifest`, such as the active
/// release. Files are copied from it with the operating system's copy
/// facility (which clones extents on filesystems that support it) and then
/// verified, so a modified source is detected and the store is used instead.
#[derive(Debug, Clone)]
pub struct ReuseSource {
    pub dir: PathBuf,
    pub manifest: Manifest,
}

type ReuseIndex<'a> = HashMap<ObjectId, &'a [u8]>;

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct RestoreReport {
    pub snapshot: Option<ObjectId>,
    pub files: u64,
    pub bytes: u64,
    pub elapsed_ms: u64,
}

/// Reconstructs `manifest` from `store` into `output`.
pub fn restore(store: &Store, manifest: &Manifest, output: &Path, opts: &RestoreOptions) -> Result<RestoreReport> {
    let start = Instant::now();
    let exists = output.symlink_metadata().is_ok();
    if exists && !opts.replace {
        return Err(Error::Conflict(format!("{} already exists; pass replace to overwrite it", output.display())));
    }
    let staging = staging_path(output)?;
    let result = materialize_with(store, manifest, &staging, opts.reuse.as_ref());
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    let parent = staging.parent().expect("staging has a parent").to_path_buf();
    if exists {
        let old = unique_sibling(output, "old")?;
        fs::rename(output, &old).map_err(|e| {
            let _ = fs::remove_dir_all(&staging);
            Error::io("move aside", output)(e)
        })?;
        if let Err(e) = fs::rename(&staging, output) {
            // Put the previous artifact back before reporting the failure.
            let _ = fs::rename(&old, output);
            let _ = fs::remove_dir_all(&staging);
            return Err(Error::io("publish", output)(e));
        }
        if store.durable() {
            sync_dir(&parent)?;
        }
        remove_tree(&old)?;
    } else {
        fs::rename(&staging, output).map_err(|e| {
            let _ = fs::remove_dir_all(&staging);
            Error::io("publish", output)(e)
        })?;
        if store.durable() {
            sync_dir(&parent)?;
        }
    }
    let s = manifest.stats();
    Ok(RestoreReport {
        snapshot: Some(manifest.snapshot_id()),
        files: s.files,
        bytes: s.bytes,
        elapsed_ms: start.elapsed().as_millis() as u64,
    })
}

fn staging_path(output: &Path) -> Result<PathBuf> {
    let parent = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if !parent.is_dir() {
        return Err(Error::InvalidArgument(format!("parent directory of {} does not exist", output.display())));
    }
    unique_sibling(output, "staging")
}

fn unique_sibling(path: &Path, what: &str) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| Error::InvalidArgument(format!("{} has no final component", path.display())))?
        .to_string_lossy();
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut rnd = [0u8; 6];
    getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
    let suffix: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
    Ok(parent.join(format!(".{name}.websnap-{what}-{suffix}")))
}

/// Builds the complete tree in `dest`, which must not exist.
pub fn materialize(store: &Store, manifest: &Manifest, dest: &Path) -> Result<()> {
    materialize_with(store, manifest, dest, None)
}

fn materialize_with(store: &Store, manifest: &Manifest, dest: &Path, reuse: Option<&ReuseSource>) -> Result<()> {
    let b = TreeBuilder::new(store, manifest, dest.to_path_buf(), reuse, false);
    b.prepare()?;
    b.build_all()?;
    b.finish()
}

/// Builds the tree of `manifest` in a directory, file by file, so that a
/// caller can write files as soon as their content is available.
///
/// In patch mode the directory is an earlier release that may since have
/// been modified. [`TreeBuilder::prepare`] removes whatever the manifest does
/// not list; [`TreeBuilder::build`] keeps a file only if it is a regular,
/// singly linked file whose content hashes to the manifest's (size and
/// timestamps prove nothing) and rewrites it otherwise. Symbolic links found
/// in the directory are never followed. Otherwise the directory must not
/// exist yet.
pub(crate) struct TreeBuilder<'a> {
    store: &'a Store,
    manifest: &'a Manifest,
    dir: PathBuf,
    reuse_dir: Option<&'a Path>,
    index: ReuseIndex<'a>,
    patch: bool,
    // Where the whole filesystem can be flushed with one call, files are not
    // synced individually.
    sync_files: bool,
}

impl<'a> TreeBuilder<'a> {
    pub(crate) fn new(
        store: &'a Store,
        manifest: &'a Manifest,
        dir: PathBuf,
        reuse: Option<&'a ReuseSource>,
        patch: bool,
    ) -> TreeBuilder<'a> {
        TreeBuilder {
            store,
            manifest,
            dir,
            reuse_dir: reuse.map(|r| r.dir.as_path()),
            index: reuse_index(reuse),
            patch,
            sync_files: store.durable() && !cfg!(target_os = "linux"),
        }
    }

    /// Creates the directory structure (and, patching, removes what the
    /// manifest does not list).
    pub(crate) fn prepare(&self) -> Result<()> {
        if self.patch {
            let mut wanted: HashMap<PathBuf, &Entry> = HashMap::with_capacity(self.manifest.entries.len());
            for e in &self.manifest.entries {
                wanted.insert(join(&self.dir, e)?, e);
            }
            prune(&self.dir, &wanted)?;
        } else {
            fs::create_dir(&self.dir).map_err(Error::io("create directory", &self.dir))?;
        }
        set_dir_mode(&self.dir)?;
        // Manifest order puts every directory before its contents.
        for e in &self.manifest.entries {
            if matches!(e.kind, EntryKind::Dir) {
                let p = join(&self.dir, e)?;
                match fs::create_dir(&p) {
                    Ok(()) => {}
                    Err(err)
                        if self.patch
                            && err.kind() == std::io::ErrorKind::AlreadyExists
                            && p.symlink_metadata().is_ok_and(|m| m.is_dir() && owned(&m)) => {}
                    Err(err) => {
                        return Err(collision(e, err).unwrap_or_else(|err| Error::io("create directory", &p)(err)));
                    }
                }
                set_dir_mode(&p)?;
            }
        }
        Ok(())
    }

    /// Patching, keeps the file at `e` if it is intact. Returns whether it was kept.
    pub(crate) fn keep(&self, e: &Entry) -> Result<bool> {
        let EntryKind::File { size, content, executable, .. } = &e.kind else { return Ok(false) };
        if !self.patch {
            return Ok(false);
        }
        keeps_content(&join(&self.dir, e)?, *size, *content, *executable, self.sync_files)
    }

    /// Writes the file at `e` from the reuse source or the store, which must
    /// hold its content. Returns the bytes written.
    pub(crate) fn write(&self, e: &Entry) -> Result<u64> {
        let EntryKind::File { size, .. } = &e.kind else { return Ok(0) };
        if self.patch {
            let p = join(&self.dir, e)?;
            match fs::remove_file(&p) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(Error::io("remove", &p)(err)),
            }
        }
        write_file(self.store, e, &self.dir, self.sync_files, self.reuse_dir.map(|d| (d, &self.index)))?;
        Ok(*size)
    }

    /// Keeps or writes every file, in parallel. Returns the bytes written.
    pub(crate) fn build_all(&self) -> Result<u64> {
        let control = self.store.control();
        control.begin(Phase::Restore, self.manifest.stats().bytes);
        crate::par::install(|| {
            self.manifest
                .entries
                .par_iter()
                .map(|e| -> Result<u64> {
                    let EntryKind::File { size, .. } = e.kind else { return Ok(0) };
                    control.check()?;
                    let n = if self.keep(e)? { 0 } else { self.write(e)? };
                    control.advance(size)?;
                    Ok(n)
                })
                .try_reduce(|| 0, |a, b| Ok(a + b))
        })
    }

    /// Creates symbolic links, checks that the tree has exactly the
    /// manifest's entries, and makes it durable.
    pub(crate) fn finish(&self) -> Result<()> {
        for e in &self.manifest.entries {
            if let EntryKind::Symlink { target } = &e.kind {
                let p = join(&self.dir, e)?;
                if self.patch {
                    if fs::read_link(&p).is_ok_and(|t| t.as_os_str() == bytes_to_os(target)) {
                        continue;
                    }
                    match fs::remove_file(&p) {
                        Ok(()) => {}
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                        Err(err) => return Err(Error::io("remove", &p)(err)),
                    }
                }
                make_symlink(target, &p, e)?;
            }
        }
        // Two manifest paths that name one file on this filesystem (case or
        // normalization) leave fewer entries than the manifest lists.
        if count_entries(&self.dir)? != self.manifest.entries.len() {
            return Err(Error::InvalidPath {
                path: self.dir.display().to_string(),
                reason: "the reconstructed tree does not match its manifest; paths may collide on this filesystem"
                    .into(),
            });
        }
        if self.store.durable() && !sync_filesystem(&self.dir)? {
            for e in &self.manifest.entries {
                if matches!(e.kind, EntryKind::Dir) {
                    sync_dir(&join(&self.dir, e)?)?;
                }
            }
            sync_dir(&self.dir)?;
        }
        Ok(())
    }
}

/// Removes whatever `wanted` does not contain, or contains as another kind,
/// without following symbolic links.
fn prune(path: &Path, wanted: &HashMap<PathBuf, &Entry>) -> Result<()> {
    for child in fs::read_dir(path).map_err(Error::io("read directory", path))? {
        let child = child.map_err(Error::io("read directory", path))?;
        let p = child.path();
        let ft = child.file_type().map_err(Error::io("inspect", &p))?;
        let keep = match wanted.get(&p).map(|e| &e.kind) {
            Some(EntryKind::Dir) => ft.is_dir(),
            Some(EntryKind::File { .. }) => ft.is_file(),
            Some(EntryKind::Symlink { .. }) => ft.is_symlink(),
            None => false,
        };
        if !keep {
            if ft.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) }.map_err(Error::io("remove", &p))?;
        } else if ft.is_dir() {
            prune(&p, wanted)?;
        }
    }
    Ok(())
}

fn count_entries(path: &Path) -> Result<usize> {
    let mut n = 0;
    for child in fs::read_dir(path).map_err(Error::io("read directory", path))? {
        let child = child.map_err(Error::io("read directory", path))?;
        n += 1;
        if child.file_type().map_err(Error::io("inspect", &child.path()))?.is_dir() {
            n += count_entries(&child.path())?;
        }
    }
    Ok(n)
}

/// Whether `path` is a regular, singly linked file holding exactly
/// `content`. On success its mode is set and, if asked, it is synced.
fn keeps_content(path: &Path, size: u64, content: ObjectId, executable: bool, sync: bool) -> Result<bool> {
    use std::io::Read;
    let Some(mut f) = open_owned(path, size) else { return Ok(false) };
    let mut hasher = ObjectId::blob_hasher();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(Error::io("read", path))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    if total != size || ObjectId(*hasher.finalize().as_bytes()) != content {
        return Ok(false);
    }
    set_mode(&f, executable, path)?;
    if sync {
        f.sync_all().map_err(Error::io("sync", path))?;
    }
    Ok(true)
}

fn reuse_index(reuse: Option<&ReuseSource>) -> ReuseIndex<'_> {
    reuse
        .map(|r| {
            r.manifest
                .entries
                .iter()
                .filter_map(|e| match &e.kind {
                    EntryKind::File { content, .. } => Some((*content, &e.path[..])),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A create failing with "already exists" inside a fresh staging directory
/// means two manifest paths map to the same name on this filesystem, for
/// example on case-insensitive or normalizing filesystems.
fn collision(e: &Entry, err: std::io::Error) -> std::result::Result<Error, std::io::Error> {
    if err.kind() == std::io::ErrorKind::AlreadyExists {
        Ok(Error::InvalidPath {
            path: e.path_lossy(),
            reason: "collides with another path on this filesystem (case or Unicode normalization)".into(),
        })
    } else {
        Err(err)
    }
}

/// Chunks of one file fetched together (about 2 MiB at profile 1).
const CHUNK_WINDOW: usize = 32;

fn write_file(store: &Store, e: &Entry, dest: &Path, sync: bool, reuse: Option<(&Path, &ReuseIndex)>) -> Result<()> {
    let EntryKind::File { executable, size, content, chunks } = &e.kind else { unreachable!() };
    let path = join(dest, e)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .read(true)
        .open(&path)
        .map_err(|err| collision(e, err).unwrap_or_else(|err| Error::io("create", &path)(err)))?;
    let reused = match reuse.and_then(|(dir, idx)| idx.get(content).map(|rel| (dir, *rel))) {
        Some((dir, rel)) if *size > 0 => copy_verified(dir, rel, &mut f, *content, *size)?,
        _ => false,
    };
    if reused {
    } else if chunks.is_empty() {
        // The blob identity is the content identity, and get_blob verifies it.
        let data = store.get_blob(content)?;
        if data.len() as u64 != *size {
            return Err(Error::CorruptObject { id: *content, reason: "size differs from manifest".into() });
        }
        f.write_all(&data).map_err(Error::io("write", &path))?;
    } else {
        let mut hasher = ObjectId::blob_hasher();
        // Chunks of a window are read, decompressed and verified in
        // parallel, then written in order.
        for window in chunks.chunks(CHUNK_WINDOW) {
            let pieces: Vec<Result<Vec<u8>>> = crate::par::install(|| {
                window
                    .par_iter()
                    .map(|c| {
                        let data = store.get_blob(&c.id)?;
                        if data.len() != c.len as usize {
                            return Err(Error::CorruptObject {
                                id: c.id,
                                reason: "length differs from manifest".into(),
                            });
                        }
                        Ok(data)
                    })
                    .collect()
            });
            for data in pieces {
                let data = data?;
                hasher.update(&data);
                f.write_all(&data).map_err(Error::io("write", &path))?;
            }
        }
        if ObjectId(*hasher.finalize().as_bytes()) != *content {
            return Err(Error::CorruptObject {
                id: *content,
                reason: format!("reassembled {:?} does not match its content identity", e.path_lossy()),
            });
        }
    }
    set_mode(&f, *executable, &path)?;
    if sync {
        f.sync_all().map_err(Error::io("sync", &path))?;
    }
    Ok(())
}

/// Copies `rel` from `dir` into `f` and verifies the copy. Returns false,
/// leaving `f` empty, when the source is missing or does not match.
fn copy_verified(dir: &Path, rel: &[u8], f: &mut File, content: ObjectId, size: u64) -> Result<bool> {
    use std::io::{Read, Seek};
    let mut src_path = dir.to_path_buf();
    for c in rel.split(|&b| b == b'/') {
        src_path.push(bytes_to_os(c));
    }
    // Never follow a symlink planted in place of a file in the source.
    let Some(src) = open_owned(&src_path, size) else { return Ok(false) };
    // std::io::copy between files uses copy_file_range on Linux, which can
    // share extents (reflink) on filesystems such as Btrfs and XFS. The copy
    // is bounded in case the source changed after it was checked.
    if std::io::copy(&mut src.take(size + 1), f).is_err() {
        return reset(f).map(|_| false);
    }
    f.rewind().map_err(|e| Error::io("seek", &src_path)(e))?;
    let mut hasher = ObjectId::blob_hasher();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| Error::io("read", &src_path)(e))?;
        if n == 0 {
            break;
        }
        total += n as u64;
        hasher.update(&buf[..n]);
    }
    if total == size && ObjectId(*hasher.finalize().as_bytes()) == content {
        return Ok(true);
    }
    reset(f).map(|_| false)
}

fn reset(f: &mut File) -> Result<()> {
    use std::io::Seek;
    f.set_len(0).and_then(|_| f.rewind().map(|_| ())).map_err(|e| Error::io("truncate", Path::new("staging file"))(e))
}

#[cfg(unix)]
fn bytes_to_os(c: &[u8]) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(c).to_os_string()
}

#[cfg(not(unix))]
fn bytes_to_os(c: &[u8]) -> std::ffi::OsString {
    String::from_utf8_lossy(c).into_owned().into()
}

#[cfg(unix)]
fn set_mode(f: &File, executable: bool, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    f.set_permissions(fs::Permissions::from_mode(mode)).map_err(Error::io("set permissions", path))
}

#[cfg(not(unix))]
fn set_mode(_: &File, _: bool, _: &Path) -> Result<()> {
    Ok(())
}

/// Directories are 0755 whatever the umask, so a permissive umask cannot
/// leave a release writable by other users.
#[cfg(unix)]
fn set_dir_mode(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(Error::io("set permissions", path))
}

#[cfg(not(unix))]
fn set_dir_mode(_: &Path) -> Result<()> {
    Ok(())
}

/// Whether an existing file or directory of a release can be trusted to
/// stay as it is: owned by this user and writable by no one else.
#[cfg(unix)]
fn owned(m: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.uid() == rustix::process::geteuid().as_raw() && m.mode() & 0o022 == 0
}

#[cfg(not(unix))]
fn owned(_: &fs::Metadata) -> bool {
    true
}

/// Opens an existing file of a release for reading, never through a symlink,
/// and checks the opened handle rather than the path: a regular, singly
/// linked file of `size` bytes that [`owned`] accepts. Anything else is
/// rewritten from verified content instead of being reused.
fn open_owned(path: &Path, size: u64) -> Option<File> {
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // O_NONBLOCK keeps a FIFO planted in place of a file from blocking.
        o.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    }
    #[cfg(not(unix))]
    if !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let f = o.open(path).ok()?;
    let m = f.metadata().ok()?;
    #[cfg(unix)]
    if std::os::unix::fs::MetadataExt::nlink(&m) != 1 {
        return None;
    }
    (m.is_file() && m.len() == size && owned(&m)).then_some(f)
}

#[cfg(unix)]
fn make_symlink(target: &[u8], link: &Path, e: &Entry) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(std::ffi::OsStr::from_bytes(target), link)
        .map_err(|err| collision(e, err).unwrap_or_else(|err| Error::io("create symlink", link)(err)))
}

#[cfg(not(unix))]
fn make_symlink(target: &[u8], link: &Path, e: &Entry) -> Result<()> {
    let target = std::str::from_utf8(target).map_err(|_| Error::InvalidPath {
        path: e.path_lossy(),
        reason: "symlink target is not valid Unicode".into(),
    })?;
    std::os::windows::fs::symlink_file(target.replace('/', "\\"), link).map_err(|err| {
        Error::Unsupported(format!(
            "creating symbolic link {}: {err}; enable Developer Mode or run with the symlink privilege",
            link.display()
        ))
    })
}

/// Maps a validated manifest path to a filesystem path below `root`,
/// rejecting names this platform cannot represent faithfully.
fn join(root: &Path, e: &Entry) -> Result<PathBuf> {
    let mut p = root.to_path_buf();
    for c in e.path.split(|&b| b == b'/') {
        p.push(component(c, e)?);
    }
    Ok(p)
}

#[cfg(unix)]
fn component(c: &[u8], _: &Entry) -> Result<std::ffi::OsString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::OsStr::from_bytes(c).to_os_string())
}

#[cfg(not(unix))]
fn component(c: &[u8], e: &Entry) -> Result<std::ffi::OsString> {
    let bad = |reason: &str| Error::InvalidPath { path: e.path_lossy(), reason: reason.into() };
    let s = std::str::from_utf8(c).map_err(|_| bad("name is not valid Unicode"))?;
    if s.chars().any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || (ch as u32) < 32) {
        return Err(bad("name contains a character Windows does not allow"));
    }
    if s.ends_with('.') || s.ends_with(' ') {
        return Err(bad("name ends with a dot or space"));
    }
    let stem = s.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved {
        return Err(bad("name is reserved on Windows"));
    }
    Ok(s.into())
}

/// Removes a directory tree that WebSnap created. Read-only permissions are
/// not an obstacle because files are restored as owner-writable.
fn remove_tree(path: &Path) -> Result<()> {
    fs::remove_dir_all(path).map_err(Error::io("remove", path))
}
