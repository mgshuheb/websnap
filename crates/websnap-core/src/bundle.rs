//! Portable snapshots (`.snap`) and incremental bundles (`.snap.delta`).
//!
//! Both use one container format: a fixed header, object payloads in their
//! stored encoding, a canonical CBOR index and a fixed trailer. The index is
//! at the end so bundles can be written in one streaming pass, and read with
//! random access: a bundle published on a static HTTP server can be fetched
//! selectively with range requests. See `spec/snapshot.md`.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

use crate::cbor::{self, MapReader, Value};
use crate::codec::{self, Codec};
use crate::control::Phase;
use crate::descriptor::Descriptor;
use crate::id::{ObjectId, domain};
use crate::manifest::Manifest;
use crate::store::Store;
use crate::{Error, Limits, Result};

pub const MAGIC: [u8; 8] = [0x89, b'W', b'S', b'N', b'P', 0x0d, 0x0a, 0x1a];
pub const END_MAGIC: [u8; 8] = *b"WSNPEND\0";
pub const VERSION: u32 = 1;
pub const HEADER_LEN: u64 = 16;
pub const TRAILER_LEN: u64 = 56;
const FLAG_COMPLETE: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ObjectKind {
    Blob = 0,
    Manifest = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IndexEntry {
    pub kind: ObjectKind,
    pub id: ObjectId,
    pub codec: Codec,
    pub offset: u64,
    pub len: u64,
    pub raw_len: u64,
}

#[derive(Debug, Clone)]
pub struct Index {
    pub descriptor: Descriptor,
    /// Snapshots whose content an incremental bundle omits.
    pub bases: Vec<ObjectId>,
    pub complete: bool,
    pub entries: Vec<IndexEntry>,
    /// In an incremental bundle, the manifest may be stored as a delta
    /// against this manifest (zstd with it as a prefix), which the
    /// destination must hold.
    pub manifest_base: Option<ObjectId>,
}

impl Index {
    fn encode(&self) -> Vec<u8> {
        let objects = self
            .entries
            .iter()
            .map(|e| {
                Value::Array(vec![
                    Value::Uint(e.kind as u64),
                    Value::Bytes(e.id.0.to_vec()),
                    Value::Uint(e.codec as u64),
                    Value::Uint(e.offset),
                    Value::Uint(e.len),
                    Value::Uint(e.raw_len),
                ])
            })
            .collect();
        let mut map = vec![
            (0, Value::Text(self.descriptor.to_json())),
            (1, Value::Bool(self.complete)),
            (2, Value::Array(self.bases.iter().map(|b| Value::Bytes(b.0.to_vec())).collect())),
            (3, Value::Array(objects)),
        ];
        if let Some(b) = &self.manifest_base {
            map.push((4, Value::Bytes(b.0.to_vec())));
        }
        cbor::encode(&Value::Map(map))
    }

    fn decode(bytes: &[u8], data_end: u64, limits: &Limits) -> Result<Index> {
        let bad = |e: cbor::DecodeError| Error::InvalidBundle(format!("index: {}", e.0));
        let mut m = MapReader::new(cbor::decode(bytes).map_err(bad)?).map_err(bad)?;
        let descriptor = Descriptor::from_json(m.required(0).and_then(Value::into_text).map_err(bad)?.as_bytes())?;
        let complete = m.required(1).and_then(|v| v.as_bool()).map_err(bad)?;
        let id = |v: Value| -> Result<ObjectId> {
            ObjectId::from_slice(&v.into_bytes().map_err(bad)?)
                .ok_or_else(|| Error::InvalidBundle("identity must be 32 bytes".into()))
        };
        let bases =
            m.required(2).and_then(Value::into_array).map_err(bad)?.into_iter().map(id).collect::<Result<Vec<_>>>()?;
        let mut entries = Vec::new();
        for item in m.required(3).and_then(Value::into_array).map_err(bad)? {
            let f = item.into_array().map_err(bad)?;
            if f.len() != 6 {
                return Err(Error::InvalidBundle("index entry must have 6 fields".into()));
            }
            let mut f = f.into_iter();
            let kind = match f.next().unwrap().as_uint().map_err(bad)? {
                0 => ObjectKind::Blob,
                1 => ObjectKind::Manifest,
                k => return Err(Error::InvalidBundle(format!("unknown object kind {k}"))),
            };
            let oid = id(f.next().unwrap())?;
            let codec = u8::try_from(f.next().unwrap().as_uint().map_err(bad)?)
                .ok()
                .and_then(Codec::from_u8)
                .ok_or_else(|| Error::InvalidBundle("unknown codec".into()))?;
            let offset = f.next().unwrap().as_uint().map_err(bad)?;
            let len = f.next().unwrap().as_uint().map_err(bad)?;
            let raw_len = f.next().unwrap().as_uint().map_err(bad)?;
            let max = match kind {
                ObjectKind::Blob => limits.max_object_size,
                ObjectKind::Manifest => limits.max_manifest_bytes,
            };
            if raw_len > max || len > max + 1024 {
                return Err(Error::LimitExceeded(format!("bundle object {oid} exceeds the size limit")));
            }
            if offset < HEADER_LEN || offset.checked_add(len).is_none_or(|end| end > data_end) {
                return Err(Error::InvalidBundle(format!("object {oid} lies outside the data section")));
            }
            let e = IndexEntry { kind, id: oid, codec, offset, len, raw_len };
            if entries.last().is_some_and(|p: &IndexEntry| (p.kind, p.id) >= (e.kind, e.id)) {
                return Err(Error::InvalidBundle("index entries are not sorted and unique".into()));
            }
            entries.push(e);
        }
        let manifest_base = m.optional(4).map(id).transpose()?;
        if manifest_base.is_some() && complete {
            return Err(Error::InvalidBundle("a portable bundle cannot hold a manifest delta".into()));
        }
        m.finish().map_err(bad)?;
        if entries.len() as u64 > limits.max_entries * 2 + 16 {
            return Err(Error::LimitExceeded("bundle index has too many objects".into()));
        }
        // Objects may not share bytes: overlapping entries would let a small
        // bundle make an importer decompress and hash the same data again
        // and again.
        let mut by_offset: Vec<(u64, u64)> = entries.iter().map(|e| (e.offset, e.len)).collect();
        by_offset.sort_unstable();
        if by_offset.windows(2).any(|w| w[0].0 + w[0].1 > w[1].0) {
            return Err(Error::InvalidBundle("index entries overlap".into()));
        }
        if !entries.iter().any(|e| e.kind == ObjectKind::Manifest && e.id == descriptor.manifest) {
            return Err(Error::InvalidBundle("bundle does not contain its manifest".into()));
        }
        Ok(Index { descriptor, bases, complete, entries, manifest_base })
    }

    pub fn find(&self, kind: ObjectKind, id: &ObjectId) -> Option<&IndexEntry> {
        self.entries.binary_search_by(|e| (e.kind, e.id).cmp(&(kind, *id))).ok().map(|i| &self.entries[i])
    }
}

/// Random-access byte source for reading bundles from files or remote
/// servers.
pub trait RangeSource: Send + Sync {
    /// Total size of the source in bytes.
    fn size(&self) -> Result<u64>;
    fn read_at(&self, offset: u64, len: u64) -> Result<Vec<u8>>;
    /// Reads several ranges. Implementations may coalesce them.
    fn read_ranges(&self, ranges: &[(u64, u64)]) -> Result<Vec<Vec<u8>>> {
        ranges.iter().map(|&(o, l)| self.read_at(o, l)).collect()
    }
}

pub struct FileSource {
    file: Mutex<File>,
    path: std::path::PathBuf,
}

impl FileSource {
    pub fn open(path: &Path) -> Result<FileSource> {
        Ok(FileSource {
            file: Mutex::new(File::open(path).map_err(Error::io("open", path))?),
            path: path.to_path_buf(),
        })
    }
}

impl RangeSource for FileSource {
    fn size(&self) -> Result<u64> {
        let f = self.file.lock().unwrap();
        f.metadata().map(|m| m.len()).map_err(Error::io("read metadata", &self.path))
    }
    fn read_at(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let mut f = self.file.lock().unwrap();
        f.seek(SeekFrom::Start(offset)).map_err(Error::io("seek", &self.path))?;
        let mut buf = vec![0u8; usize::try_from(len).map_err(|_| Error::LimitExceeded("range too large".into()))?];
        f.read_exact(&mut buf).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::InvalidBundle(format!("{} is truncated", self.path.display()))
            } else {
                Error::io("read", &self.path)(e)
            }
        })?;
        Ok(buf)
    }
}

