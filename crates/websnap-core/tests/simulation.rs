//! Deterministic simulation: one publisher and several receivers sharing a
//! bucket that fails in seeded ways (transport errors, corrupted, truncated
//! and missing objects, stale references, interrupted transfers). Receivers
//! update at random moments, so they skip releases, and collect garbage.
//!
//! After every step the harness checks that a receiver is either on a fully
//! verified release or unchanged, never on an older release than one it
//! accepted, and at the end that every receiver converges once faults stop.
//!
//! The fault schedule is a pure function of the seed, the step and the key,
//! so a failing seed replays exactly:
//!
//! ```sh
//! WEBSNAP_SIM_SEED=1234 cargo test -p websnap-core --test simulation
//! WEBSNAP_SIM_SEEDS=200 WEBSNAP_SIM_STEPS=120 cargo test -p websnap-core --test simulation --release
//! ```
//!
//! Transfers run one request at a time so that a seed replays; with
//! `WEBSNAP_BUCKET_CONCURRENCY=16` they run in parallel, as in production,
//! and the same invariants are checked without exact replay.

mod common;

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use common::*;
use websnap_core::bucket::{self, Bucket, DirBucket, Mutability};
use websnap_core::deploy::ReleaseRoot;
use websnap_core::release::ReleaseOptions;
use websnap_core::sign::{SecretKey, TrustPolicy};
use websnap_core::store::{Access, GcOptions, StoreOptions};
use websnap_core::{Error, ErrorKind, ObjectId, PackOptions, Result, create_snapshot};

fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E3779B97F4A7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D049BB133111EB);
    x ^ (x >> 31)
}

fn hash_str(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// A sequential generator for the harness's own choices.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = mix(self.0);
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Counts {
    transport: u64,
    corrupt: u64,
    truncated: u64,
    missing: u64,
    stale: u64,
    interrupted: u64,
    put_failures: u64,
}

/// A bucket whose faults depend only on (seed, step, key): parallel fetches
/// draw the same faults in any order.
struct FaultyBucket {
    inner: DirBucket,
    seed: u64,
    step: AtomicU64,
    enabled: AtomicBool,
    /// The publisher reads the bucket itself, never through a cache, so it
    /// is not served stale references.
    publishing: AtomicBool,
    /// Every body each reference ever had, for stale reads.
    history: Mutex<HashMap<String, Vec<Vec<u8>>>>,
    counts: Mutex<Counts>,
}

impl FaultyBucket {
    fn roll(&self, key: &str, salt: u64) -> u64 {
        mix(self.seed ^ mix(self.step.load(Ordering::SeqCst) ^ mix(hash_str(key) ^ salt))) % 1000
    }
    fn count(&self, f: impl FnOnce(&mut Counts)) {
        f(&mut self.counts.lock().unwrap());
    }
}

impl Bucket for FaultyBucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        if !self.enabled.load(Ordering::SeqCst) {
            return self.inner.get(key, limit);
        }
        let r = self.roll(key, 1);
        let object = key.starts_with("objects/");
        if r < 25 {
            self.count(|c| c.transport += 1);
            return Err(Error::Transport(format!("injected failure reading {key}")));
        }
        if r < 35 {
            self.count(|c| c.interrupted += 1);
            return Err(Error::Cancelled);
        }
        if key.starts_with("refs/") && r < 80 && !self.publishing.load(Ordering::SeqCst) {
            let h = self.history.lock().unwrap();
            if let Some(bodies) = h.get(key).filter(|b| b.len() > 1) {
                self.count(|c| c.stale += 1);
                let pick = (self.roll(key, 2) as usize) % (bodies.len() - 1);
                return Ok(Some(bodies[pick].clone()));
            }
        }
        let body = self.inner.get(key, limit)?;
        match (object, body) {
            (true, Some(mut b)) if r < 55 && !b.is_empty() => {
                self.count(|c| c.corrupt += 1);
                let i = (self.roll(key, 3) as usize) % b.len();
                b[i] ^= 0x5a;
                Ok(Some(b))
            }
            (true, Some(mut b)) if r < 65 && b.len() > 1 => {
                self.count(|c| c.truncated += 1);
                b.truncate(b.len() / 2);
                Ok(Some(b))
            }
            (true, Some(_)) if r < 75 => {
                self.count(|c| c.missing += 1);
                Ok(None)
            }
            (_, b) => Ok(b),
        }
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str, mutability: Mutability) -> Result<()> {
        if self.enabled.load(Ordering::SeqCst) && self.roll(key, 4) < 40 {
            self.count(|c| c.put_failures += 1);
            return Err(Error::Transport(format!("injected failure writing {key}")));
        }
        self.inner.put(key, body, content_type, mutability)?;
        if key.starts_with("refs/") {
            self.history.lock().unwrap().entry(key.to_string()).or_default().push(body.to_vec());
        }
        Ok(())
    }

    fn describe(&self) -> String {
        self.inner.describe()
    }
}

