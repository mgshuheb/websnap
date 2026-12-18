//! Incremental snapshot transfer between stores over any byte stream:
//! in-process pipes, SSH, or other transports.
//!
//! The receiver compares the offered manifest against its own store and asks
//! for exactly the blobs it lacks, independent of which earlier versions it
//! holds. Blobs are verified and stored as they arrive, so an interrupted
//! transfer resumes without resending completed objects.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::Instant;

use rayon::prelude::*;

use crate::codec::{self, Codec};
use crate::control::Phase;
use crate::deploy::{Activation, ReleaseRoot};
use crate::descriptor::Descriptor;
use crate::id::{ObjectId, domain};
use crate::manifest::Manifest;
use crate::protocol::{
    BATCH_BYTES, Conn, FEATURE_PACKED, Hello, Message, PROTOCOL_VERSION, Status, WireObject, WireStats, pack_objects,
};
use crate::restore::TreeBuilder;
use crate::sign::{self, PublicKey};
use crate::store::Store;
use crate::{Error, Result};

const WANT_IDS_PER_FRAME: usize = 256 * 1024;

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SyncReport {
    pub snapshot: ObjectId,
    /// Logical artifact size.
    pub artifact_bytes: u64,
    /// Logical bytes the destination already had.
    pub reused_bytes: u64,
    /// Logical bytes of blobs that were transferred.
    pub missing_bytes: u64,
    pub objects_sent: u64,
    /// Encoded object payload bytes on the wire.
    pub payload_bytes: u64,
    /// Encoded manifest bytes on the wire (0 when the destination had it).
    pub manifest_bytes: u64,
    /// All protocol bytes in both directions, including payload.
    pub protocol_bytes: u64,
    pub up_to_date: bool,
    pub activated: bool,
    /// With activation, the release that was current before it: equal to
    /// `snapshot` when the destination already served it.
    pub previous: Option<ObjectId>,
    pub elapsed_ms: u64,
}

impl SyncReport {
    fn finish(&mut self, wire: &WireStats, start: Instant) {
        self.payload_bytes = wire.payload_bytes;
        self.protocol_bytes = wire.bytes_sent + wire.bytes_received;
        self.elapsed_ms = start.elapsed().as_millis() as u64;
    }
}

/// What a sender asks of the receiver.
#[derive(Debug, Clone, Default)]
pub struct SendOptions {
    /// Publish the snapshot as the receiver's current release.
    pub activate: bool,
    /// Point this reference name at the snapshot on the receiver.
    pub name: Option<String>,
    /// When to compress object batches as a whole.
    pub packing: Packing,
}

impl From<bool> for SendOptions {
    fn from(activate: bool) -> Self {
        SendOptions { activate, ..Default::default() }
    }
}

/// Whether a sender compresses object batches as a whole (`Packed` frames)
/// instead of sending objects as stored.
///
/// Packing re-encodes each batch, which costs sender and receiver CPU but
/// lets compression span small objects. It pays off on slow links only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Packing {
    /// Start unpacked; switch once measured throughput falls below
    /// [`PACK_BELOW_BYTES_PER_SEC`].
    #[default]
    Auto,
    Always,
    Never,
}

/// Throughput under which [`Packing::Auto`] switches to packed batches.
pub const PACK_BELOW_BYTES_PER_SEC: f64 = 40e6;
/// Bytes sent before [`Packing::Auto`] judges throughput.
const PACK_PROBE_BYTES: u64 = 16 << 20;

/// Policy applied by a receiving store.
#[derive(Debug, Clone, Default)]
pub struct ReceiveOptions {
    /// Release root for activation requests. Without it, activation
    /// requests are refused.
    pub release_root: Option<PathBuf>,
    /// Release directories kept in the release root; default
    /// [`crate::deploy::DEFAULT_KEEP_RELEASES`].
    pub keep_releases: Option<usize>,
    /// Commands run around activations of the release root.
    pub hooks: Option<std::sync::Arc<crate::hooks::Hooks>>,
    /// If non-empty, snapshots must be signed by `threshold` of these keys.
    pub trusted_keys: Vec<PublicKey>,
    pub require_signature: bool,
    /// Distinct trusted keys that must sign (0 or 1: one).
    pub threshold: usize,
}