pub struct BundleReader<S: RangeSource> {
    source: S,
    pub index: Index,
    limits: Limits,
}

impl BundleReader<FileSource> {
    pub fn open(path: &Path, limits: &Limits) -> Result<Self> {
        BundleReader::new(FileSource::open(path)?, limits)
    }
}

impl<S: RangeSource> BundleReader<S> {
    pub fn new(source: S, limits: &Limits) -> Result<Self> {
        let total = source.size()?;
        if total < HEADER_LEN + TRAILER_LEN {
            return Err(Error::InvalidBundle("file is too short to be a snapshot bundle".into()));
        }
        let head = source.read_at(0, HEADER_LEN)?;
        if head[..8] != MAGIC {
            return Err(Error::InvalidBundle("not a WebSnap bundle (bad magic)".into()));
        }
        let version = u32::from_le_bytes(head[8..12].try_into().unwrap());
        if version != VERSION {
            return Err(Error::Unsupported(format!("bundle version {version}")));
        }
        let flags = u32::from_le_bytes(head[12..16].try_into().unwrap());
        if flags & !FLAG_COMPLETE != 0 {
            return Err(Error::Unsupported(format!("bundle flags {flags:#x}")));
        }
        let trailer = source.read_at(total - TRAILER_LEN, TRAILER_LEN)?;
        if trailer[48..] != END_MAGIC {
            return Err(Error::InvalidBundle("bundle is truncated or damaged (bad trailer)".into()));
        }
        let index_off = u64::from_le_bytes(trailer[0..8].try_into().unwrap());
        let index_len = u64::from_le_bytes(trailer[8..16].try_into().unwrap());
        if index_len > limits.max_manifest_bytes
            || index_off < HEADER_LEN
            || index_off.checked_add(index_len) != Some(total - TRAILER_LEN)
        {
            return Err(Error::InvalidBundle("index location is invalid".into()));
        }
        let index_bytes = source.read_at(index_off, index_len)?;
        if ObjectId::hash(domain::PACK_INDEX, &index_bytes).0[..] != trailer[16..48] {
            return Err(Error::InvalidBundle("index checksum mismatch".into()));
        }
        let index = Index::decode(&index_bytes, index_off, limits)?;
        if index.complete != (flags & FLAG_COMPLETE != 0) {
            return Err(Error::InvalidBundle("header and index disagree about completeness".into()));
        }
        Ok(BundleReader { source, index, limits: limits.clone() })
    }