struct Receiver {
    root: std::path::PathBuf,
    /// Index into the published releases of the newest one accepted.
    accepted: Option<usize>,
}

const REF: &str = "refs/stable.snap.json";

fn store_opts() -> StoreOptions {
    StoreOptions { durable: false, ..Default::default() }
}

fn receiver_current(r: &Receiver) -> Option<ObjectId> {
    ReleaseRoot::new(&r.root).current().unwrap()
}

/// Changes a few files of the application, deterministically.
fn edit(src: &Path, rng: &mut Rng) {
    for _ in 0..1 + rng.below(3) {
        let n = rng.below(12);
        let len = [10, 300, 4000, 70_000][rng.below(4) as usize];
        write(src, &format!("assets/f{n}.bin"), &noise(len, rng.next()));
    }
    if rng.below(5) == 0 {
        let _ = std::fs::remove_file(src.join(format!("assets/f{}.bin", rng.below(12))));
    }
}

/// One request at a time, so a transfer stops at the same object on every
/// run of a seed. Setting WEBSNAP_BUCKET_CONCURRENCY exercises parallel
/// transfers instead, without exact replay. Returns whether transfers are
/// sequential.
fn sequential() -> bool {
    static SET: std::sync::Once = std::sync::Once::new();
    SET.call_once(|| {
        if std::env::var_os("WEBSNAP_BUCKET_CONCURRENCY").is_none() {
            // SAFETY: every test calls this before anything in it reads the
            // environment, and Once makes the others wait until this write
            // is done; no thread reads the environment during it.
            unsafe { std::env::set_var("WEBSNAP_BUCKET_CONCURRENCY", "1") };
        }
    });
    std::env::var("WEBSNAP_BUCKET_CONCURRENCY").is_ok_and(|v| v == "1")
}