fn hello() -> Message {
    Message::Hello(Hello {
        version: PROTOCOL_VERSION,
        max_frame: crate::protocol::DEFAULT_MAX_FRAME,
        codecs: vec![Codec::Raw, Codec::Zstd, Codec::Lz4],
        agent: format!("websnap/{}", env!("CARGO_PKG_VERSION")),
        features: vec![FEATURE_PACKED.into()],
    })
}

fn handshake<R: Read, W: Write>(conn: &mut Conn<R, W>) -> Result<Hello> {
    conn.send(&hello())?;
    match conn.recv()? {
        Message::Hello(h) if h.version == PROTOCOL_VERSION => {
            conn.max_frame = conn.max_frame.min(h.max_frame.max(1 << 20));
            if !h.codecs.contains(&Codec::Zstd) || !h.codecs.contains(&Codec::Raw) {
                return Err(Error::Unsupported("peer lacks the required raw and zstd codecs".into()));
            }
            Ok(h)
        }
        Message::Hello(h) => Err(Error::Unsupported(format!(
            "peer speaks transfer protocol version {} ({}); this side speaks {PROTOCOL_VERSION}",
            h.version, h.agent
        ))),
        other => Err(unexpected("Hello", &other)),
    }
}

fn unexpected(expected: &str, got: &Message) -> Error {
    let name = format!("{got:?}");
    let name = name.split(['(', ' ', '{']).next().unwrap_or("?");
    Error::Protocol(format!("expected {expected}, received {name}"))
}

/// Sends `snapshot` from `store` to a receiving peer.
pub fn push<R: Read, W: Write>(
    conn: &mut Conn<R, W>,
    store: &Store,
    snapshot: &ObjectId,
    opts: impl Into<SendOptions>,
) -> Result<SyncReport> {
    let start = Instant::now();
    let peer = handshake(conn)?;
    let mut report = run_sender(conn, store, snapshot, &opts.into(), &peer)?;
    report.finish(&conn.stats, start);
    Ok(report)
}

/// Asks the peer for `snapshot` (a reference, identity or prefix it can
/// resolve) and receives it into `store`.
pub fn pull<R: Read, W: Write>(
    conn: &mut Conn<R, W>,
    store: &Store,
    snapshot: &str,
    opts: &ReceiveOptions,
) -> Result<SyncReport> {
    let start = Instant::now();
    handshake(conn)?;
    conn.send(&Message::Request { snapshot: snapshot.to_string() })?;
    let first = conn.recv()?;
    let mut report = run_receiver(conn, store, first, opts)?;
    report.finish(&conn.stats, start);
    Ok(report)
}

/// Serves one session as the responding side: receives an offered snapshot
/// or sends a requested one.
pub fn serve<R: Read, W: Write>(conn: &mut Conn<R, W>, store: &Store, opts: &ReceiveOptions) -> Result<SyncReport> {
    let start = Instant::now();
    let result = (|| {
        let peer = handshake(conn)?;
        match conn.recv()? {
            Message::Request { snapshot } => {
                let id = store.resolve(&snapshot)?;
                // A request by reference name names the snapshot on the receiver too.
                let name = store.get_ref(&snapshot).ok().flatten().filter(|r| *r == id).map(|_| snapshot);
                run_sender(conn, store, &id, &SendOptions { name, ..Default::default() }, &peer)
            }
            first @ Message::Offer { .. } => run_receiver(conn, store, first, opts),
            other => Err(unexpected("Offer or Request", &other)),
        }
    })();
    match result {
        Ok(mut r) => {
            r.finish(&conn.stats, start);
            Ok(r)
        }
        Err(e) => {
            let _ = conn.send(&Message::Error { kind: e.kind().as_str().into(), message: e.to_string() });
            Err(e)
        }
    }
}

