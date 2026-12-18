//! Snapshot manifests: the canonical description of an artifact tree.
//!
//! A manifest lists every entry of the artifact in byte-wise path order. Its
//! identity covers the physical chunk layout; the *snapshot* identity covers
//! only the logical tree (paths, types, modes, sizes, content and link
//! targets), so the same tree packed under different chunking profiles has
//! one snapshot identity. See `spec/snapshot.md`.

use std::collections::{HashMap, HashSet};

use crate::cbor::{self, Value};
use crate::id::{ObjectId, domain};
use crate::{Error, Limits, Result};

pub const FORMAT_VERSION: u64 = 1;

/// A reference to one content-defined chunk of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkRef {
    pub id: ObjectId,
    pub len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    Dir,
    File {
        executable: bool,
        size: u64,
        /// BLAKE3 blob identity of the complete file contents.
        content: ObjectId,
        /// Chunk layout. Empty when the file is stored as a single blob whose
        /// identity is `content`.
        chunks: Vec<ChunkRef>,
    },
    Symlink {
        target: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Relative, `/`-separated path. Never empty, never absolute.
    pub path: Vec<u8>,
    pub kind: EntryKind,
}

impl Entry {
    pub fn path_lossy(&self) -> String {
        String::from_utf8_lossy(&self.path).into_owned()
    }

    /// Blobs needed to reconstruct this entry, with their lengths.
    pub fn blobs(&self) -> impl Iterator<Item = (ObjectId, u64)> + '_ {
        let (single, chunks) = match &self.kind {
            EntryKind::File { content, chunks, size, .. } if chunks.is_empty() => {
                (Some((*content, *size)), &chunks[..])
            }
            EntryKind::File { chunks, .. } => (None, &chunks[..]),
            _ => (None, &[][..]),
        };
        single.into_iter().chain(chunks.iter().map(|c| (c.id, c.len as u64)))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Chunking profile used to produce the layout (see [`crate::chunk`]).
    pub profile: u64,
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct ManifestStats {
    pub files: u64,
    pub dirs: u64,
    pub symlinks: u64,
    /// Total logical file bytes.
    pub bytes: u64,
    /// Number of blob references (chunks and whole-file blobs).
    pub blob_refs: u64,
}

impl Manifest {
    pub fn encode(&self) -> Vec<u8> {
        cbor::encode(&self.to_value(true))
    }

    /// Canonical encoding of the logical tree, without chunk layout.
    pub fn encode_tree(&self) -> Vec<u8> {
        cbor::encode(&self.to_value(false))
    }

    pub fn id(&self) -> ObjectId {
        ObjectId::hash(domain::MANIFEST, &self.encode())
    }

    pub fn snapshot_id(&self) -> ObjectId {
        ObjectId::hash(domain::SNAPSHOT, &self.encode_tree())
    }

    fn to_value(&self, layout: bool) -> Value {
        let entries = self.entries.iter().map(|e| entry_value(e, layout)).collect();
        let mut map = vec![(0, Value::Uint(FORMAT_VERSION))];
        if layout {
            map.push((1, Value::Uint(self.profile)));
        }
        map.push((2, Value::Array(entries)));
        Value::Map(map)
    }

