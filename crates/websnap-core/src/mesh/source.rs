//! Multi-source retrieval: [`MeshBucket`] fetches each object a snapshot
//! needs from the best source available at that moment.
//!
//! Sources are the origin (a bucket, or a mesh node that serves the
//! snapshot, such as the machine distributing it) and a bounded set of
//! neighbouring nodes of the group. What each neighbour holds is learned
//! from batched, snapshot-scoped `have` queries; that is only a hint, and
//! every object is verified whatever its source.
//!
//! The scheduler is a simple, explainable greedy one:
//!
//! - Order: rarest first. Among the objects not yet received or requested,
//!   the next one is the one held by the fewest neighbours (ties broken in
//!   an order that differs per node, so nodes start on different objects).
//!   Objects no neighbour holds come first when the origin may be used for
//!   them, which is how seeds bring new content into the group.
//! - Source: the lowest estimated completion time, `latency + (bytes
//!   already queued there + size) / throughput`, from rolling averages of
//!   what each source has delivered, so a fast source stops being chosen
//!   once work queued on it outweighs its speed. Sources in another region
//!   cost more, or are not used, depending on the options.
//! - Origin: seeds use it for whatever no neighbour holds. Other nodes wait
//!   for neighbours, and use it only when no neighbour has made progress
//!   for the stall time (a seed failed, say) or no neighbour is reachable,
//!   if origin fallback is allowed. The `fastest` strategy treats the origin
//!   like any source.
//! - Several small objects for the same source go in one request.
//! - Failures: a source that fails is paused with a growing backoff and its
//!   objects go back to be assigned elsewhere; a neighbour that sends
//!   content that does not verify is not used again; a failed neighbour is
//!   replaced from the remaining nodes. Each object is requested from one
//!   source at a time, so a node never downloads the same object twice at
//!   once.
//!
//! If no source can provide an object, the fetch fails with the objects
//! still missing, and nothing is published.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;

use super::client::{Fetched, Peer};
use crate::bucket::{Bucket, Mutability, object_key, object_limit};
use crate::peer::{Content, verify};
use crate::{Descriptor, Error, ErrorKind, ObjectId, Result, Store};

/// Whether this node may bring content from the origin into the group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Fetches from the origin whatever no neighbour holds.
    Seed,
    /// Fetches from neighbours, and from the origin only as a fallback.
    Peer,
}

/// What the scheduler optimizes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Neighbours first, the origin as seeds and fallback allow; nearby
    /// sources preferred.
    Balanced,
    /// Whichever source is estimated to finish first, the origin included.
    Fastest,
    /// As balanced, but never the origin while any neighbour holds an object.
    LowestOrigin,
    /// As lowest-origin, and other regions only when nothing nearby holds an object.
    LowestBandwidth,
}