fn run_sender<R: Read, W: Write>(
    conn: &mut Conn<R, W>,
    store: &Store,
    snapshot: &ObjectId,
    opts: &SendOptions,
    peer: &Hello,
) -> Result<SyncReport> {
    let desc = store.get_descriptor(snapshot)?;
    let manifest_bytes = store.get_manifest_bytes(&desc.manifest)?;
    let manifest = Manifest::decode(&manifest_bytes, store.limits())?;
    let blobs: std::collections::HashMap<ObjectId, u64> = manifest.unique_blobs().into_iter().collect();
    let mut report = SyncReport { snapshot: *snapshot, artifact_bytes: manifest.stats().bytes, ..Default::default() };

    conn.send(&Message::Offer { descriptor: desc.to_json(), activate: opts.activate, name: opts.name.clone() })?;
    match conn.recv()? {
        Message::Status { status: Status::Complete, .. } => {
            report.up_to_date = true;
            report.reused_bytes = report.artifact_bytes;
            return finish_sender(conn, report);
        }
        Message::Status { status: Status::NeedManifest, bases } => {
            let msg = encode_manifest(store, &manifest_bytes, &bases);
            if let Message::Manifest { payload, .. } = &msg {
                report.manifest_bytes = payload.len() as u64;
            }
            conn.send(&msg)?;
        }
        Message::Status { status: Status::HaveManifest, .. } => {}
        other => return Err(unexpected("Status", &other)),
    }

    let mut wanted = Vec::new();
    loop {
        match conn.recv()? {
            Message::Want { ids, last } => {
                for id in ids {
                    if !blobs.contains_key(&id) {
                        return Err(Error::Protocol(format!(
                            "peer requested {id}, which the snapshot does not reference"
                        )));
                    }
                    wanted.push(id);
                }
                if wanted.len() > blobs.len() {
                    return Err(Error::Protocol("peer requested more objects than the snapshot has".into()));
                }
                if last {
                    break;
                }
            }
            other => return Err(unexpected("Want", &other)),
        }
    }
    report.missing_bytes = wanted.iter().map(|id| blobs[id]).sum();
    report.reused_bytes = report.artifact_bytes.saturating_sub(report.missing_bytes);
    report.objects_sent = wanted.len() as u64;

    // Read and encode the next batches while the current one is on the wire.
    let mut batches: Vec<Vec<ObjectId>> = Vec::new();
    let mut size = 0usize;
    for id in wanted {
        if batches.is_empty() || size >= BATCH_BYTES {
            batches.push(Vec::new());
            size = 0;
        }
        size += blobs[&id] as usize;
        batches.last_mut().unwrap().push(id);
    }
    let can_pack = peer.features.iter().any(|f| f == FEATURE_PACKED);
    let packing = match opts.packing {
        _ if !can_pack => Packing::Never,
        p => p,
    };
    let pack = AtomicBool::new(packing == Packing::Always);
    let (tx, rx) = sync_channel::<Result<(Message, u64)>>(3);
    std::thread::scope(|s| -> Result<()> {
        let pack = &pack;
        s.spawn(move || {
            for batch in batches {
                let packed = pack.load(Ordering::Relaxed);
                let objs = crate::par::install(|| {
                    batch
                        .par_iter()
                        .map(|id| {
                            let (codec, payload) = store.read_stored(id)?;
                            let raw_len = blobs[id];
                            if packed && codec != Codec::Raw {
                                let raw = codec::decode(codec, &payload, raw_len as usize, *id)?;
                                return Ok(WireObject { id: *id, codec: Codec::Raw, raw_len, payload: raw });
                            }
                            Ok(WireObject { id: *id, codec, raw_len, payload })
                        })
                        .collect::<Result<Vec<_>>>()
                        .map(|objs| {
                            let n = objs.iter().map(|o| o.raw_len).sum();
                            (if packed { pack_objects(&objs) } else { Message::Objects(objs) }, n)
                        })
                });
                let failed = objs.is_err();
                if tx.send(objs).is_err() || failed {
                    break;
                }
            }
        });
        let control = store.control();
        control.begin(Phase::Send, report.missing_bytes);
        let started = Instant::now();
        let (mut sent, mut judged) = (0u64, packing != Packing::Auto);
        for msg in rx {
            let (msg, n) = msg?;
            conn.send(&msg)?;
            control.advance(n)?;
            sent += n;
            if !judged && sent >= PACK_PROBE_BYTES {
                judged = true;
                let rate = sent as f64 / started.elapsed().as_secs_f64().max(1e-6);
                if rate < PACK_BELOW_BYTES_PER_SEC {
                    pack.store(true, Ordering::Relaxed);
                }
            }
        }
        Ok(())
    })?;
    conn.send(&Message::Done)?;
    finish_sender(conn, report)
}