fn run(seed: u64, steps: usize) -> Counts {
    sequential();
    let t = TempDir::new(&format!("sim-{seed}"));
    let mut rng = Rng(seed);
    let key: Arc<SecretKey> = SecretKey::generate().unwrap().into();
    let release = ReleaseOptions { keys: vec![key.clone()], ..Default::default() };
    let policy = TrustPolicy { trusted: vec![key.public()], require_signature: true, ..Default::default() };
    let b = FaultyBucket {
        inner: DirBucket::new(t.join("bucket")),
        seed,
        step: AtomicU64::new(0),
        enabled: AtomicBool::new(true),
        publishing: AtomicBool::new(false),
        history: Mutex::new(HashMap::new()),
        counts: Mutex::new(Counts::default()),
    };
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    // Releases in publication order, and the one waiting to be published.
    let mut published: Vec<ObjectId> = Vec::new();
    let mut pending: Option<ObjectId> = None;
    let mut receivers: Vec<Receiver> =
        (0..3).map(|i| Receiver { root: t.join(&format!("r{i}")), accepted: None }).collect();

    let sync = |r: &Receiver| -> Result<bucket::ReleaseUpdate> {
        std::fs::create_dir_all(&r.root).unwrap();
        let rr = ReleaseRoot::new(&r.root).with_keep_releases(2);
        let store = rr.open_store(Access::Shared, store_opts())?;
        let u = bucket::update_release(&rr, &store, &b, REF, None, Some("stable"), &policy)?;
        drop(store);
        if u.changed {
            let store = rr.open_store(Access::Exclusive, store_opts())?;
            store.gc(GcOptions { dry_run: false, keep_last: Some(2) })?;
        }
        Ok(u)
    };

    for step in 0..steps {
        b.step.store(step as u64, Ordering::SeqCst);
        match rng.below(10) {
            // Publish: a new release, or retry the one that failed.
            0..=2 => {
                let id = match pending {
                    Some(id) => id,
                    None => {
                        edit(&src, &mut rng);
                        create_snapshot(&publisher, &src, &PackOptions::default()).unwrap().0.snapshot_id()
                    }
                };
                b.publishing.store(true, Ordering::SeqCst);
                let res = bucket::publish(&publisher, &b, &id, Some("stable"), &release);
                b.publishing.store(false, Ordering::SeqCst);
                match res {
                    Ok(_) => {
                        pending = None;
                        if published.last() != Some(&id) {
                            published.push(id);
                        }
                    }
                    Err(e) => {
                        assert!(
                            matches!(
                                e.kind(),
                                ErrorKind::Transport
                                    | ErrorKind::Cancelled
                                    | ErrorKind::Integrity
                                    | ErrorKind::NotFound
                            ),
                            "step {step}: publish: {e:?}"
                        );
                        pending = Some(id);
                    }
                }
            }
            // A receiver updates.
            _ => {
                let i = rng.below(receivers.len() as u64) as usize;
                let before = receiver_current(&receivers[i]);
                match sync(&receivers[i]) {
                    Ok(u) => {
                        let at = published.iter().rposition(|p| *p == u.snapshot);
                        let at = at.unwrap_or_else(|| panic!("step {step}: r{i} took an unpublished snapshot"));
                        assert!(
                            receivers[i].accepted.is_none_or(|a| at >= a),
                            "step {step}: r{i} went back from release {:?} to {at}",
                            receivers[i].accepted
                        );
                        receivers[i].accepted = Some(at);
                        assert_eq!(receiver_current(&receivers[i]), Some(u.snapshot), "step {step}: r{i}");
                    }
                    Err(e) => {
                        assert!(
                            matches!(
                                e.kind(),
                                ErrorKind::Transport
                                    | ErrorKind::Cancelled
                                    | ErrorKind::Integrity
                                    | ErrorKind::NotFound
                                    | ErrorKind::Protocol
                                    | ErrorKind::Authentication
                            ),
                            "step {step}: r{i}: unexpected {e:?}"
                        );
                        if e.kind() == ErrorKind::Authentication {
                            assert!(e.to_string().contains("rollback"), "step {step}: r{i}: {e}");
                        }
                        assert_eq!(receiver_current(&receivers[i]), before, "step {step}: r{i} changed on failure");
                    }
                }
                // Whatever happened, the active release is complete and intact.
                if let Some(cur) = receiver_current(&receivers[i]) {
                    let dir = ReleaseRoot::new(&receivers[i].root).release_dir(&cur);
                    assert_eq!(scan_id(&dir), cur, "step {step}: r{i} serves a damaged release");
                }
            }
        }
    }

    // Faults stop: the publisher finishes, every receiver converges.
    b.enabled.store(false, Ordering::SeqCst);
    if let Some(id) = pending {
        bucket::publish(&publisher, &b, &id, Some("stable"), &release).unwrap();
        published.push(id);
    }
    if published.is_empty() {
        let id = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap().0.snapshot_id();
        bucket::publish(&publisher, &b, &id, Some("stable"), &release).unwrap();
        published.push(id);
    }
    let latest = *published.last().unwrap();
    for (i, r) in receivers.iter().enumerate() {
        sync(r).unwrap_or_else(|e| panic!("r{i} did not converge: {e}"));
        assert_eq!(receiver_current(r), Some(latest), "r{i}");
        let dir = ReleaseRoot::new(&r.root).release_dir(&latest);
        assert_eq!(scan_id(&dir), latest, "r{i}");
        let store = ReleaseRoot::new(&r.root).open_store(Access::Exclusive, store_opts()).unwrap();
        let v = store.verify_all(false).unwrap();
        assert!(v.corrupt.is_empty(), "r{i}: corrupt objects {:?}", v.corrupt);
    }
    b.counts.into_inner().unwrap()
}

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

#[test]
fn receivers_stay_consistent_under_seeded_faults() {
    let steps = env("WEBSNAP_SIM_STEPS").unwrap_or(40) as usize;
    let seeds: Vec<u64> = match env("WEBSNAP_SIM_SEED") {
        Some(s) => vec![s],
        None => (1..=env("WEBSNAP_SIM_SEEDS").unwrap_or(6)).collect(),
    };
    let mut total = Counts::default();
    for seed in seeds {
        let c = catch_unwind(AssertUnwindSafe(|| run(seed, steps))).unwrap_or_else(|_| {
            panic!("simulation failed for seed {seed}; replay with WEBSNAP_SIM_SEED={seed} WEBSNAP_SIM_STEPS={steps}")
        });
        total.transport += c.transport;
        total.corrupt += c.corrupt;
        total.truncated += c.truncated;
        total.missing += c.missing;
        total.stale += c.stale;
        total.interrupted += c.interrupted;
        total.put_failures += c.put_failures;
    }
    eprintln!("injected faults: {total:?}");
}

#[test]
fn the_fault_schedule_replays() {
    // Exact replay needs one request at a time: with parallel transfers,
    // how many requests start before a failure stops the rest depends on
    // thread scheduling, and each draws its own faults.
    if !sequential() {
        return;
    }
    let a = run(7, 25);
    let b = run(7, 25);
    assert_eq!(format!("{a:?}"), format!("{b:?}"));
}
