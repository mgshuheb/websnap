//! Artifact reconstruction and atomic publication.
//!
//! Content is reconstructed in a fresh staging directory next to the output,
//! every file is verified against its content identity while it is written,
//! and the complete tree is published with a rename. A failed or interrupted
//! restore leaves any previously published artifact untouched.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rayon::prelude::*;

use crate::manifest::{Entry, EntryKind, Manifest};
use crate::store::{Store, sync_dir, sync_filesystem};
use crate::{Error, ObjectId, Result};

#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    /// Replace an existing output directory. The previous directory is moved
    /// aside, the new one renamed into place, and the old one deleted.
    pub replace: bool,
}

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
        return Err(Error::Conflict(format!(
            "{} already exists; pass replace to overwrite it",
            output.display()
        )));
    }
    let staging = staging_path(output)?;
    let result = materialize(store, manifest, &staging);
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
        return Err(Error::InvalidArgument(format!(
            "parent directory of {} does not exist",
            output.display()
        )));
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
    fs::create_dir(dest).map_err(Error::io("create directory", dest))?;
    for e in &manifest.entries {
        if matches!(e.kind, EntryKind::Dir) {
            let p = join(dest, e)?;
            fs::create_dir(&p)
                .map_err(|err| collision(e, err).unwrap_or_else(|err| Error::io("create directory", &p)(err)))?;
        }
    }
    // Where the whole filesystem can be flushed with one call, files are not
    // synced individually.
    let per_file_sync = store.durable() && !cfg!(target_os = "linux");
    manifest
        .entries
        .par_iter()
        .filter(|e| matches!(e.kind, EntryKind::File { .. }))
        .try_for_each(|e| write_file(store, e, dest, per_file_sync))?;
    for e in &manifest.entries {
        if let EntryKind::Symlink { target } = &e.kind {
            make_symlink(target, &join(dest, e)?, e)?;
        }
    }
    if store.durable() && !sync_filesystem(dest)? {
        for e in &manifest.entries {
            if matches!(e.kind, EntryKind::Dir) {
                sync_dir(&join(dest, e)?)?;
            }
        }
        sync_dir(dest)?;
    }
    Ok(())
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

fn write_file(store: &Store, e: &Entry, dest: &Path, sync: bool) -> Result<()> {
    let EntryKind::File {
        executable,
        size,
        content,
        chunks,
    } = &e.kind
    else {
        unreachable!()
    };
    let path = join(dest, e)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
        .map_err(|err| collision(e, err).unwrap_or_else(|err| Error::io("create", &path)(err)))?;
    if chunks.is_empty() {
        // The blob identity is the content identity, and get_blob verifies it.
        let data = store.get_blob(content)?;
        if data.len() as u64 != *size {
            return Err(Error::CorruptObject {
                id: *content,
                reason: "size differs from manifest".into(),
            });
        }
        f.write_all(&data).map_err(Error::io("write", &path))?;
    } else {
        let mut hasher = ObjectId::blob_hasher();
        for c in chunks {
            let data = store.get_blob(&c.id)?;
            if data.len() != c.len as usize {
                return Err(Error::CorruptObject {
                    id: c.id,
                    reason: "length differs from manifest".into(),
                });
            }
            hasher.update(&data);
            f.write_all(&data).map_err(Error::io("write", &path))?;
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

#[cfg(unix)]
fn set_mode(f: &File, executable: bool, path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    f.set_permissions(fs::Permissions::from_mode(mode))
        .map_err(Error::io("set permissions", path))
}

#[cfg(not(unix))]
fn set_mode(_: &File, _: bool, _: &Path) -> Result<()> {
    Ok(())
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
    let bad = |reason: &str| Error::InvalidPath {
        path: e.path_lossy(),
        reason: reason.into(),
    };
    let s = std::str::from_utf8(c).map_err(|_| bad("name is not valid Unicode"))?;
    if s.chars()
        .any(|ch| matches!(ch, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || (ch as u32) < 32)
    {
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