/// Encodes a manifest, as a delta against the first base manifest both
/// sides hold when that is smaller. Consecutive releases share most
/// manifest entries, so the delta is usually a small fraction of the
/// compressed manifest.
fn encode_manifest(store: &Store, bytes: &[u8], bases: &[ObjectId]) -> Message {
    let plain = codec::encode(Codec::Zstd, bytes);
    let raw_len = bytes.len() as u64;
    for base in bases.iter().filter(|b| store.has_manifest(b)) {
        let Ok(base_bytes) = store.get_manifest_bytes(base) else { continue };
        if let Some(delta) = codec::delta_encode(&base_bytes, bytes)
            && delta.len() < plain.len()
        {
            return Message::Manifest { codec: Codec::Zstd, raw_len, payload: delta, base: Some(*base) };
        }
        break;
    }
    Message::Manifest { codec: Codec::Zstd, raw_len, payload: plain, base: None }
}

/// Manifests of recently retained snapshots, newest first, offered to the
/// sender as delta bases.
fn base_manifests(store: &Store) -> Vec<ObjectId> {
    let mut out = Vec::new();
    for h in store.history().unwrap_or_default().into_iter().rev() {
        if out.len() == 8 {
            break;
        }
        if let Ok(d) = store.get_descriptor(&h.snapshot)
            && !out.contains(&d.manifest)
            && store.has_manifest(&d.manifest)
        {
            out.push(d.manifest);
        }
    }
    out
}

fn finish_sender<R: Read, W: Write>(conn: &mut Conn<R, W>, mut report: SyncReport) -> Result<SyncReport> {
    match conn.recv()? {
        Message::Result { ok: true, activated, previous, .. } => {
            report.activated = activated;
            report.previous = previous;
            Ok(report)
        }
        Message::Result { ok: false, message, .. } => Err(Error::Protocol(format!("receiver failed: {message}"))),
        other => Err(unexpected("Result", &other)),
    }
}