impl std::str::FromStr for Strategy {
    type Err = Error;
    fn from_str(s: &str) -> Result<Strategy> {
        Ok(match s {
            "balanced" => Strategy::Balanced,
            "fastest" => Strategy::Fastest,
            "lowest-origin" => Strategy::LowestOrigin,
            "lowest-bandwidth" => Strategy::LowestBandwidth,
            _ => {
                return Err(Error::InvalidArgument(format!(
                    "unknown strategy {s:?} (balanced, fastest, lowest-origin, lowest-bandwidth)"
                )));
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct MeshOptions {
    pub role: Role,
    pub strategy: Strategy,
    /// Whether a non-seed may use the origin when neighbours stall.
    pub origin_fallback: bool,
    /// How long without progress from neighbours counts as stalled.
    pub stall: Duration,
    /// Requests in flight at once.
    pub concurrency: usize,
    /// Neighbours used at once (seeds always included).
    pub max_peers: usize,
    /// This node's region, if regions are used.
    pub region: Option<String>,
    /// Whether neighbours in other regions may be used.
    pub cross_region: bool,
    /// Admit the snapshot to this group as soon as it is known, so this
    /// node's server shares objects while they arrive.
    pub admit_to: Option<String>,
    /// The fetch requires signed descriptors (its trust policy does): a
    /// neighbour's descriptor without a valid signature is not used, so the
    /// signed one is fetched from elsewhere instead of failing the fetch.
    pub require_signed: bool,
    /// Cancels the wait for a neighbour's descriptor or manifest. Object
    /// fetches follow the store's own control.
    pub control: Option<crate::control::Control>,
}

impl Default for MeshOptions {
    fn default() -> Self {
        MeshOptions {
            role: Role::Peer,
            strategy: Strategy::Balanced,
            origin_fallback: true,
            stall: Duration::from_secs(10),
            concurrency: 8,
            max_peers: 16,
            region: None,
            cross_region: true,
            admit_to: None,
            require_signed: false,
            control: None,
        }
    }
}

/// A neighbour: a node of the group and its region.
pub struct Neighbour {
    pub peer: Arc<Peer>,
    pub region: Option<String>,
    /// Seeds are always among the neighbours used.
    pub seed: bool,
}

/// Where the origin is.
pub enum Origin {
    /// A bucket (or descriptor URL) the snapshot was published to.
    Bucket(Box<dyn Bucket>),
    /// A mesh node that serves the whole snapshot, for example the machine
    /// distributing it.
    Node(Arc<Peer>, Option<String>),
}

/// Per-source totals.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceStats {
    pub name: String,
    pub origin: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// Payload bytes received (as sent: compressed objects count compressed),
    /// including content that did not verify.
    pub bytes: u64,
    pub objects: u64,
    /// Requests for content (descriptors, manifests, objects), answered or
    /// not; availability checks are not counted.
    pub requests: u64,
    pub failures: u64,
    /// Objects that did not verify.
    pub corrupt: u64,
}

/// What a fetch through the mesh received, measured.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MeshStats {
    pub origin_bytes: u64,
    pub peer_bytes: u64,
    /// Peer bytes from nodes in another region.
    pub cross_region_bytes: u64,
    /// Objects requested again from another source after a failure.
    pub reassigned: u64,
    pub verification_failures: u64,
    pub sources: Vec<SourceStats>,
}

/// Rolling estimates and state of one source.
struct Health {
    /// Bytes per second, exponentially weighted.
    rate: f64,
    /// Seconds per request before bytes flow, exponentially weighted.
    latency: f64,
    queued_bytes: u64,
    in_flight: usize,
    failures_in_a_row: u32,
    paused_until: Option<Instant>,
    /// Sent content that did not verify: never used again.
    banned: bool,
    /// Gave up on: replaced by another neighbour.
    dropped: bool,
}

struct Source {
    name: String,
    region: Option<String>,
    origin: bool,
    seed: bool,
    peer: Option<Arc<Peer>>,
    health: Mutex<Health>,
    stats: Mutex<SourceStats>,
}

impl Source {
    fn new(name: &str, region: Option<String>, origin: bool, seed: bool, peer: Option<Arc<Peer>>) -> Source {
        let (rate, latency) = if origin { (50e6, 0.02) } else { (50e6, 0.005) };
        Source {
            name: name.into(),
            region: region.clone(),
            origin,
            seed,
            peer,
            health: Mutex::new(Health {
                rate,
                latency,
                queued_bytes: 0,
                in_flight: 0,
                failures_in_a_row: 0,
                paused_until: None,
                banned: false,
                dropped: false,
            }),
            stats: Mutex::new(SourceStats { name: name.into(), origin, region, ..Default::default() }),
        }
    }

    fn usable(&self, now: Instant) -> bool {
        let h = self.health.lock().unwrap_or_else(|e| e.into_inner());
        !h.banned && !h.dropped && h.paused_until.is_none_or(|t| now >= t)
    }
}

/// An origin bucket with mesh neighbours in front of it. See the module
/// documentation.
pub struct MeshBucket {
    origin_bucket: Option<Box<dyn Bucket>>,
    /// Index 0 is the origin; neighbours follow.
    sources: Vec<Source>,
    /// Neighbours in use; the others replace ones that fail.
    active: Mutex<Vec<usize>>,
    opts: MeshOptions,
    reassigned: AtomicU64,
    salt: u64,
    /// The manifest checked along with a neighbour's descriptor, kept for
    /// the request for it that follows.
    checked_manifest: Mutex<Option<(ObjectId, Vec<u8>)>>,
}

impl MeshBucket {
    pub fn new(origin: Origin, neighbours: Vec<Neighbour>, opts: MeshOptions) -> MeshBucket {
        let (origin_bucket, origin_source) = match origin {
            Origin::Bucket(b) => {
                let name = b.describe();
                (Some(b), Source::new(&name, None, true, false, None))
            }
            Origin::Node(p, region) => {
                let name = p.name().to_string();
                (None, Source::new(&name, region, true, false, Some(p)))
            }
        };
        let mut sources = vec![origin_source];
        sources.extend(neighbours.into_iter().map(|n| {
            let name = n.peer.name().to_string();
            Source::new(&name, n.region, false, n.seed, Some(n.peer))
        }));
        let mut r = [0u8; 8];
        let salt = if getrandom::fill(&mut r).is_ok() { u64::from_le_bytes(r) } else { 0x9e37_79b9_7f4a_7c15 };
        let mesh = MeshBucket {
            origin_bucket,
            sources,
            active: Mutex::new(Vec::new()),
            opts,
            reassigned: AtomicU64::new(0),
            salt,
            checked_manifest: Mutex::new(None),
        };
        mesh.fill_active();
        mesh
    }

    /// Chooses neighbours: every seed, then nearby nodes, then others, up to
    /// `max_peers`, in an order that differs per node.
    fn fill_active(&self) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active.retain(|&i| {
            let h = self.sources[i].health.lock().unwrap_or_else(|e| e.into_inner());
            !h.banned && !h.dropped
        });
        let mut spare: Vec<usize> = (1..self.sources.len())
            .filter(|i| !active.contains(i))
            .filter(|&i| {
                let h = self.sources[i].health.lock().unwrap_or_else(|e| e.into_inner());
                !h.banned && !h.dropped
            })
            .filter(|&i| self.opts.cross_region || self.same_region(i) != Some(false))
            .collect();
        spare.sort_by_key(|&i| {
            let s = &self.sources[i];
            (!s.seed, self.same_region(i) == Some(false), mix(self.salt ^ i as u64))
        });
        for i in spare {
            if active.len() >= self.opts.max_peers.max(1) && !self.sources[i].seed {
                break;
            }
            active.push(i);
        }
    }

    /// Whether source `i` is in this node's region: `None` if either has none.
    fn same_region(&self, i: usize) -> Option<bool> {
        match (&self.opts.region, &self.sources[i].region) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        }
    }

    /// Measured totals so far.
    pub fn stats(&self) -> MeshStats {
        let mut m = MeshStats { reassigned: self.reassigned.load(Ordering::Relaxed), ..Default::default() };
        for (i, s) in self.sources.iter().enumerate() {
            let st = s.stats.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if s.origin {
                m.origin_bytes += st.bytes;
            } else {
                m.peer_bytes += st.bytes;
                if self.same_region(i) == Some(false) {
                    m.cross_region_bytes += st.bytes;
                }
            }
            m.verification_failures += st.corrupt;
            if st.requests > 0 || s.origin {
                m.sources.push(st);
            }
        }
        m
    }

    fn record(&self, i: usize, bytes: u64, objects: u64, elapsed: Duration) {
        let s = &self.sources[i];
        let mut st = s.stats.lock().unwrap_or_else(|e| e.into_inner());
        st.bytes += bytes;
        st.objects += objects;
        drop(st);
        let mut h = s.health.lock().unwrap_or_else(|e| e.into_inner());
        let secs = elapsed.as_secs_f64().max(1e-4);
        // Small answers say more about latency than throughput.
        if bytes >= 256 << 10 {
            h.rate = 0.7 * h.rate + 0.3 * (bytes as f64 / secs);
        } else {
            h.latency = 0.7 * h.latency + 0.3 * secs;
        }
        h.failures_in_a_row = 0;
        h.paused_until = None;
    }

    /// Counts a request to source `i`, made whatever its outcome.
    fn requested(&self, i: usize) {
        self.sources[i].stats.lock().unwrap_or_else(|e| e.into_inner()).requests += 1;
    }

    /// Counts bytes received from source `i` that were not used.
    fn rejected_bytes(&self, i: usize, bytes: u64) {
        self.sources[i].stats.lock().unwrap_or_else(|e| e.into_inner()).bytes += bytes;
    }

    /// Gives sources that failed in an earlier fetch another chance: a node
    /// that restarted is usable again. Banned ones stay out.
    fn revive(&self) {
        for s in &self.sources {
            let mut h = s.health.lock().unwrap_or_else(|e| e.into_inner());
            h.dropped = false;
            h.failures_in_a_row = 0;
            h.paused_until = None;
        }
        self.fill_active();
    }

    /// Records a failed request: the source pauses for a backoff that grows
    /// while it keeps failing; a neighbour other than a seed failing
    /// persistently is replaced for the rest of the fetch.
    fn failed(&self, i: usize) {
        let s = &self.sources[i];
        s.stats.lock().unwrap_or_else(|e| e.into_inner()).failures += 1;
        let mut h = s.health.lock().unwrap_or_else(|e| e.into_inner());
        h.failures_in_a_row += 1;
        let backoff =
            Duration::from_millis(200).saturating_mul(1 << h.failures_in_a_row.min(6)).min(Duration::from_secs(10));
        h.paused_until = Some(Instant::now() + backoff);
        // Seeds stay: they hold what the others are waiting for.
        if !s.origin && !s.seed && h.failures_in_a_row >= 5 {
            h.dropped = true;
            drop(h);
            self.fill_active();
        }
    }

    fn corrupt(&self, i: usize) {
        let s = &self.sources[i];
        s.stats.lock().unwrap_or_else(|e| e.into_inner()).corrupt += 1;
        if s.origin {
            // The origin is not banned: there may be nowhere else to go,
            // and the fetch fails if it keeps sending bad content.
            self.failed(i);
            return;
        }
        s.health.lock().unwrap_or_else(|e| e.into_inner()).banned = true;
        self.fill_active();
    }

    fn get_origin(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let start = Instant::now();
        self.requested(0);
        let r = match (&self.origin_bucket, &self.sources[0].peer) {
            (Some(b), _) => b.get(key, limit),
            (None, Some(p)) => match key.strip_prefix("snapshots/").and_then(|k| k.strip_suffix(".snap.json")) {
                Some(hex) => match ObjectId::from_hex(hex) {
                    Some(id) => p.descriptor(&id),
                    None => Ok(None),
                },
                None => match key.strip_prefix("manifests/").and_then(ObjectId::from_hex) {
                    Some(id) => p.manifest(&id, limit),
                    None => Ok(None),
                },
            },
            (None, None) => Ok(None),
        };
        match &r {
            Ok(Some(b)) => self.record(0, b.len() as u64, 0, start.elapsed()),
            Ok(None) => {}
            Err(_) => self.failed(0),
        }
        r
    }
}

/// What a neighbour's answer turned out to be.
enum Checked {
    Good(Vec<u8>),
    /// Consistent, but not signed as the fetch requires: try elsewhere.
    Unsigned,
    Corrupt,
}

impl Checked {
    fn from(ok: bool, body: Vec<u8>) -> Checked {
        if ok { Checked::Good(body) } else { Checked::Corrupt }
    }
}

impl MeshBucket {
    /// Checks a neighbour's descriptor for snapshot `s` against the
    /// manifest it names, fetched from the same neighbour: everything the
    /// manifest determines must match it, and signatures that do not verify
    /// are dropped. Returns the descriptor to use.
    fn check_descriptor(&self, p: &Peer, s: &ObjectId, body: &[u8]) -> Checked {
        let Ok(mut d) = Descriptor::from_json(body) else { return Checked::Corrupt };
        if d.snapshot != *s || d.release.is_some() {
            return Checked::Corrupt;
        }
        let limits = crate::Limits::default();
        let max = limits.max_manifest_bytes;
        let Ok(Some(encoded)) = p.manifest(&d.manifest, max + 4096) else { return Checked::Corrupt };
        if !verify(Content::Manifest(d.manifest), &encoded, max) {
            return Checked::Corrupt;
        }
        let plain = if encoded.starts_with(&crate::bucket::ZSTD_MAGIC) {
            let size = crate::codec::zstd_content_size(&encoded).unwrap_or(0) as usize;
            match crate::codec::decode(crate::codec::Codec::Zstd, &encoded, size, d.manifest) {
                Ok(b) => b,
                Err(_) => return Checked::Corrupt,
            }
        } else {
            encoded.clone()
        };
        let Ok(manifest) = crate::Manifest::decode(&plain, &limits) else { return Checked::Corrupt };
        let expected = Descriptor::for_manifest(&manifest);
        if (expected.snapshot, expected.manifest, expected.size, expected.files, &expected.requires)
            != (d.snapshot, d.manifest, d.size, d.files, &d.requires)
        {
            return Checked::Corrupt;
        }
        d.signatures
            .retain(|sig| crate::sign::PublicKey::parse(&sig.key).is_ok_and(|k| k.verify(&d.snapshot, sig).is_ok()));
        if self.opts.require_signed && d.signatures.is_empty() {
            return Checked::Unsigned;
        }
        *self.checked_manifest.lock().unwrap_or_else(|e| e.into_inner()) = Some((d.manifest, encoded));
        match serde_json::to_vec(&d) {
            Ok(b) => Checked::Good(b),
            Err(_) => Checked::Corrupt,
        }
    }
}

fn mix(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

impl Bucket for MeshBucket {
    /// Descriptors by identity and manifests come from a neighbour when one
    /// has them (checked against the identity asked for), else the origin;
    /// everything else only from the origin.
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let snapshot =
            key.strip_prefix("snapshots/").and_then(|k| k.strip_suffix(".snap.json")).and_then(ObjectId::from_hex);
        let manifest = key.strip_prefix("manifests/").and_then(ObjectId::from_hex);
        if let Some(m) = manifest {
            let cached = self.checked_manifest.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((id, body)) = cached.as_ref()
                && *id == m
            {
                return Ok(Some(body.clone()));
            }
        }
        if snapshot.is_some() || manifest.is_some() {
            // A peer waits a while for a neighbour to have it (seeds admit a
            // snapshot as soon as they hold its manifest) before asking the
            // origin, so the origin does not send every node the manifest.
            let deadline = Instant::now() + if self.opts.role == Role::Peer { self.opts.stall } else { Duration::ZERO };
            let cancelled = || self.opts.control.as_ref().map_or(Ok(()), |c| c.check());
            loop {
                cancelled()?;
                let active = self.active.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let now = Instant::now();
                let mut any = false;
                for i in active.into_iter().filter(|&i| self.sources[i].usable(now)) {
                    let Some(p) = &self.sources[i].peer else { continue };
                    any = true;
                    let start = Instant::now();
                    self.requested(i);
                    let r = match (snapshot, manifest) {
                        (Some(s), _) => p.descriptor(&s),
                        (_, Some(m)) => p.manifest(&m, limit),
                        _ => unreachable!(),
                    };
                    match r {
                        Ok(Some(body)) => {
                            let received = body.len() as u64;
                            let checked = match (snapshot, manifest) {
                                (Some(s), _) => self.check_descriptor(p, &s, &body),
                                (_, Some(m)) => Checked::from(verify(Content::Manifest(m), &body, limit), body),
                                _ => Checked::Corrupt,
                            };
                            match checked {
                                Checked::Good(body) => {
                                    self.record(i, body.len() as u64, 0, start.elapsed());
                                    return Ok(Some(body));
                                }
                                Checked::Unsigned => self.rejected_bytes(i, received),
                                Checked::Corrupt => {
                                    self.rejected_bytes(i, received);
                                    self.corrupt(i);
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(e) if e.kind() == ErrorKind::Cancelled => return Err(e),
                        Err(_) => self.failed(i),
                    }
                }
                if !any || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            // Without origin fallback a peer takes nothing from the origin
            // that a neighbour could supply.
            let o = &self.opts;
            if o.role == Role::Peer && !o.origin_fallback && o.strategy != Strategy::Fastest {
                return Err(Error::Transport(format!(
                    "no reachable source holds {key}: no neighbour has it and origin fallback is off"
                )));
            }
        }
        self.get_origin(key, limit)
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str, mutability: Mutability) -> Result<()> {
        match &self.origin_bucket {
            Some(b) => b.put(key, body, content_type, mutability),
            None => Err(Error::Unsupported("a mesh node is read-only".into())),
        }
    }

    fn describe(&self) -> String {
        // Receiver state is kept per origin, whichever nodes helped.
        match &self.origin_bucket {
            Some(b) => b.describe(),
            None => format!("mesh:{}", self.sources[0].name),
        }
    }

    fn get_objects(
        &self,
        store: &Store,
        snapshot: &Descriptor,
        wanted: &[(ObjectId, u64)],
        put: &(dyn Fn(ObjectId, u64, Vec<u8>) -> Result<()> + Sync),
    ) -> Result<()> {
        if let Some(group) = &self.opts.admit_to {
            super::admit(store, group, snapshot)?;
        }
        if wanted.is_empty() {
            return Ok(());
        }
        self.revive();
        let sched = Sched::new(self, snapshot.snapshot, wanted);
        let workers = self.opts.concurrency.clamp(1, 64).min(wanted.len());
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| sched.work(store, put));
            }
        });
        let st = sched.state.into_inner().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = st.fatal {
            return Err(e);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Pending,
    InFlight,
    Done,
}

struct State {
    status: Vec<Status>,
    /// Per object, the sources known to hold it (bit i = source i, up to
    /// 64 sources tracked; more neighbours than that are not used at once).
    held: Vec<u64>,
    /// Per object, the sources that answered they do not hold it after
    /// claiming to: their claims are not believed again in this fetch.
    denied: Vec<u64>,
    remaining: usize,
    in_flight: usize,
    /// When anything last arrived, or a neighbour newly claimed an object.
    last_progress: Instant,
    /// When a neighbour last delivered or newly claimed an object: a peer
    /// falls back to the origin while this is older than the stall time.
    peer_progress: Instant,
    last_refresh: Option<Instant>,
    refresh_every: Duration,
    refreshing: bool,
    /// Where the next availability query starts in the pending list.
    cursor: usize,
    fatal: Option<Error>,
}

struct Sched<'a> {
    mesh: &'a MeshBucket,
    snapshot: ObjectId,
    wanted: &'a [(ObjectId, u64)],
    /// A per-node order for ties, so nodes start on different objects.
    order: Vec<u64>,
    state: Mutex<State>,
    cv: Condvar,
}

/// One request: objects (indices into `wanted`) from a source.
struct Job {
    source: usize,
    objects: Vec<usize>,
}

/// Objects asked about in one availability query per neighbour.
const HAVE_WINDOW: usize = 4096;
/// Requests are filled with small objects up to this many bytes.
const BATCH_TARGET: u64 = 1 << 20;
const BATCH_OBJECTS: usize = 64;

impl<'a> Sched<'a> {
    fn new(mesh: &'a MeshBucket, snapshot: ObjectId, wanted: &'a [(ObjectId, u64)]) -> Sched<'a> {
        let order = (0..wanted.len()).map(|i| mix(mesh.salt ^ (i as u64).wrapping_mul(0x9e37_79b9))).collect();
        Sched {
            mesh,
            snapshot,
            wanted,
            order,
            state: Mutex::new(State {
                status: vec![Status::Pending; wanted.len()],
                held: vec![0; wanted.len()],
                denied: vec![0; wanted.len()],
                remaining: wanted.len(),
                in_flight: 0,
                last_progress: Instant::now(),
                peer_progress: Instant::now(),
                last_refresh: None,
                refresh_every: Duration::from_millis(200),
                refreshing: false,
                cursor: 0,
                fatal: None,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn work(&self, store: &Store, put: &(dyn Fn(ObjectId, u64, Vec<u8>) -> Result<()> + Sync)) {
        loop {
            let job = {
                let mut st = self.lock();
                loop {
                    if st.fatal.is_some() || st.remaining == 0 {
                        self.cv.notify_all();
                        return;
                    }
                    if let Err(e) = store.control().check() {
                        st.fatal.get_or_insert(e);
                        continue;
                    }
                    let due = st.last_refresh.is_none_or(|t| t.elapsed() >= st.refresh_every);
                    if due && !st.refreshing && self.mesh.sources.len() > 1 {
                        st.refreshing = true;
                        drop(st);
                        self.refresh();
                        st = self.lock();
                        st.refreshing = false;
                        self.cv.notify_all();
                        continue;
                    }
                    if let Some(job) = self.pick(&mut st) {
                        break job;
                    }
                    if st.in_flight == 0 && !st.refreshing && self.hopeless(&st) {
                        st.fatal = Some(self.missing_error(&st));
                        continue;
                    }
                    st = self.cv.wait_timeout(st, Duration::from_millis(100)).unwrap_or_else(|e| e.into_inner()).0;
                }
            };
            self.run(job, put);
        }
    }

    /// Whether nothing pending can come from anywhere any more.
    fn hopeless(&self, st: &State) -> bool {
        let now = Instant::now();
        let peers_left = self
            .mesh
            .active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|&i| !self.mesh.sources[i].health.lock().unwrap_or_else(|e| e.into_inner()).banned);
        let origin_possible = self.mesh.opts.role == Role::Seed
            || self.mesh.opts.origin_fallback
            || self.mesh.opts.strategy == Strategy::Fastest;
        let origin_failing =
            self.mesh.sources[0].health.lock().unwrap_or_else(|e| e.into_inner()).failures_in_a_row >= 8;
        // With no neighbours left and the origin unusable or failing
        // persistently, or with nothing moving for three stall periods.
        ((!peers_left || !self.mesh.sources[1..].iter().any(|s| s.usable(now))) && (!origin_possible || origin_failing))
            || st.last_progress.elapsed() > self.mesh.opts.stall * 3 && (!origin_possible || origin_failing)
    }

    fn missing_error(&self, st: &State) -> Error {
        let missing: Vec<ObjectId> =
            (0..self.wanted.len()).filter(|&i| st.status[i] != Status::Done).map(|i| self.wanted[i].0).collect();
        let bytes: u64 =
            (0..self.wanted.len()).filter(|&i| st.status[i] != Status::Done).map(|i| self.wanted[i].1).sum();
        let first: Vec<String> = missing.iter().take(3).map(|m| m.to_string()).collect();
        Error::Transport(format!(
            "no reachable source holds {} object(s) ({bytes} bytes) of {}, for example {}",
            missing.len(),
            self.snapshot,
            first.join(", ")
        ))
    }

    /// Asks each usable neighbour which pending objects it holds, a window
    /// at a time. Slows down while nothing new turns up.
    fn refresh(&self) {
        let (ids, idx) = {
            let mut st = self.lock();
            let pending: Vec<usize> = (0..self.wanted.len()).filter(|&i| st.status[i] == Status::Pending).collect();
            if pending.is_empty() {
                st.last_refresh = Some(Instant::now());
                return;
            }
            let start = st.cursor % pending.len();
            let idx: Vec<usize> =
                pending.iter().cycle().skip(start).take(pending.len().min(HAVE_WINDOW)).copied().collect();
            st.cursor = start + idx.len();
            (idx.iter().map(|&i| self.wanted[i].0).collect::<Vec<_>>(), idx)
        };
        let active = self.mesh.active.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let now = Instant::now();
        let mut found_new = false;
        for i in active.into_iter().filter(|&i| i < 64 && self.mesh.sources[i].usable(now)) {
            let Some(p) = &self.mesh.sources[i].peer else { continue };
            match p.have(&self.snapshot, &ids) {
                Ok(Some(bits)) => {
                    let mut st = self.lock();
                    for (k, &has) in bits.iter().enumerate() {
                        let o = idx[k];
                        let was = st.held[o] & (1 << i) != 0;
                        if has && !was && st.denied[o] & (1 << i) == 0 {
                            st.held[o] |= 1 << i;
                            found_new = true;
                        } else if !has && was {
                            st.held[o] &= !(1 << i);
                        }
                    }
                }
                // Not admitted there (yet): holds nothing for us.
                Ok(None) => {}
                Err(e) if e.kind() == ErrorKind::Cancelled => return,
                Err(_) => self.mesh.failed(i),
            }
        }
        let mut st = self.lock();
        st.last_refresh = Some(Instant::now());
        if found_new {
            st.last_progress = Instant::now();
            st.peer_progress = st.last_progress;
            st.refresh_every = Duration::from_millis(200);
        } else {
            st.refresh_every = (st.refresh_every * 2).min(Duration::from_secs(2));
        }
    }

    fn origin_allowed(&self, st: &State, any_peer: bool) -> bool {
        let o = &self.mesh.opts;
        match (o.strategy, o.role) {
            (Strategy::Fastest, _) => true,
            (_, Role::Seed) => true,
            (_, Role::Peer) => o.origin_fallback && (!any_peer || st.peer_progress.elapsed() >= o.stall),
        }
    }

    /// Estimated seconds for `source` to deliver `bytes` more.
    fn cost(&self, source: usize, bytes: u64) -> f64 {
        let s = &self.mesh.sources[source];
        let h = s.health.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = h.latency + (h.queued_bytes + bytes) as f64 / h.rate.max(1e3);
        if !s.origin && self.mesh.same_region(source) == Some(false) {
            c *= match self.mesh.opts.strategy {
                Strategy::LowestBandwidth => 100.0,
                _ => 4.0,
            };
        }
        if s.origin && self.mesh.opts.strategy == Strategy::Balanced && self.mesh.opts.role == Role::Peer {
            c *= 4.0;
        }
        c
    }

    /// Chooses the next request, marking its objects in flight.
    fn pick(&self, st: &mut State) -> Option<Job> {
        let now = Instant::now();
        let active = self.mesh.active.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let usable: Vec<usize> = active.into_iter().filter(|&i| i < 64 && self.mesh.sources[i].usable(now)).collect();
        let usable_mask: u64 = usable.iter().fold(0, |m, &i| m | 1 << i);
        let origin_ok = self.mesh.sources[0].usable(now) && self.origin_allowed(st, !usable.is_empty());
        let strategy = self.mesh.opts.strategy;

        // Rarest first: fewest usable holders, objects only the origin can
        // give first when it may be used; ties in this node's order.
        let mut best: Option<(u32, u64, usize)> = None;
        for (o, status) in st.status.iter().enumerate() {
            if *status != Status::Pending {
                continue;
            }
            let holders = (st.held[o] & usable_mask).count_ones();
            if holders == 0 && !origin_ok {
                continue;
            }
            let key = (holders, self.order[o], o);
            if best.is_none_or(|b| key < b) {
                best = Some(key);
            }
        }
        let (_, _, first) = best?;
        let size = self.wanted[first].1;
        let holders = st.held[first] & usable_mask;
        let mut choice: Option<(f64, usize)> = None;
        for &i in &usable {
            if holders & (1 << i) != 0 {
                let c = self.cost(i, size);
                if choice.is_none_or(|(b, _)| c < b) {
                    choice = Some((c, i));
                }
            }
        }
        let origin_considered = origin_ok
            && match strategy {
                Strategy::Fastest | Strategy::Balanced => true,
                Strategy::LowestOrigin | Strategy::LowestBandwidth => holders == 0,
            };
        if origin_considered {
            let c = self.cost(0, size);
            if choice.is_none_or(|(b, _)| c < b) {
                choice = Some((c, 0));
            }
        }
        let (_, source) = choice?;
        let mut objects = vec![first];
        // A bucket origin answers one object per request.
        let batches = self.mesh.sources[source].peer.is_some();
        if batches && size < BATCH_TARGET {
            let mut bytes = size;
            for (o, status) in st.status.iter().enumerate() {
                if objects.len() >= BATCH_OBJECTS || bytes >= BATCH_TARGET {
                    break;
                }
                let (_, len) = self.wanted[o];
                let has = if source == 0 { true } else { st.held[o] & (1 << source) != 0 };
                if o != first && *status == Status::Pending && has && len < BATCH_TARGET && bytes + len <= BATCH_TARGET
                {
                    // Seeds and the origin: only what no usable neighbour holds.
                    if source == 0 && st.held[o] & usable_mask != 0 && strategy != Strategy::Fastest {
                        continue;
                    }
                    objects.push(o);
                    bytes += len;
                }
            }
        }
        let bytes: u64 = objects.iter().map(|&o| self.wanted[o].1).sum();
        for &o in &objects {
            st.status[o] = Status::InFlight;
        }
        st.in_flight += 1;
        let mut h = self.mesh.sources[source].health.lock().unwrap_or_else(|e| e.into_inner());
        h.queued_bytes += bytes;
        h.in_flight += 1;
        Some(Job { source, objects })
    }

    fn run(&self, job: Job, put: &(dyn Fn(ObjectId, u64, Vec<u8>) -> Result<()> + Sync)) {
        let src = &self.mesh.sources[job.source];
        let queued: u64 = job.objects.iter().map(|&o| self.wanted[o].1).sum();
        let start = Instant::now();
        let ids: Vec<ObjectId> = job.objects.iter().map(|&o| self.wanted[o].0).collect();
        self.mesh.requested(job.source);
        let answers: Result<Vec<Fetched>> = match (&src.peer, &self.mesh.origin_bucket) {
            (Some(p), _) => {
                let limit: u64 = job.objects.iter().map(|&o| object_limit(self.wanted[o].1) + 9).sum();
                p.objects(&self.snapshot, &ids, limit + 64)
            }
            (None, Some(b)) => {
                let (id, len) = self.wanted[job.objects[0]];
                b.get(&object_key(&id), object_limit(len)).map(|r| vec![r.map_or(Fetched::Missing, Fetched::Found)])
            }
            (None, None) => Ok(vec![Fetched::Missing]),
        };
        {
            let mut h = src.health.lock().unwrap_or_else(|e| e.into_inner());
            h.queued_bytes = h.queued_bytes.saturating_sub(queued);
            h.in_flight = h.in_flight.saturating_sub(1);
        }
        let mut done = Vec::new();
        let mut retry = Vec::new();
        let mut denied = Vec::new();
        let mut bytes = 0u64;
        let mut fatal = None;
        let mut bad_source = false;
        match answers {
            Ok(answers) => {
                for (&o, answer) in job.objects.iter().zip(answers) {
                    let (id, len) = self.wanted[o];
                    match answer {
                        Fetched::Found(body) => {
                            let n = body.len() as u64;
                            match put(id, len, body) {
                                Ok(()) => {
                                    bytes += n;
                                    done.push(o);
                                }
                                Err(e) if e.kind() == ErrorKind::Integrity || e.kind() == ErrorKind::Limit => {
                                    self.mesh.rejected_bytes(job.source, n);
                                    bad_source = true;
                                    retry.push((o, true));
                                }
                                Err(e) => {
                                    fatal = Some(e);
                                    retry.push((o, false));
                                }
                            }
                        }
                        // Stale availability: it no longer holds it.
                        Fetched::Missing => {
                            retry.push((o, true));
                            denied.push(o);
                        }
                        Fetched::NotSent => retry.push((o, false)),
                    }
                }
                if !done.is_empty() {
                    self.mesh.record(job.source, bytes, done.len() as u64, start.elapsed());
                } else if retry.iter().any(|&(_, lost)| lost) && !bad_source && job.source == 0 {
                    // The origin lacks an object: nothing else can help.
                    let (id, _) = self.wanted[job.objects[0]];
                    fatal.get_or_insert(Error::MissingObject(id));
                } else if !bad_source && fatal.is_none() {
                    // A neighbour that sends nothing of what it claimed to
                    // hold is failing, whatever it answers.
                    self.mesh.failed(job.source);
                }
            }
            Err(e) if e.kind() == ErrorKind::Cancelled => {
                fatal = Some(e);
                retry.extend(job.objects.iter().map(|&o| (o, false)));
            }
            Err(_) => {
                self.mesh.failed(job.source);
                retry.extend(job.objects.iter().map(|&o| (o, true)));
            }
        }
        if bad_source {
            self.mesh.corrupt(job.source);
        }
        let mut st = self.lock();
        st.in_flight -= 1;
        for &o in &done {
            st.status[o] = Status::Done;
            st.remaining -= 1;
        }
        if !done.is_empty() {
            st.last_progress = Instant::now();
            if job.source != 0 {
                st.peer_progress = st.last_progress;
            }
        }
        for &(o, lost) in &retry {
            st.status[o] = Status::Pending;
            if lost {
                st.held[o] &= !(1u64 << job.source.min(63));
                self.mesh.reassigned.fetch_add(1, Ordering::Relaxed);
            }
        }
        if job.source != 0 {
            for &o in &denied {
                st.denied[o] |= 1u64 << job.source.min(63);
            }
        }
        if let Some(e) = fatal {
            st.fatal.get_or_insert(e);
        }
        self.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strategies_parse() {
        for s in ["balanced", "fastest", "lowest-origin", "lowest-bandwidth"] {
            s.parse::<Strategy>().unwrap();
        }
        assert!("quickest".parse::<Strategy>().is_err());
    }
}