    /// Decodes and fully validates a manifest.
    pub fn decode(bytes: &[u8], limits: &Limits) -> Result<Manifest> {
        if bytes.len() as u64 > limits.max_manifest_bytes {
            return Err(Error::LimitExceeded(format!(
                "manifest is {} bytes; limit is {}",
                bytes.len(),
                limits.max_manifest_bytes
            )));
        }
        let invalid = |e: cbor::DecodeError| Error::InvalidManifest(e.0.to_string());
        // Decoded straight into entries: a generic value tree would let a
        // small, highly compressible manifest claim many times its size in
        // memory before any limit is checked.
        let mut r = cbor::Reader::new(bytes);
        let mut prev = None;
        let (mut version_seen, mut profile, mut entries) = (false, None, None);
        for _ in 0..r.map().map_err(invalid)? {
            match r.key(&mut prev).map_err(invalid)? {
                0 => {
                    let version = r.uint().map_err(invalid)?;
                    if version != FORMAT_VERSION {
                        return Err(Error::Unsupported(format!("manifest format version {version}")));
                    }
                    version_seen = true;
                }
                1 => profile = Some(r.uint().map_err(invalid)?),
                2 => {
                    let n = r.array().map_err(invalid)?;
                    if n as u64 > limits.max_entries {
                        return Err(Error::LimitExceeded(format!(
                            "manifest has {n} entries; limit is {}",
                            limits.max_entries
                        )));
                    }
                    let mut list = Vec::with_capacity(n.min(1 << 16));
                    for _ in 0..n {
                        list.push(decode_entry(&mut r).map_err(invalid)?);
                    }
                    entries = Some(list);
                }
                _ => return Err(invalid(cbor::DecodeError("unknown map key"))),
            }
        }
        r.finish().map_err(invalid)?;
        let (true, Some(profile), Some(entries)) = (version_seen, profile, entries) else {
            return Err(invalid(cbor::DecodeError("missing required map key")));
        };
        let manifest = Manifest { profile, entries };
        manifest.validate(limits)?;
        Ok(manifest)
    }

    /// Checks every structural rule of the format. Decoding always calls this;
    /// builders call it before publishing a manifest.
    pub fn validate(&self, limits: &Limits) -> Result<()> {
        let profile = crate::chunk::Profile::from_id(self.profile)
            .ok_or_else(|| Error::Unsupported(format!("chunking profile {}", self.profile)))?;
        let mut dirs: HashSet<&[u8]> = HashSet::new();
        let mut prev: Option<&[u8]> = None;
        let mut total: u64 = 0;
        for e in &self.entries {
            let bad = |reason: &str| Error::InvalidPath { path: e.path_lossy(), reason: reason.to_string() };
            validate_path(&e.path, limits).map_err(bad)?;
            if prev.is_some_and(|p| p >= &e.path[..]) {
                return Err(Error::InvalidManifest(format!(
                    "entries are not strictly sorted or contain a duplicate at {:?}",
                    e.path_lossy()
                )));
            }
            prev = Some(&e.path);
            if let Some(slash) = e.path.iter().rposition(|&b| b == b'/')
                && !dirs.contains(&e.path[..slash])
            {
                return Err(bad("parent is not a directory entry of this manifest"));
            }
            match &e.kind {
                EntryKind::Dir => {
                    dirs.insert(&e.path);
                }
                EntryKind::Symlink { target } => {
                    validate_symlink(&e.path, target).map_err(bad)?;
                }
                EntryKind::File { size, content, chunks, .. } => {
                    total = total
                        .checked_add(*size)
                        .ok_or_else(|| Error::LimitExceeded("total artifact size overflows".into()))?;
                    if *size > limits.max_file_size {
                        return Err(Error::LimitExceeded(format!(
                            "file {:?} is {size} bytes; limit is {}",
                            e.path_lossy(),
                            limits.max_file_size
                        )));
                    }
                    if chunks.is_empty() {
                        if *size > profile.whole_file_max() as u64 {
                            return Err(Error::InvalidManifest(format!(
                                "file {:?} exceeds the single-blob size of its profile",
                                e.path_lossy()
                            )));
                        }
                    } else {
                        if chunks.len() < 2 {
                            return Err(Error::InvalidManifest(format!(
                                "file {:?} lists a single chunk; it must use its content identity",
                                e.path_lossy()
                            )));
                        }
                        let mut sum: u64 = 0;
                        for c in chunks {
                            if c.len == 0 || c.len > profile.max_size {
                                return Err(Error::InvalidManifest(format!(
                                    "file {:?} has a chunk of invalid length {}",
                                    e.path_lossy(),
                                    c.len
                                )));
                            }
                            sum += c.len as u64;
                        }
                        if sum != *size {
                            return Err(Error::InvalidManifest(format!(
                                "chunk lengths of {:?} do not add up to its size",
                                e.path_lossy()
                            )));
                        }
                    }
                    let _ = content;
                }
            }
        }
        if total > limits.max_total_size {
            return Err(Error::LimitExceeded(format!("artifact is {total} bytes; limit is {}", limits.max_total_size)));
        }
        self.validate_link_chains()
    }