fn run_receiver<R: Read, W: Write>(
    conn: &mut Conn<R, W>,
    store: &Store,
    first: Message,
    opts: &ReceiveOptions,
) -> Result<SyncReport> {
    let Message::Offer { descriptor, activate, name } = first else {
        return Err(unexpected("Offer", &first));
    };
    if let Some(n) = &name {
        crate::store::validate_ref_name(n)?;
    }
    let desc = Descriptor::from_json(descriptor.as_bytes())?;
    sign::TrustPolicy {
        trusted: opts.trusted_keys.clone(),
        require_signature: opts.require_signature,
        threshold: opts.threshold,
        ..Default::default()
    }
    .enforce(&desc.snapshot, &desc.signatures)
    .map_err(|e| match e {
        Error::Signature(m) if m.starts_with("snapshot is not signed") => {
            Error::Signature("offered snapshot is not signed by a trusted key".into())
        }
        Error::Signature(m) => Error::Signature(format!("offered {m}")),
        e => e,
    })?;
    if activate && opts.release_root.is_none() {
        return Err(Error::Unsupported("this receiver is not configured with a release root".into()));
    }
    let mut report = SyncReport { snapshot: desc.snapshot, artifact_bytes: desc.size, ..Default::default() };

    let complete = store.has_snapshot(&desc.snapshot)
        && store.get_descriptor(&desc.snapshot).is_ok_and(|d| d.manifest == desc.manifest)
        && store.get_manifest(&desc.manifest).is_ok_and(|m| m.unique_blobs().iter().all(|(id, _)| store.has_blob(id)));
    if complete {
        conn.send(&Message::Status { status: Status::Complete, bases: Vec::new() })?;
        report.up_to_date = true;
        report.reused_bytes = desc.size;
        merge_signatures(store, &desc)?;
        return finish_receiver(conn, store, &desc, activate, name.as_deref(), opts, report, None);
    }

    let manifest = if store.has_manifest(&desc.manifest) {
        conn.send(&Message::Status { status: Status::HaveManifest, bases: Vec::new() })?;
        store.get_manifest(&desc.manifest)?
    } else {
        let bases = base_manifests(store);
        conn.send(&Message::Status { status: Status::NeedManifest, bases: bases.clone() })?;
        match conn.recv()? {
            Message::Manifest { codec, raw_len, payload, base } => {
                if raw_len > store.limits().max_manifest_bytes {
                    return Err(Error::LimitExceeded("offered manifest exceeds the size limit".into()));
                }
                report.manifest_bytes = payload.len() as u64;
                let bytes = match base {
                    Some(b) if bases.contains(&b) && codec == Codec::Zstd => {
                        codec::delta_decode(&store.get_manifest_bytes(&b)?, &payload, raw_len as usize, desc.manifest)?
                    }
                    Some(b) => return Err(Error::Protocol(format!("peer used unknown delta base {b}"))),
                    None => codec::decode(codec, &payload, raw_len as usize, desc.manifest)?,
                };
                if ObjectId::hash(domain::MANIFEST, &bytes) != desc.manifest {
                    return Err(Error::CorruptObject {
                        id: desc.manifest,
                        reason: "received manifest does not match the offer".into(),
                    });
                }
                store.put_manifest_for(&desc, &bytes)?
            }
            other => return Err(unexpected("Manifest", &other)),
        }
    };
    desc.check_manifest(&manifest)?;
    store.begin_transfer(&desc.manifest)?;

    let blobs = manifest.unique_blobs();
    let missing: Vec<(ObjectId, u64)> =
        crate::par::install(|| blobs.par_iter().filter(|(id, _)| !store.has_blob(id)).copied().collect());
    report.missing_bytes = missing.iter().map(|(_, l)| l).sum();
    report.reused_bytes = desc.size.saturating_sub(report.missing_bytes);
    report.objects_sent = missing.len() as u64;
    let ids: Vec<ObjectId> = missing.iter().map(|(id, _)| *id).collect();
    if ids.is_empty() {
        conn.send(&Message::Want { ids: Vec::new(), last: true })?;
    }
    let frames = ids.chunks(WANT_IDS_PER_FRAME).count();
    for (i, chunk) in ids.chunks(WANT_IDS_PER_FRAME).enumerate() {
        conn.send(&Message::Want { ids: chunk.to_vec(), last: i + 1 == frames })?;
    }

    // With activation requested, the release directory is built while
    // objects arrive: each file is written once its content is stored.
    let root = activate.then(|| release_root(opts));
    let act = match &root {
        Some(r) => r.begin(store, &desc.snapshot, true)?,
        None => None,
    };
    let builder = act.as_ref().map(|a| a.builder(store, &manifest));
    let mut pending: HashSet<ObjectId> = ids.into_iter().collect();
    let plan = builder.as_ref().map(|_| BuildPlan::new(&manifest, &pending));
    let expected: std::collections::HashMap<ObjectId, u64> = missing.into_iter().collect();
    // Verify and store each batch on a worker while the next one is read.
    let expected_total = report.missing_bytes;
    let (tx, rx) = sync_channel::<Vec<WireObject>>(3);
    let (stored_tx, stored_rx) = std::sync::mpsc::channel::<Vec<ObjectId>>();
    let mut built = None;
    let manifest_ref = &manifest;
    std::thread::scope(|s| -> Result<()> {
        let build = builder.as_ref().zip(plan).map(|(b, plan)| s.spawn(move || plan.run(b, manifest_ref, stored_rx)));
        let notify = build.is_some().then_some(stored_tx);
        let worker = s.spawn(move || -> Result<()> {
            let control = store.control();
            control.begin(Phase::Receive, expected_total);
            for batch in rx {
                crate::par::install(|| {
                    batch.par_iter().try_for_each(|o| {
                        store.put_encoded_untrusted(&o.id, o.codec, &o.payload, o.raw_len).map(|_| ())
                    })
                })?;
                control.advance(batch.iter().map(|o| o.raw_len).sum())?;
                if let Some(n) = &notify {
                    // A failed builder is reported after the transfer.
                    let _ = n.send(batch.iter().map(|o| o.id).collect());
                }
            }
            Ok(())
        });
        let res = (|| -> Result<()> {
            loop {
                match conn.recv()? {
                    Message::Objects(objs) => {
                        for o in &objs {
                            if !pending.remove(&o.id) {
                                return Err(Error::Protocol(format!(
                                    "peer sent unrequested or duplicate object {}",
                                    o.id
                                )));
                            }
                            if expected[&o.id] != o.raw_len {
                                return Err(Error::CorruptObject {
                                    id: o.id,
                                    reason: "length differs from manifest".into(),
                                });
                            }
                        }
                        if tx.send(objs).is_err() {
                            return Ok(()); // worker failed; its error is reported below
                        }
                    }
                    Message::Done => return Ok(()),
                    other => return Err(unexpected("Objects or Done", &other)),
                }
            }
        })();
        drop(tx);
        let worker_res = worker.join().map_err(|_| Error::Protocol("object writer panicked".into()))?;
        if let Some(b) = build {
            built = Some(b.join().map_err(|_| Error::Protocol("release builder panicked".into()))?);
        }
        worker_res.and(res)
    })?;
    if let Some(id) = pending.iter().next() {
        return Err(Error::MissingObject(*id));
    }
    store.commit()?;
    store.put_descriptor(&desc)?;
    store.record_history(&desc.snapshot, "receive")?;
    store.end_transfer(&desc.manifest)?;
    // Whatever went wrong while building, the content is now complete:
    // activation then rebuilds the release from the store.
    let finished = match (&builder, built) {
        (Some(b), Some(Ok(written))) => b.finish().ok().map(|_| written),
        _ => None,
    };
    drop(builder);
    let staged = match (root, act, finished) {
        (Some(root), Some(act), Some(written)) => Some((root, act, written)),
        _ => None,
    };
    finish_receiver(conn, store, &desc, activate, name.as_deref(), opts, report, staged)
}