    pub fn source(&self) -> &S {
        &self.source
    }

    /// Reads and verifies the manifest. A manifest stored as a delta is
    /// decoded against its base manifest from `store`.
    pub fn manifest_bytes(&self, store: &Store) -> Result<Vec<u8>> {
        let id = self.index.descriptor.manifest;
        let e = *self.index.find(ObjectKind::Manifest, &id).expect("index validated");
        let payload = self.source.read_at(e.offset, e.len)?;
        let raw = match &self.index.manifest_base {
            None => codec::decode(e.codec, &payload, e.raw_len as usize, id)?,
            Some(base) => {
                if !store.has_manifest(base) {
                    return Err(Error::MissingObject(*base));
                }
                if e.codec != Codec::Zstd {
                    return Err(Error::InvalidBundle("a manifest delta must be a zstd frame".into()));
                }
                codec::delta_decode(&store.get_manifest_bytes(base)?, &payload, e.raw_len as usize, id)?
            }
        };
        if ObjectId::hash(domain::MANIFEST, &raw) != id {
            return Err(Error::CorruptObject { id, reason: "bundled manifest does not match its identity".into() });
        }
        Ok(raw)
    }

    pub fn manifest(&self, store: &Store) -> Result<Manifest> {
        let m = Manifest::decode(&self.manifest_bytes(store)?, &self.limits)?;
        self.index.descriptor.check_manifest(&m)?;
        Ok(m)
    }