    /// A lexical check of one target is only sound if the walk never passes
    /// *through* a symlink of the artifact: `d -> .` plus `e -> d/d/../../x`
    /// resolves outside the root on disk although each target stays inside
    /// on paper. Every component a target walks through (all but its last)
    /// must therefore be a directory entry of the artifact, byte for byte.
    /// Comparing against directories rather than looking for symlinks keeps
    /// this sound where the filesystem folds case or normalizes Unicode:
    /// `L/...` walks through a symlink `l` on such a filesystem, and is
    /// refused because no directory is called `L`.
    fn validate_link_chains(&self) -> Result<()> {
        if !self.entries.iter().any(|e| matches!(e.kind, EntryKind::Symlink { .. })) {
            return Ok(());
        }
        // Directories as a tree of numbers (0 is the root), so each step of
        // a walk costs one lookup of one name, not a lookup of the whole
        // path walked so far.
        fn parent(p: &[u8]) -> (&[u8], usize) {
            match p.iter().rposition(|&b| b == b'/') {
                Some(i) => (&p[..i], i + 1),
                None => (b"", 0),
            }
        }
        let mut ids: HashMap<&[u8], usize> = HashMap::new();
        ids.insert(b"", 0);
        for e in &self.entries {
            if matches!(e.kind, EntryKind::Dir) {
                let next = ids.len();
                ids.entry(&e.path[..]).or_insert(next);
            }
        }
        let mut children: HashMap<(usize, &[u8]), usize> = HashMap::new();
        for e in &self.entries {
            if !matches!(e.kind, EntryKind::Dir) {
                continue;
            }
            let (up, name_at) = parent(&e.path);
            if let Some(&p) = ids.get(up) {
                children.insert((p, &e.path[name_at..]), ids[&e.path[..]]);
            }
        }
        let refused = |e: &Entry| Error::InvalidPath {
            path: e.path_lossy(),
            reason: "symlink target passes through something other than a directory of the artifact".into(),
        };
        let mut stack: Vec<usize> = Vec::new();
        for e in &self.entries {
            let EntryKind::Symlink { target } = &e.kind else { continue };
            let (up, _) = parent(&e.path);
            stack.clear();
            stack.push(0);
            // The link's own directory and the ones above it, so that `..`
            // goes back up through directories already known to exist.
            if !up.is_empty() {
                for c in up.split(|&b| b == b'/') {
                    let top = *stack.last().expect("root");
                    stack.push(*children.get(&(top, c)).ok_or_else(|| refused(e))?);
                }
            }
            let comps: Vec<&[u8]> = target.split(|&b| b == b'/').filter(|c| !c.is_empty() && *c != b".").collect();
            let Some((_, through)) = comps.split_last() else { continue };
            for c in through {
                if *c == b".." {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    continue;
                }
                let top = *stack.last().expect("root");
                stack.push(*children.get(&(top, *c)).ok_or_else(|| refused(e))?);
            }
        }
        Ok(())
    }

    pub fn stats(&self) -> ManifestStats {
        let mut s = ManifestStats::default();
        for e in &self.entries {
            match &e.kind {
                EntryKind::Dir => s.dirs += 1,
                EntryKind::Symlink { .. } => s.symlinks += 1,
                EntryKind::File { size, chunks, .. } => {
                    s.files += 1;
                    s.bytes += size;
                    s.blob_refs += chunks.len().max(1) as u64;
                }
            }
        }
        s
    }

    /// Distinct blobs referenced by the manifest, with lengths.
    pub fn unique_blobs(&self) -> Vec<(ObjectId, u64)> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for e in &self.entries {
            for (id, len) in e.blobs() {
                if seen.insert(id) {
                    out.push((id, len));
                }
            }
        }
        out
    }
}