fn release_root(opts: &ReceiveOptions) -> ReleaseRoot {
    let root =
        ReleaseRoot::new(opts.release_root.clone().expect("checked before transfer")).with_hooks(opts.hooks.clone());
    match opts.keep_releases {
        Some(keep) => root.with_keep_releases(keep),
        None => root,
    }
}

/// Which files of a release can be built now, and which wait for objects.
struct BuildPlan {
    /// For each missing object, the files (entry indexes) that contain it.
    waiting: std::collections::HashMap<ObjectId, Vec<usize>>,
    /// Per entry, the number of distinct missing objects it still needs.
    remaining: Vec<u32>,
}

impl BuildPlan {
    fn new(manifest: &Manifest, missing: &HashSet<ObjectId>) -> BuildPlan {
        let mut waiting: std::collections::HashMap<ObjectId, Vec<usize>> = Default::default();
        let mut remaining = vec![0u32; manifest.entries.len()];
        for (i, e) in manifest.entries.iter().enumerate() {
            let crate::manifest::EntryKind::File { content, chunks, .. } = &e.kind else { continue };
            let mut ids: Vec<ObjectId> =
                if chunks.is_empty() { vec![*content] } else { chunks.iter().map(|c| c.id).collect() };
            ids.sort_unstable();
            ids.dedup();
            for id in ids.into_iter().filter(|id| missing.contains(id)) {
                waiting.entry(id).or_default().push(i);
                remaining[i] += 1;
            }
        }
        BuildPlan { waiting, remaining }
    }