    /// Imports the bundle into `store` and retains its snapshot. Objects
    /// already present are skipped; every imported object is verified.
    /// Fails with [`Error::MissingObject`] when an incremental bundle's base
    /// content is not available, after keeping what was imported.
    pub fn import(&self, store: &Store) -> Result<ImportReport> {
        let manifest_bytes = self.manifest_bytes(store)?;
        let manifest = store.put_manifest_for(&self.index.descriptor, &manifest_bytes)?;
        let mut report = ImportReport { snapshot: self.index.descriptor.snapshot, ..Default::default() };
        // Only what the manifest uses: anything else in the bundle is skipped.
        let used: HashSet<ObjectId> = manifest.unique_blobs().into_iter().map(|(id, _)| id).collect();
        let wanted: Vec<IndexEntry> = self
            .index
            .entries
            .iter()
            .filter(|e| e.kind == ObjectKind::Blob && used.contains(&e.id) && !store.has_blob(&e.id))
            .copied()
            .collect();
        // Nearby objects are fetched with one read; small gaps are cheaper to
        // read through than to pay another request for.
        let batches = coalesce(&wanted, 8 << 20, 64 << 10);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(8)
            .stack_size(crate::par::WORKER_STACK)
            .build()
            .map_err(|e| Error::Unsupported(format!("thread pool: {e}")))?;
        let control = store.control();
        control.begin(Phase::Import, wanted.iter().map(|e| e.raw_len).sum());
        // Collecting into a Result stops the remaining batches at the first
        // error instead of decoding the rest of the bundle.
        let results: Result<Vec<(u64, u64, u64, u64)>> = pool.install(|| {
            use rayon::prelude::*;
            batches
                .par_iter()
                .map(|batch| {
                    control.check()?;
                    let start = batch[0].offset;
                    let end = batch.iter().map(|e| e.offset + e.len).max().unwrap();
                    let data = self.source.read_at(start, end - start)?;
                    let mut stored = 0;
                    for e in batch {
                        let p = &data[(e.offset - start) as usize..(e.offset - start + e.len) as usize];
                        stored += store.put_encoded_untrusted(&e.id, e.codec, p, e.raw_len)?;
                    }
                    let raw = batch.iter().map(|e| e.raw_len).sum::<u64>();
                    control.advance(raw)?;
                    Ok((batch.len() as u64, stored, end - start, raw))
                })
                .collect()
        });
        for (n, stored, fetched, raw) in results? {
            report.imported_bytes += raw;
            report.objects += n;
            report.stored_bytes += stored;
            report.fetched_bytes += fetched;
        }
        let missing: Vec<ObjectId> =
            manifest.unique_blobs().into_iter().map(|(id, _)| id).filter(|id| !store.has_blob(id)).collect();
        if let Some(first) = missing.first() {
            return Err(Error::MissingObject(*first));
        }
        store.commit()?;
        store.put_descriptor(&self.index.descriptor)?;
        store.record_history(&report.snapshot, "import")?;
        Ok(report)
    }
}