fn entry_value(e: &Entry, layout: bool) -> Value {
    let mut map = vec![(0, Value::Bytes(e.path.clone()))];
    match &e.kind {
        EntryKind::Dir => map.push((1, Value::Uint(0))),
        EntryKind::File { executable, size, content, chunks } => {
            map.push((1, Value::Uint(1)));
            if *executable {
                map.push((2, Value::Bool(true)));
            }
            map.push((3, Value::Uint(*size)));
            map.push((4, Value::Bytes(content.0.to_vec())));
            if layout && !chunks.is_empty() {
                let list = chunks
                    .iter()
                    .map(|c| Value::Array(vec![Value::Bytes(c.id.0.to_vec()), Value::Uint(c.len as u64)]))
                    .collect();
                map.push((6, Value::Array(list)));
            }
        }
        EntryKind::Symlink { target } => {
            map.push((1, Value::Uint(2)));
            map.push((5, Value::Bytes(target.clone())));
        }
    }
    Value::Map(map)
}

fn decode_entry(r: &mut cbor::Reader<'_>) -> std::result::Result<Entry, cbor::DecodeError> {
    use cbor::DecodeError as E;
    let id = |b: &[u8]| ObjectId::from_slice(b).ok_or(E("identity must be 32 bytes"));
    let mut prev = None;
    let (mut path, mut kind, mut executable, mut size, mut content, mut target, mut chunks) =
        (None, None, None, None, None, None, None);
    for _ in 0..r.map()? {
        match r.key(&mut prev)? {
            0 => path = Some(r.bytes()?.to_vec()),
            1 => kind = Some(r.uint()?),
            2 => executable = Some(r.bool()?),
            3 => size = Some(r.uint()?),
            4 => content = Some(id(r.bytes()?)?),
            5 => target = Some(r.bytes()?.to_vec()),
            6 => {
                let n = r.array()?;
                // A whole-file blob omits the key, so a list here has at
                // least two chunks: anything else has a second encoding.
                if n < 2 {
                    return Err(E("chunk list must have at least two chunks"));
                }
                let mut list = Vec::with_capacity(n.min(1 << 12));
                for _ in 0..n {
                    if r.array()? != 2 {
                        return Err(E("chunk reference must be [id, length]"));
                    }
                    let cid = id(r.bytes()?)?;
                    let len = u32::try_from(r.uint()?).map_err(|_| E("chunk too large"))?;
                    list.push(ChunkRef { id: cid, len });
                }
                chunks = Some(list);
            }
            _ => return Err(E("unknown map key")),
        }
    }
    let path = path.ok_or(E("missing required map key"))?;
    let kind = match kind.ok_or(E("missing required map key"))? {
        0 if executable.is_none() && size.is_none() && content.is_none() && target.is_none() && chunks.is_none() => {
            EntryKind::Dir
        }
        1 if target.is_none() => {
            if executable == Some(false) {
                return Err(E("executable flag must be omitted when false"));
            }
            EntryKind::File {
                executable: executable.is_some(),
                size: size.ok_or(E("missing required map key"))?,
                content: content.ok_or(E("missing required map key"))?,
                chunks: chunks.unwrap_or_default(),
            }
        }
        2 if executable.is_none() && size.is_none() && content.is_none() && chunks.is_none() => {
            EntryKind::Symlink { target: target.ok_or(E("missing required map key"))? }
        }
        0..=2 => return Err(E("unknown map key")),
        _ => return Err(E("unknown entry type")),
    };
    Ok(Entry { path, kind })
}