    /// Keeps intact files and writes those whose content is present, then
    /// writes each remaining file as the last object it needs is stored.
    /// Returns the bytes written.
    fn run(
        mut self,
        b: &TreeBuilder<'_>,
        manifest: &Manifest,
        stored: std::sync::mpsc::Receiver<Vec<ObjectId>>,
    ) -> Result<u64> {
        use crate::manifest::EntryKind;
        b.prepare()?;
        let files: Vec<usize> = (0..manifest.entries.len())
            .filter(|&i| matches!(manifest.entries[i].kind, EntryKind::File { .. }))
            .collect();
        let first = crate::par::install(|| {
            files
                .par_iter()
                .map(|&i| -> Result<(u64, Option<usize>)> {
                    let e = &manifest.entries[i];
                    if b.keep(e)? {
                        Ok((0, None))
                    } else if self.remaining[i] == 0 {
                        Ok((b.write(e)?, None))
                    } else {
                        Ok((0, Some(i)))
                    }
                })
                .collect::<Result<Vec<_>>>()
        })?;
        let mut written: u64 = first.iter().map(|(n, _)| n).sum();
        let mut deferred: HashSet<usize> = first.into_iter().filter_map(|(_, d)| d).collect();
        for ids in stored {
            let mut ready = Vec::new();
            for id in ids {
                for i in self.waiting.remove(&id).unwrap_or_default() {
                    self.remaining[i] -= 1;
                    if self.remaining[i] == 0 && deferred.remove(&i) {
                        ready.push(i);
                    }
                }
            }
            written +=
                crate::par::install(|| ready.par_iter().map(|&i| b.write(&manifest.entries[i])).sum::<Result<u64>>())?;
        }
        if !deferred.is_empty() {
            return Err(Error::Protocol("the transfer ended before every file could be built".into()));
        }
        Ok(written)
    }
}

/// Keeps signatures from both the stored and the offered descriptor.
fn merge_signatures(store: &Store, offered: &Descriptor) -> Result<()> {
    let mut d = store.get_descriptor(&offered.snapshot)?;
    let before = d.signatures.len();
    for s in &offered.signatures {
        if !d.signatures.contains(s) {
            d.signatures.push(s.clone());
        }
    }
    if d.signatures.len() != before {
        store.put_descriptor(&d)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn finish_receiver<R: Read, W: Write>(
    conn: &mut Conn<R, W>,
    store: &Store,
    desc: &Descriptor,
    activate: bool,
    name: Option<&str>,
    opts: &ReceiveOptions,
    mut report: SyncReport,
    staged: Option<(ReleaseRoot, Activation, u64)>,
) -> Result<SyncReport> {
    if let Some(n) = name {
        store.set_ref(n, &desc.snapshot)?;
    }
    if let Some((root, act, written)) = staged {
        report.previous = root.complete(store, act, written)?.previous;
        report.activated = true;
    } else if activate {
        report.previous = release_root(opts).activate(store, &desc.snapshot, false)?.previous;
        report.activated = true;
    }
    conn.send(&Message::Result {
        ok: true,
        message: String::new(),
        activated: report.activated,
        previous: report.previous,
    })?;
    Ok(report)
}

/// Transfers a snapshot between two stores in this process using the wire
/// protocol over in-memory pipes.
pub fn push_local(
    src: &Store,
    dst: &Store,
    snapshot: &ObjectId,
    opts: &ReceiveOptions,
    send: impl Into<SendOptions>,
) -> Result<SyncReport> {
    let send = send.into();
    let (r1, w1) = std::io::pipe().map_err(|e| Error::Transport(format!("creating pipe: {e}")))?;
    let (r2, w2) = std::io::pipe().map_err(|e| Error::Transport(format!("creating pipe: {e}")))?;
    std::thread::scope(|s| {
        let server = s.spawn(move || {
            let mut conn = Conn::new(r1, std::io::BufWriter::with_capacity(1 << 20, w2));
            serve(&mut conn, dst, opts)
        });
        let mut conn = Conn::new(r2, std::io::BufWriter::with_capacity(1 << 20, w1));
        let res = push(&mut conn, src, snapshot, send);
        drop(conn);
        let server_res = server.join().map_err(|_| Error::Protocol("receiver panicked".into()))?;
        match (res, server_res) {
            (Ok(r), Ok(_)) => Ok(r),
            (Err(Error::Transport(_) | Error::Protocol(_)), Err(se)) => Err(se),
            (Err(e), _) => Err(e),
            (Ok(_), Err(e)) => Err(e),
        }
    })
}
