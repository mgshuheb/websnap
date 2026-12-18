//! Snapshot creation from a directory tree.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use rayon::prelude::*;

use crate::chunk::Profile;
use crate::control::Phase;
use crate::descriptor::Descriptor;
use crate::manifest::{ChunkRef, Entry, EntryKind, Manifest, validate_symlink};
use crate::store::{Compression, Store};
use crate::{Error, ObjectId, Result};

/// Paths excluded by default because they commonly hold credentials or
/// version-control data rather than application output. Exclusions are
/// reported, never silent, and can be overridden with `include`.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "id_rsa",
    "id_rsa.*",
    "id_ed25519",
    "id_ed25519.*",
    "id_ecdsa",
    "id_ecdsa.*",
    ".npmrc",
    ".DS_Store",
];

/// Files larger than this are chunked while streaming instead of being read
/// into memory at once.
const STREAM_THRESHOLD: u64 = 64 << 20;
/// Chunks of a streamed file processed together (about 2 MiB at profile 1).
const STREAM_WINDOW: usize = 32;

#[derive(Debug, Clone)]
pub struct PackOptions {
    pub profile: Profile,
    pub compression: Compression,
    /// Glob patterns to exclude. A pattern without `/` matches a name at any
    /// depth; `*` matches within one component and `**` across components.
    pub exclude: Vec<String>,
    /// Patterns that override exclusions (including the defaults).
    pub include: Vec<String>,
    pub default_excludes: bool,
    /// Exact relative paths left out, whatever the other options say.
    pub skip: Vec<String>,
}