/// Groups entries into batches of nearby ranges: an entry joins the
/// previous batch when the gap is at most `max_gap` and the batch stays
/// within `max_batch` bytes.
pub(crate) fn coalesce(entries: &[IndexEntry], max_batch: u64, max_gap: u64) -> Vec<Vec<IndexEntry>> {
    let mut sorted = entries.to_vec();
    sorted.sort_by_key(|e| e.offset);
    let mut out: Vec<Vec<IndexEntry>> = Vec::new();
    for e in sorted {
        if let Some(last) = out.last_mut() {
            let first = last[0].offset;
            let prev_end = last.iter().map(|p| p.offset + p.len).max().unwrap();
            if e.offset >= prev_end && e.offset - prev_end <= max_gap && e.offset + e.len - first <= max_batch {
                last.push(e);
                continue;
            }
        }
        out.push(vec![e]);
    }
    out
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ImportReport {
    pub snapshot: ObjectId,
    pub objects: u64,
    pub stored_bytes: u64,
    /// Bytes read from the source for object payloads, including gaps.
    pub fetched_bytes: u64,
    /// Logical (decoded) bytes of the imported objects.
    pub imported_bytes: u64,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ExportReport {
    pub snapshot: Option<ObjectId>,
    pub objects: u64,
    pub omitted_objects: u64,
    pub bytes: u64,
    /// Bytes of the manifest as written (a delta when `manifest_delta`).
    pub manifest_bytes: u64,
    pub manifest_delta: bool,
    pub complete: bool,
}

/// Writes a bundle for `snapshot`. With `bases`, content referenced by any of
/// those snapshots is omitted, producing an incremental bundle that applies
/// on top of any destination holding that content, regardless of order.
pub fn export(store: &Store, snapshot: &ObjectId, bases: &[ObjectId], out: &Path) -> Result<ExportReport> {
    let desc = store.get_descriptor(snapshot)?;
    let manifest_bytes = store.get_manifest_bytes(&desc.manifest)?;
    let manifest = Manifest::decode(&manifest_bytes, store.limits())?;
    let mut omit: HashSet<ObjectId> = HashSet::new();
    // The manifest goes as a delta against the base manifest that gives the
    // smallest one, when that beats compressing it alone: consecutive
    // releases share most manifest entries.
    let mut mfp = codec::encode(Codec::Zstd, &manifest_bytes);
    let mut manifest_base = None;
    for b in bases {
        let bd = store.get_descriptor(b)?;
        let base_bytes = store.get_manifest_bytes(&bd.manifest)?;
        omit.extend(Manifest::decode(&base_bytes, store.limits())?.unique_blobs().into_iter().map(|(id, _)| id));
        if bd.manifest != desc.manifest
            && let Some(d) = codec::delta_encode(&base_bytes, &manifest_bytes)
            && d.len() < mfp.len()
        {
            mfp = d;
            manifest_base = Some(bd.manifest);
        }
    }
    let blobs: Vec<(ObjectId, u64)> = manifest.unique_blobs();
    let mut report = ExportReport { snapshot: Some(*snapshot), complete: bases.is_empty(), ..Default::default() };

    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
    let tmp = parent.join(format!(
        ".{}.websnap-tmp-{}",
        out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
        rnd.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ));
    let result = (|| -> Result<()> {
        // A fresh name that must not exist: a link planted in a shared output
        // directory is never followed.
        let file = File::options().write(true).create_new(true).open(&tmp).map_err(Error::io("create", &tmp))?;
        let mut w = BufWriter::with_capacity(1 << 20, file);
        let wr = |w: &mut BufWriter<File>, b: &[u8]| w.write_all(b).map_err(Error::io("write", &tmp));
        wr(&mut w, &MAGIC)?;
        wr(&mut w, &VERSION.to_le_bytes())?;
        wr(&mut w, &(if report.complete { FLAG_COMPLETE } else { 0 }).to_le_bytes())?;
        let mut offset = HEADER_LEN;
        let mut entries = Vec::new();
        wr(&mut w, &mfp)?;
        entries.push(IndexEntry {
            kind: ObjectKind::Manifest,
            id: desc.manifest,
            codec: Codec::Zstd,
            offset,
            len: mfp.len() as u64,
            raw_len: manifest_bytes.len() as u64,
        });
        offset += mfp.len() as u64;
        report.manifest_bytes = mfp.len() as u64;
        report.manifest_delta = manifest_base.is_some();
        // Blobs follow manifest order so that a sequential reader restores
        // files front to back.
        for (id, raw_len) in &blobs {
            if omit.contains(id) {
                report.omitted_objects += 1;
                continue;
            }
            let (codec, payload) = store.read_stored(id)?;
            wr(&mut w, &payload)?;
            entries.push(IndexEntry {
                kind: ObjectKind::Blob,
                id: *id,
                codec,
                offset,
                len: payload.len() as u64,
                raw_len: *raw_len,
            });
            offset += payload.len() as u64;
            report.objects += 1;
        }
        entries.sort_by_key(|e| (e.kind, e.id));
        let index = Index {
            descriptor: desc.clone(),
            bases: bases.to_vec(),
            complete: report.complete,
            entries,
            manifest_base,
        }
        .encode();
        wr(&mut w, &index)?;
        wr(&mut w, &offset.to_le_bytes())?;
        wr(&mut w, &(index.len() as u64).to_le_bytes())?;
        wr(&mut w, ObjectId::hash(domain::PACK_INDEX, &index).as_bytes())?;
        wr(&mut w, &END_MAGIC)?;
        let file = w.into_inner().map_err(|e| Error::io("write", &tmp)(e.into_error()))?;
        if store.durable() {
            file.sync_all().map_err(Error::io("sync", &tmp))?;
        }
        report.bytes = offset + index.len() as u64 + TRAILER_LEN;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    fs::rename(&tmp, out).map_err(Error::io("rename", out))?;
    Ok(report)
}

/// Blob sizes by identity, for reports.
pub fn blob_lengths(m: &Manifest) -> HashMap<ObjectId, u64> {
    m.unique_blobs().into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_objects_are_refused() {
        let manifest = ObjectId::blob(b"manifest");
        let descriptor = Descriptor {
            format: crate::descriptor::DESCRIPTOR_FORMAT.into(),
            snapshot: manifest,
            manifest,
            size: 0,
            files: 0,
            requires: vec![],
            runtime: Default::default(),
            signatures: vec![],
            release: None,
        };
        let entry = |kind, id: &[u8], offset, len| IndexEntry {
            kind,
            id: if kind == ObjectKind::Manifest { manifest } else { ObjectId::blob(id) },
            codec: Codec::Raw,
            offset: HEADER_LEN + offset,
            len,
            raw_len: len,
        };
        let index = |second: u64| {
            let mut entries = vec![
                entry(ObjectKind::Manifest, b"", 0, 10),
                entry(ObjectKind::Blob, b"a", 10, 100),
                entry(ObjectKind::Blob, b"b", second, 100),
            ];
            entries.sort_by_key(|e| (e.kind, e.id));
            Index { descriptor: descriptor.clone(), bases: vec![], complete: true, entries, manifest_base: None }
                .encode()
        };
        let limits = Limits::default();
        assert!(Index::decode(&index(110), HEADER_LEN + 210, &limits).is_ok());
        let err = Index::decode(&index(60), HEADER_LEN + 210, &limits).unwrap_err();
        assert!(err.to_string().contains("overlap"), "{err}");
    }
}