/// Validates a manifest path: relative, `/`-separated, no empty, `.` or `..`
/// components, no NUL bytes.
pub fn validate_path(path: &[u8], limits: &Limits) -> std::result::Result<(), &'static str> {
    if path.is_empty() {
        return Err("path is empty");
    }
    if path.len() > limits.max_path_len {
        return Err("path is too long");
    }
    if path.contains(&0) {
        return Err("path contains a NUL byte");
    }
    if path[0] == b'/' {
        return Err("path is absolute");
    }
    let mut depth = 0;
    for c in path.split(|&b| b == b'/') {
        match c {
            b"" => return Err("path contains an empty component"),
            b"." | b".." => return Err("path contains a relative component"),
            _ if c.len() > 255 => return Err("path component is longer than 255 bytes"),
            _ => {}
        }
        depth += 1;
    }
    if depth > limits.max_path_depth {
        return Err("path is nested too deeply");
    }
    Ok(())
}

/// A symlink target must be relative and, resolved lexically from the link's
/// directory, must stay within the snapshot root.
pub fn validate_symlink(path: &[u8], target: &[u8]) -> std::result::Result<(), &'static str> {
    if target.is_empty() {
        return Err("symlink target is empty");
    }
    if target.len() > 4096 {
        return Err("symlink target is too long");
    }
    if target.contains(&0) {
        return Err("symlink target contains a NUL byte");
    }
    if target[0] == b'/' || target.contains(&b'\\') || target.get(1) == Some(&b':') {
        return Err("symlink target is absolute or not portable");
    }
    let mut depth: i64 = path.iter().filter(|&&b| b == b'/').count() as i64;
    for c in target.split(|&b| b == b'/') {
        match c {
            b"" | b"." => {}
            b".." => {
                depth -= 1;
                if depth < 0 {
                    return Err("symlink target escapes the snapshot root");
                }
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, data: &[u8]) -> Entry {
        Entry {
            path: path.as_bytes().to_vec(),
            kind: EntryKind::File {
                executable: false,
                size: data.len() as u64,
                content: ObjectId::blob(data),
                chunks: vec![],
            },
        }
    }

    fn dir(path: &str) -> Entry {
        Entry { path: path.as_bytes().to_vec(), kind: EntryKind::Dir }
    }

    fn sample() -> Manifest {
        Manifest { profile: 1, entries: vec![dir("a"), file("a/b.js", b"x"), file("c", b"")] }
    }

    #[test]
    fn encode_decode_round_trip() {
        let m = sample();
        let bytes = m.encode();
        let back = Manifest::decode(&bytes, &Limits::default()).unwrap();
        assert_eq!(back, m);
        assert_eq!(back.encode(), bytes);
    }

    #[test]
    fn short_chunk_lists_are_refused() {
        // `6: []` or a single chunk would decode to the same manifest as no
        // key 6, giving one tree two encodings.
        let e = file("c", b"x");
        let EntryKind::File { content, .. } = &e.kind else { unreachable!() };
        for list in [vec![], vec![Value::Array(vec![Value::Bytes(content.0.to_vec()), Value::Uint(1)])]] {
            let mut entry = entry_value(&e, true);
            let Value::Map(m) = &mut entry else { unreachable!() };
            m.push((6, Value::Array(list)));
            let doc =
                Value::Map(vec![(0, Value::Uint(FORMAT_VERSION)), (1, Value::Uint(1)), (2, Value::Array(vec![entry]))]);
            assert!(Manifest::decode(&cbor::encode(&doc), &Limits::default()).is_err());
        }
    }

    #[test]
    fn snapshot_identity_ignores_layout() {
        let mut a = sample();
        let mut b = sample();
        a.profile = 1;
        b.profile = 2;
        assert_eq!(a.snapshot_id(), b.snapshot_id());
        assert_ne!(a.id(), b.id());
    }

    #[test]
    fn rejects_unsorted_and_orphans() {
        let l = Limits::default();
        let m = Manifest { profile: 1, entries: vec![file("b", b""), file("a", b"")] };
        assert!(m.validate(&l).is_err());
        let m = Manifest { profile: 1, entries: vec![file("a/b", b"")] };
        assert!(m.validate(&l).is_err());
        let m = Manifest { profile: 1, entries: vec![file("a", b""), file("a/b", b"")] };
        assert!(m.validate(&l).is_err(), "file cannot be a parent");
    }

    #[test]
    fn path_rules() {
        let l = Limits::default();
        for bad in [&b""[..], b"/etc", b"a//b", b"a/../b", b"./a", b"a/", b"a\0b"] {
            assert!(validate_path(bad, &l).is_err(), "{bad:?}");
        }
        for good in [&b"a"[..], b"a/b c/\xff\xfe", b".env", b"..a"] {
            assert!(validate_path(good, &l).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn symlink_rules() {
        assert!(validate_symlink(b"a/link", b"../b").is_ok());
        assert!(validate_symlink(b"a/link", b"../../b").is_err());
        assert!(validate_symlink(b"link", b"/etc/passwd").is_err());
        assert!(validate_symlink(b"link", b"x/../../y").is_err());
        assert!(validate_symlink(b"link", b"C:/x").is_err());
    }

    #[test]
    fn deep_link_targets_are_checked_in_linear_time() {
        // Links deep in the tree whose targets step in and out of a
        // directory 800 times: rebuilding the walked path at every step
        // costs about 10^9 byte operations over 2,000 links, one lookup per
        // step about 10^6.
        let mut entries: Vec<Entry> = (1..=256).map(|n| dir(&vec!["d"; n].join("/"))).collect();
        let home = vec!["d"; 255].join("/");
        let target = "d/../".repeat(800) + "x";
        let at = entries.iter().position(|e| e.path == home.as_bytes()).unwrap() + 1;
        let links = (0..2000).map(|i| Entry {
            path: format!("{home}/l{i:04}").into(),
            kind: EntryKind::Symlink { target: target.clone().into() },
        });
        let tail = entries.split_off(at);
        entries.extend(links);
        entries.extend(tail);
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let m = Manifest { profile: 1, entries };
        let start = std::time::Instant::now();
        m.validate(&Limits::default()).unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(5), "took {:?}", start.elapsed());
    }

    #[test]
    fn rejects_targets_that_walk_through_another_symlink() {
        let link = |p: &str, t: &str| Entry { path: p.into(), kind: EntryKind::Symlink { target: t.into() } };
        let up = "d/".repeat(20) + &"../".repeat(20) + "etc/passwd";
        assert!(validate_symlink(b"e", up.as_bytes()).is_ok(), "lexically inside");
        let m = Manifest { profile: 1, entries: vec![link("d", "."), link("e", &up)] };
        let err = m.validate(&Limits::default()).unwrap_err().to_string();
        assert!(err.contains("passes through something other than a directory"), "{err}");
        // On a filesystem that folds case, `L` is the symlink `l`.
        let m = Manifest { profile: 1, entries: vec![link("e", "L/L/../../etc/passwd"), link("l", ".")] };
        assert!(m.validate(&Limits::default()).is_err());
        // A walk through a directory that is not in the artifact.
        let m = Manifest { profile: 1, entries: vec![link("e", "missing/x")] };
        assert!(m.validate(&Limits::default()).is_err());
        // Chains that end in a link, and walks through directories, are fine.
        let ok = Manifest {
            profile: 1,
            entries: vec![
                Entry { path: b"a".to_vec(), kind: EntryKind::Dir },
                link("a/l", "../b"),
                link("b", "c"),
                link("c", "a/l"),
                link("x", "a/../c"),
            ],
        };
        ok.validate(&Limits::default()).unwrap();
    }

    #[test]
    fn rejects_explicit_false_flag() {
        // Hand-built entry with executable=false must be rejected so that
        // encodings stay unique.
        let entry = Value::Map(vec![
            (0, Value::Bytes(b"f".to_vec())),
            (1, Value::Uint(1)),
            (2, Value::Bool(false)),
            (3, Value::Uint(0)),
            (4, Value::Bytes(ObjectId::blob(b"").0.to_vec())),
        ]);
        let doc = Value::Map(vec![(0, Value::Uint(1)), (1, Value::Uint(1)), (2, Value::Array(vec![entry]))]);
        assert!(Manifest::decode(&cbor::encode(&doc), &Limits::default()).is_err());
    }
}