impl Default for PackOptions {
    fn default() -> Self {
        PackOptions {
            profile: crate::chunk::PROFILE_1,
            compression: Compression::Auto,
            exclude: Vec::new(),
            include: Vec::new(),
            default_excludes: true,
            skip: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PackReport {
    pub snapshot: Option<ObjectId>,
    pub manifest: Option<ObjectId>,
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    /// Logical bytes of all files.
    pub bytes: u64,
    /// Blobs referenced by the manifest (after deduplication within it).
    pub blobs: u64,
    /// Blobs that were not yet in the store.
    pub new_blobs: u64,
    /// Bytes written to the store, after compression.
    pub stored_bytes: u64,
    /// Logical bytes whose content was already in the store.
    pub reused_bytes: u64,
    pub excluded: Vec<String>,
    /// Paths of files that look like they contain private keys.
    pub suspicious: Vec<String>,
    pub elapsed_ms: u64,
}

enum Source {
    Dir,
    File { size: u64, executable: bool },
    Symlink(Vec<u8>),
}

struct Item {
    rel: Vec<u8>,
    abs: PathBuf,
    source: Source,
}

/// Packs `dir` into `store`, retains the snapshot and returns its manifest.
pub fn create_snapshot(store: &Store, dir: &Path, opts: &PackOptions) -> Result<(Manifest, PackReport)> {
    let (manifest, mut report) = build(Some(store), dir, opts)?;
    store.commit()?;
    let mid = store.put_manifest(&manifest)?;
    let mut desc = Descriptor::for_manifest(&manifest);
    // Re-packing identical content keeps what was attached to the snapshot
    // since: signatures (which sign the snapshot identity) and runtime notes.
    if let Ok(prev) = store.get_descriptor(&desc.snapshot) {
        desc.signatures = prev.signatures;
        desc.runtime = prev.runtime;
    }
    store.put_descriptor(&desc)?;
    store.record_history(&desc.snapshot, "pack")?;
    report.manifest = Some(mid);
    report.snapshot = Some(desc.snapshot);
    Ok((manifest, report))
}

/// Computes the manifest of `dir` without writing anything.
pub fn scan(dir: &Path, opts: &PackOptions) -> Result<(Manifest, PackReport)> {
    build(None, dir, opts)
}

fn build(store: Option<&Store>, dir: &Path, opts: &PackOptions) -> Result<(Manifest, PackReport)> {
    let start = Instant::now();
    let meta = fs::metadata(dir).map_err(Error::io("read", dir))?;
    if !meta.is_dir() {
        return Err(Error::InvalidArgument(format!("{} is not a directory", dir.display())));
    }
    let limits = store.map(|s| s.limits().clone()).unwrap_or_default();
    let mut report = PackReport::default();
    let mut items = Vec::new();
    walk(dir, Vec::new(), opts, &mut items, &mut report)?;
    items.sort_by(|a, b| a.rel.cmp(&b.rel));
    if items.len() as u64 > limits.max_entries {
        return Err(Error::LimitExceeded(format!("{} entries; limit is {}", items.len(), limits.max_entries)));
    }

    let control = store.map(|s| s.control().clone()).unwrap_or_default();
    let total = items.iter().map(|i| if let Source::File { size, .. } = i.source { size } else { 0 }).sum();
    control.begin(Phase::Pack, total);
    let results: Vec<Result<(Entry, FileStats)>> = crate::par::install(|| {
        items
            .par_iter()
            .map(|item| {
                let kind = match &item.source {
                    Source::Dir => (EntryKind::Dir, FileStats::default()),
                    Source::Symlink(t) => (EntryKind::Symlink { target: t.clone() }, FileStats::default()),
                    Source::File { size, executable } => {
                        control.check()?;
                        let (content, chunks, size, stats) = pack_file(store, &item.abs, *size, opts)?;
                        control.advance(size)?;
                        (EntryKind::File { executable: *executable, size, content, chunks }, stats)
                    }
                };
                Ok((Entry { path: item.rel.clone(), kind: kind.0 }, kind.1))
            })
            .collect()
    });

    let mut entries = Vec::with_capacity(results.len());
    for r in results {
        let (entry, stats) = r?;
        report.new_blobs += stats.new_blobs;
        report.stored_bytes += stats.stored_bytes;
        report.reused_bytes += stats.reused_bytes;
        if stats.suspicious {
            report.suspicious.push(entry.path_lossy());
        }
        entries.push(entry);
    }
    let manifest = Manifest { profile: opts.profile.id, entries };
    manifest.validate(&limits)?;
    let s = manifest.stats();
    report.files = s.files;
    report.dirs = s.dirs;
    report.symlinks = s.symlinks;
    report.bytes = s.bytes;
    report.blobs = manifest.unique_blobs().len() as u64;
    report.elapsed_ms = start.elapsed().as_millis() as u64;
    Ok((manifest, report))
}

fn walk(dir: &Path, prefix: Vec<u8>, opts: &PackOptions, out: &mut Vec<Item>, report: &mut PackReport) -> Result<()> {
    for e in fs::read_dir(dir).map_err(Error::io("read directory", dir))? {
        let e = e.map_err(Error::io("read directory", dir))?;
        let abs = e.path();
        let name = name_bytes(&e.file_name(), &abs)?;
        let mut rel = prefix.clone();
        if !rel.is_empty() {
            rel.push(b'/');
        }
        rel.extend_from_slice(&name);
        let rel_str = String::from_utf8_lossy(&rel).into_owned();
        if is_excluded(&rel_str, opts) {
            report.excluded.push(rel_str);
            continue;
        }
        let meta = fs::symlink_metadata(&abs).map_err(Error::io("read metadata", &abs))?;
        let ft = meta.file_type();
        let source = if ft.is_dir() {
            Source::Dir
        } else if ft.is_file() {
            Source::File { size: meta.len(), executable: is_executable(&meta) }
        } else if ft.is_symlink() {
            let target = fs::read_link(&abs).map_err(Error::io("read link", &abs))?;
            let target = name_bytes(target.as_os_str(), &abs)?;
            validate_symlink(&rel, &target).map_err(|reason| Error::InvalidPath {
                path: rel_str.clone(),
                reason: format!("{reason}; only relative links within the artifact are supported"),
            })?;
            Source::Symlink(target)
        } else {
            return Err(Error::Unsupported(format!(
                "{} is not a regular file, directory or symbolic link",
                abs.display()
            )));
        };
        let is_dir = matches!(source, Source::Dir);
        out.push(Item { rel: rel.clone(), abs: abs.clone(), source });
        if is_dir {
            walk(&abs, rel, opts, out, report)?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct FileStats {
    new_blobs: u64,
    stored_bytes: u64,
    reused_bytes: u64,
    suspicious: bool,
}

fn put(store: Option<&Store>, id: &ObjectId, data: &[u8], opts: &PackOptions, stats: &mut FileStats) -> Result<()> {
    let Some(store) = store else { return Ok(()) };
    let written = store.put_blob(id, data, opts.compression)?;
    if written > 0 || (data.is_empty() && !store.has_blob(id)) {
        stats.new_blobs += 1;
        stats.stored_bytes += written;
    } else {
        stats.reused_bytes += data.len() as u64;
    }
    Ok(())
}

/// Markers of private keys: PEM blocks and WebSnap's own signing keys.
const SECRET_MARKERS: [&[u8]; 2] = [b"PRIVATE KEY-----", crate::sign::SECRET_PREFIX.as_bytes()];
const SECRET_MARKER_SPAN: usize = {
    let (a, b) = (SECRET_MARKERS[0].len(), SECRET_MARKERS[1].len());
    if a > b { a - 1 } else { b - 1 }
};

fn looks_secret(data: &[u8]) -> bool {
    SECRET_MARKERS.iter().any(|m| memchr::memmem::find(data, m).is_some())
}

fn pack_file(
    store: Option<&Store>,
    path: &Path,
    expected: u64,
    opts: &PackOptions,
) -> Result<(ObjectId, Vec<ChunkRef>, u64, FileStats)> {
    let mut stats = FileStats::default();
    let changed = || Error::Conflict(format!("{} changed while it was being packed", path.display()));
    // The walk saw a regular file here; if it has since been replaced by a
    // link (to something outside the tree) or a FIFO, do not read that.
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32);
    }
    let mut f = match open.open(path) {
        Ok(f) => f,
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) => return Err(changed()),
        Err(e) => return Err(Error::io("open", path)(e)),
    };
    let before = f.metadata().map_err(Error::io("read metadata", path))?;
    if !before.is_file() || before.len() != expected {
        return Err(changed());
    }
    let (content, chunks, size) = if expected <= STREAM_THRESHOLD {
        let mut data = Vec::with_capacity(expected as usize);
        (&mut f).take(expected + 1).read_to_end(&mut data).map_err(Error::io("read", path))?;
        if data.len() as u64 != expected {
            return Err(changed());
        }
        stats.suspicious = looks_secret(&data);
        let cuts = opts.profile.cut(&data);
        if cuts.len() == 1 {
            let id = ObjectId::blob(&data);
            put(store, &id, &data, opts, &mut stats)?;
            (id, Vec::new(), expected)
        } else {
            let chunk_results: Vec<Result<(ChunkRef, FileStats)>> = crate::par::install(|| {
                cuts.par_iter()
                    .map(|&(off, len)| {
                        let piece = &data[off..off + len];
                        let id = ObjectId::blob(piece);
                        let mut s = FileStats::default();
                        put(store, &id, piece, opts, &mut s)?;
                        Ok((ChunkRef { id, len: len as u32 }, s))
                    })
                    .collect()
            });
            let mut chunks = Vec::with_capacity(cuts.len());
            for r in chunk_results {
                let (c, s) = r?;
                stats.new_blobs += s.new_blobs;
                stats.stored_bytes += s.stored_bytes;
                stats.reused_bytes += s.reused_bytes;
                chunks.push(c);
            }
            (ObjectId::blob_parallel(&data), chunks, expected)
        }
    } else {
        let p = &opts.profile;
        let mut hasher = ObjectId::blob_hasher();
        let mut chunks = Vec::new();
        let mut size = 0u64;
        // Chunk boundaries are found sequentially; hashing and compressing
        // the chunks of a window runs in parallel.
        let mut window: Vec<Vec<u8>> = Vec::with_capacity(STREAM_WINDOW);
        let mut tail = Vec::new();
        let flush = |window: &mut Vec<Vec<u8>>, chunks: &mut Vec<ChunkRef>, stats: &mut FileStats| -> Result<()> {
            let results: Vec<Result<(ChunkRef, FileStats)>> = crate::par::install(|| {
                window
                    .par_iter()
                    .map(|piece| {
                        let id = ObjectId::blob(piece);
                        let mut s = FileStats::default();
                        put(store, &id, piece, opts, &mut s)?;
                        Ok((ChunkRef { id, len: piece.len() as u32 }, s))
                    })
                    .collect()
            });
            for r in results {
                let (c, s) = r?;
                stats.new_blobs += s.new_blobs;
                stats.stored_bytes += s.stored_bytes;
                stats.reused_bytes += s.reused_bytes;
                chunks.push(c);
            }
            window.clear();
            Ok(())
        };
        let stream = fastcdc::v2020::StreamCDC::with_level(
            &mut f,
            p.min_size as usize,
            p.avg_size as usize,
            p.max_size as usize,
            fastcdc::v2020::Normalization::Level1,
        );
        for chunk in stream {
            let chunk = chunk.map_err(|e| Error::io("read", path)(std::io::Error::other(e.to_string())))?;
            hasher.update(&chunk.data);
            if !stats.suspicious {
                // Also catch a marker that straddles two chunks.
                let head = &chunk.data[..chunk.data.len().min(SECRET_MARKER_SPAN)];
                tail.extend_from_slice(head);
                stats.suspicious = looks_secret(&tail) || looks_secret(&chunk.data);
                tail.clear();
                let from = chunk.data.len().saturating_sub(SECRET_MARKER_SPAN);
                tail.extend_from_slice(&chunk.data[from..]);
            }
            size += chunk.length as u64;
            window.push(chunk.data);
            if window.len() == STREAM_WINDOW {
                flush(&mut window, &mut chunks, &mut stats)?;
            }
        }
        flush(&mut window, &mut chunks, &mut stats)?;
        if size != expected {
            return Err(changed());
        }
        (ObjectId(*hasher.finalize().as_bytes()), chunks, size)
    };
    let after = fs::metadata(path).map_err(Error::io("read metadata", path))?;
    if after.len() != before.len() || mtime(&after) != mtime(&before) {
        return Err(changed());
    }
    Ok((content, chunks, size, stats))
}

fn mtime(m: &fs::Metadata) -> Option<SystemTime> {
    m.modified().ok()
}

#[cfg(unix)]
fn is_executable(m: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    m.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
pub(crate) fn name_bytes(name: &std::ffi::OsStr, _ctx: &Path) -> Result<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt;
    Ok(name.as_bytes().to_vec())
}

#[cfg(not(unix))]
pub(crate) fn name_bytes(name: &std::ffi::OsStr, ctx: &Path) -> Result<Vec<u8>> {
    let s = name.to_str().ok_or_else(|| Error::InvalidPath {
        path: ctx.display().to_string(),
        reason: "name is not valid Unicode".into(),
    })?;
    Ok(s.replace('\\', "/").into_bytes())
}

fn is_excluded(rel: &str, opts: &PackOptions) -> bool {
    if opts.skip.iter().any(|s| s == rel) {
        return true;
    }
    let matches = |p: &str| {
        if p.contains('/') {
            glob_match(p.trim_end_matches('/').as_bytes(), rel.as_bytes())
        } else {
            let name = rel.rsplit('/').next().unwrap_or(rel);
            glob_match(p.as_bytes(), name.as_bytes())
        }
    };
    if opts.include.iter().any(|p| matches(p)) {
        return false;
    }
    opts.exclude.iter().any(|p| matches(p)) || (opts.default_excludes && DEFAULT_EXCLUDES.iter().any(|p| matches(p)))
}

/// Glob matching where `*` does not cross `/` and `**` does.
pub fn glob_match(pat: &[u8], text: &[u8]) -> bool {
    match pat.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) if rest.first() == Some(&b'*') => {
            let rest = rest[1..].strip_prefix(b"/").unwrap_or(&rest[1..]);
            (0..=text.len()).any(|i| glob_match(rest, &text[i..]))
        }
        Some((b'*', rest)) => {
            for i in 0..=text.len() {
                if glob_match(rest, &text[i..]) {
                    return true;
                }
                if text.get(i) == Some(&b'/') {
                    break;
                }
            }
            false
        }
        Some((b'?', rest)) => matches!(text.split_first(), Some((c, t)) if *c != b'/' && glob_match(rest, t)),
        Some((c, rest)) => matches!(text.split_first(), Some((t0, t)) if t0 == c && glob_match(rest, t)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_file_replaced_by_a_link_after_the_walk_is_not_read() {
        let dir = std::env::temp_dir().join(format!("websnap-pack-swap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let outside = dir.join("outside");
        fs::write(&outside, b"secret").unwrap();
        // The walk saw a 6-byte file; it is now a link to one of the same size.
        let swapped = dir.join("swapped");
        std::os::unix::fs::symlink(&outside, &swapped).unwrap();
        let Err(e) = pack_file(None, &swapped, 6, &PackOptions::default()) else { panic!("the link was read") };
        assert!(e.to_string().contains("changed while it was being packed"), "{e}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn globs() {
        assert!(glob_match(b"*.pem", b"server.pem"));
        assert!(!glob_match(b"*.pem", b"a/server.pem"));
        assert!(glob_match(b"**/*.map", b"a/b/c.js.map"));
        assert!(glob_match(b"assets/**", b"assets/x/y"));
        assert!(glob_match(b".env.*", b".env.local"));
        assert!(!glob_match(b".env.*", b".env"));
        assert!(glob_match(b"a?c", b"abc"));
    }

    #[test]
    fn exclusion_rules() {
        let opts = PackOptions::default();
        assert!(is_excluded(".git", &opts));
        assert!(is_excluded("sub/.env.production", &opts));
        assert!(!is_excluded("index.html", &opts));
        assert!(is_excluded("release.key", &opts));
        assert!(is_excluded("config/master.key", &opts));
        let opts = PackOptions { include: vec![".env".into()], ..Default::default() };
        assert!(!is_excluded(".env", &opts));
    }
}
