//! Release statements: signed claims that a channel (a bucket reference
//! such as `stable`) names a snapshot, in which order, until when and for
//! which platforms.
//!
//! A snapshot signature says *what* was built. It cannot say that a
//! snapshot is the *current* release of a channel: anyone able to write the
//! bucket could serve an older signed snapshot (a rollback), keep serving a
//! stale one (a freeze), or copy one channel's reference over another's.
//! A release statement binds the snapshot to its channel, a sequence number
//! that only grows, an issue time and an optional expiry, and is signed over
//! all of them. Receivers remember the highest sequence they accepted from a
//! trusted key for each channel and refuse anything older.
//!
//! This covers rollback, freeze and channel-substitution attacks. A
//! statement may carry several signatures; a receiver can require a
//! threshold of distinct trusted keys, and a pinned trust root
//! ([`crate::root`]) names those keys and rotates them. It is not The Update
//! Framework: there are no separate targets, snapshot and timestamp roles,
//! and no delegations.
//!
//! On first contact with a channel a receiver has no sequence to compare
//! with; [`TrustPolicy::max_age`] bounds how old a release it accepts then
//! (and always), and [`TrustPolicy::state_dir`] keeps the accepted sequences
//! outside a store that may be deleted.
//!
//! The signed message is
//! `"websnap-release-v1\0" || snapshot (32 bytes) || field...`, each field
//! encoded as a big-endian u64 or as a u64 length followed by UTF-8 bytes:
//! channel, sequence, issued, expires (0 for none), the number of platforms
//! and each platform, and min_receiver (empty for none).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::sign::{Authenticity, PublicKey, SecretKey, Signature, TrustPolicy};
use crate::{Descriptor, Error, ObjectId, Result};

const PREFIX: &[u8] = b"websnap-release-v1\0";
const MAX_PLATFORMS: usize = 32;
const MAX_SIGNATURES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// The reference this statement is for.
    pub channel: String,
    /// Grows with every publication to the channel.
    pub sequence: u64,
    /// Seconds since the Unix epoch.
    pub issued: u64,
    /// After this time (seconds since the epoch) receivers refuse the
    /// statement; the publisher re-publishes to extend it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<u64>,
    /// Platforms the release runs on (`linux-x86_64`, `macos-aarch64`,
    /// `windows-x86_64`, ... as `<os>-<arch>`). Empty means any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<String>,
    /// The oldest WebSnap receiver version (`MAJOR.MINOR.PATCH`) able to
    /// install the release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_receiver: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<Signature>,
}

/// What a publisher states about a release besides its channel and order.
#[derive(Clone, Default)]
pub struct ReleaseOptions {
    /// Sign the statement (each key adds a signature, for thresholds).
    pub keys: Vec<std::sync::Arc<SecretKey>>,
    /// How long the statement stays valid, in seconds.
    pub expires_in: Option<u64>,
    pub platforms: Vec<String>,
    pub min_receiver: Option<String>,
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// This receiver's platform, as `<os>-<arch>` (`linux-x86_64`, `macos-aarch64`).
pub fn current_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v.split('.').map(|p| p.parse::<u64>().ok());
    let r = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(r)
}

fn valid_platform(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 64
        && p.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
}

impl Release {
    fn message(&self, snapshot: &ObjectId) -> Vec<u8> {
        let mut m = Vec::with_capacity(128);
        m.extend_from_slice(PREFIX);
        m.extend_from_slice(snapshot.as_bytes());
        let text = |m: &mut Vec<u8>, s: &str| {
            m.extend_from_slice(&(s.len() as u64).to_be_bytes());
            m.extend_from_slice(s.as_bytes());
        };
        text(&mut m, &self.channel);
        m.extend_from_slice(&self.sequence.to_be_bytes());
        m.extend_from_slice(&self.issued.to_be_bytes());
        m.extend_from_slice(&self.expires.unwrap_or(0).to_be_bytes());
        m.extend_from_slice(&(self.platforms.len() as u64).to_be_bytes());
        for p in &self.platforms {
            text(&mut m, p);
        }
        text(&mut m, self.min_receiver.as_deref().unwrap_or(""));
        m
    }

    pub fn sign(&mut self, snapshot: &ObjectId, key: &SecretKey) {
        let sig = key.sign_message(&self.message(snapshot));
        self.signatures.retain(|s| s.key != sig.key);
        self.signatures.push(sig);
    }

    /// Checks the statement's form.
    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(Error::InvalidManifest(format!("release statement: {m}")));
        if crate::store::validate_ref_name(&self.channel).is_err() {
            return bad(format!("invalid channel {:?}", self.channel));
        }
        if self.platforms.len() > MAX_PLATFORMS || !self.platforms.iter().all(|p| valid_platform(p)) {
            return bad("invalid platform list".into());
        }
        if self.min_receiver.as_deref().is_some_and(|v| parse_version(v).is_none()) {
            return bad("min_receiver must be MAJOR.MINOR.PATCH".into());
        }
        if self.expires.is_some_and(|e| e <= self.issued) {
            return bad("expires before it was issued".into());
        }
        if self.signatures.len() > MAX_SIGNATURES {
            return bad("too many signatures".into());
        }
        Ok(())
    }

    /// Verifies every signature (an invalid one is an error even from an
    /// untrusted key) and reports whether a trusted key signed.
    pub fn check_signatures(&self, snapshot: &ObjectId, trusted: &[PublicKey]) -> Result<Authenticity> {
        Ok(self.tally(snapshot, trusted, 1)?.0)
    }

    /// Verifies every signature and counts the distinct trusted signers;
    /// `Trusted` when there are at least `threshold`.
    pub fn tally(&self, snapshot: &ObjectId, trusted: &[PublicKey], threshold: usize) -> Result<(Authenticity, usize)> {
        crate::sign::tally(&self.message(snapshot), &self.signatures, trusted, threshold).map_err(|e| match e {
            Error::Signature(m) => Error::Signature(format!("release statement: {m}")),
            e => e,
        })
    }

    /// Whether this receiver can install the release.
    pub fn check_compatible(&self) -> Result<()> {
        let here = current_platform();
        if !self.platforms.is_empty() && !self.platforms.iter().any(|p| *p == here || p == "any") {
            return Err(Error::Unsupported(format!(
                "release {} of channel {} is for {}; this receiver is {here}",
                self.sequence,
                self.channel,
                self.platforms.join(", ")
            )));
        }
        if let Some(min) = &self.min_receiver {
            let ours = parse_version(env!("CARGO_PKG_VERSION")).unwrap_or((0, 0, 0));
            if parse_version(min).is_some_and(|m| m > ours) {
                return Err(Error::Unsupported(format!(
                    "release {} of channel {} needs WebSnap {min} or later; this receiver is {}",
                    self.sequence,
                    self.channel,
                    env!("CARGO_PKG_VERSION")
                )));
            }
        }
        Ok(())
    }
}

/// Builds the statement for publishing `snapshot` to `channel` after
/// `previous` (the descriptor the channel named before, if any).
pub fn statement(
    snapshot: &ObjectId,
    channel: &str,
    previous: Option<&Descriptor>,
    opts: &ReleaseOptions,
) -> Result<Release> {
    statement_after(snapshot, channel, previous.and_then(|d| d.release.as_ref()).map_or(0, |r| r.sequence), opts)
}

/// Builds the statement that follows sequence `last` (0 for none).
pub fn statement_after(snapshot: &ObjectId, channel: &str, last: u64, opts: &ReleaseOptions) -> Result<Release> {
    let issued = now();
    let sequence = last.checked_add(1).ok_or_else(|| Error::LimitExceeded("release sequence overflows".into()))?;
    let mut r = Release {
        channel: channel.to_string(),
        sequence,
        issued,
        expires: opts.expires_in.map(|s| issued.saturating_add(s.max(1))),
        platforms: opts.platforms.clone(),
        min_receiver: opts.min_receiver.clone(),
        signatures: Vec::new(),
    };
    r.validate()?;
    for k in &opts.keys {
        r.sign(snapshot, k);
    }
    Ok(r)
}

/// Replaces a small state file atomically, creating its directory.
pub(crate) fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    let dir = path.parent().expect("state files have a directory");
    std::fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
    let mut rnd = [0u8; 6];
    getrandom::fill(&mut rnd).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state");
    let tmp = dir.join(format!(".{name}-{}.tmp", rnd.iter().map(|b| format!("{b:02x}")).collect::<String>()));
    let write = || -> std::io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(body)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::Io { op: "write", path: path.to_path_buf(), source: e }
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Accepted {
    sequence: u64,
    snapshot: ObjectId,
}

/// Where receiver state goes: the policy's directory, else
/// `$WEBSNAP_STATE_DIR`, else `default` (a store's `state` directory).
pub fn state_dir(policy: &TrustPolicy, default: &Path) -> PathBuf {
    policy
        .state_dir
        .clone()
        .or_else(|| std::env::var_os("WEBSNAP_STATE_DIR").filter(|v| !v.is_empty()).map(PathBuf::from))
        .unwrap_or_else(|| default.to_path_buf())
}

pub(crate) fn read_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match std::fs::read(path) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| Error::InvalidManifest(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(Error::Io { op: "read", path: path.to_path_buf(), source: e }),
    }
}

/// Reads, changes and writes back a state file while holding an exclusive
/// lock on `<file>.lock`, so processes sharing a state directory do not lose
/// each other's updates. `change` returns whether anything changed.
pub(crate) fn update_json<T, R>(path: &Path, change: impl FnOnce(&mut T) -> Result<(bool, R)>) -> Result<R>
where
    T: serde::de::DeserializeOwned + serde::Serialize + Default,
{
    let dir = path.parent().expect("state files have a directory");
    std::fs::create_dir_all(dir).map_err(Error::io("create directory", dir))?;
    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(Error::io("open", &lock_path))?;
    lock.lock().map_err(Error::io("lock", &lock_path))?;
    let mut all: T = read_json(path)?;
    let (changed, out) = change(&mut all)?;
    if changed {
        write_atomic(path, &serde_json::to_vec_pretty(&all).expect("state serializes"))?;
    }
    Ok(out)
}

/// The highest trusted release accepted per channel.
pub(crate) struct ReleaseState {
    path: PathBuf,
}

/// The last sequence a publisher wrote per bucket channel, so that a stale
/// or failed read of the reference cannot make it reuse a number.
pub(crate) struct Published {
    path: PathBuf,
}

impl Published {
    pub(crate) fn in_store(store_root: &Path) -> Published {
        Published { path: store_root.join("state").join("published.json") }
    }

    pub(crate) fn last(&self, key: &str) -> Result<u64> {
        Ok(read_json::<BTreeMap<String, u64>>(&self.path)?.get(key).copied().unwrap_or(0))
    }

    pub(crate) fn record(&self, key: &str, sequence: u64) -> Result<()> {
        update_json(&self.path, |all: &mut BTreeMap<String, u64>| {
            if all.get(key).is_some_and(|&s| s >= sequence) {
                return Ok((false, ()));
            }
            all.insert(key.to_string(), sequence);
            Ok((true, ()))
        })
    }
}

/// A trusted statement that passed admission, to record once its snapshot
/// was fetched (or activated).
#[derive(Debug)]
pub(crate) struct Admitted {
    key: String,
    accepted: Accepted,
}

impl ReleaseState {
    /// State kept in `dir` (see [`state_dir`]).
    pub(crate) fn in_dir(dir: &Path) -> ReleaseState {
        ReleaseState { path: dir.join("releases.json") }
    }

    fn load(&self) -> Result<BTreeMap<String, Accepted>> {
        read_json(&self.path)
    }

    /// Records an admitted release, keeping the highest sequence.
    pub(crate) fn record(&self, a: Option<Admitted>) -> Result<()> {
        let Some(a) = a else { return Ok(()) };
        update_json(&self.path, |all: &mut BTreeMap<String, Accepted>| {
            match all.get(&a.key) {
                Some(prev) if prev.sequence > a.accepted.sequence => return Ok((false, ())),
                Some(prev) if prev.sequence == a.accepted.sequence && prev.snapshot == a.accepted.snapshot => {
                    return Ok((false, ()));
                }
                _ => {}
            }
            all.insert(a.key, a.accepted);
            Ok((true, ()))
        })
    }

    /// Admits a descriptor read from `descriptor_key` of the source
    /// `source` (a bucket's description), after its signatures were checked
    /// against `policy`. Returns what to record on success.
    pub(crate) fn admit(
        &self,
        policy: &TrustPolicy,
        source: &str,
        descriptor_key: &str,
        d: &Descriptor,
        now: u64,
    ) -> Result<Option<Admitted>> {
        let channel = descriptor_key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json"));
        let Some(channel) = channel else {
            // A snapshot key names its content; there is no channel to order.
            return Ok(None);
        };
        let key = format!("{source}#{channel}");
        let prior = self.load()?.remove(&key);
        let Some(r) = &d.release else {
            if prior.is_some() {
                return Err(Error::Signature(format!(
                    "channel {channel} was published with signed release statements; this reference has none"
                )));
            }
            if policy.require_release {
                return Err(Error::Signature(format!("channel {channel} has no release statement")));
            }
            return Ok(None);
        };
        r.validate()?;
        if r.channel != channel {
            return Err(Error::Signature(format!(
                "the release statement is for channel {}, not {channel}; a reference was copied between channels",
                r.channel
            )));
        }
        if let Some(e) = r.expires
            && now >= e
        {
            return Err(Error::Signature(format!(
                "release {} of channel {channel} expired {} s ago; the publisher has to publish it again",
                r.sequence,
                now - e
            )));
        }
        if let Some(age) = policy.max_age
            && now > r.issued.saturating_add(age)
        {
            return Err(Error::Signature(format!(
                "release {} of channel {channel} was issued {} s ago, longer than the {age} s allowed; \
                 the publisher has to publish it again",
                r.sequence,
                now - r.issued
            )));
        }
        let t = policy.threshold();
        let (auth, n) = r.tally(&d.snapshot, &policy.trusted, t)?;
        if !matches!(auth, Authenticity::Trusted { .. }) {
            if prior.is_some() || policy.require_release {
                return Err(Error::Signature(if t > 1 {
                    format!(
                        "the release statement of channel {channel} has {n} of the {t} trusted signatures it requires"
                    )
                } else {
                    format!("the release statement of channel {channel} is not signed by a trusted key")
                }));
            }
            r.check_compatible()?;
            return Ok(None);
        }
        if let Some(p) = &prior {
            if r.sequence < p.sequence && !policy.allow_downgrade {
                return Err(Error::Signature(format!(
                    "channel {channel} names release {}, older than release {} already accepted; \
                     refusing a rollback (allow an intended downgrade explicitly)",
                    r.sequence, p.sequence
                )));
            }
            if r.sequence == p.sequence && d.snapshot != p.snapshot {
                return Err(Error::Signature(format!(
                    "release {} of channel {channel} names {}, but {} was accepted under the same number",
                    r.sequence, d.snapshot, p.snapshot
                )));
            }
        }
        r.check_compatible()?;
        Ok(Some(Admitted { key, accepted: Accepted { sequence: r.sequence, snapshot: d.snapshot } }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(snapshot: ObjectId, release: Option<Release>) -> Descriptor {
        Descriptor {
            format: crate::descriptor::DESCRIPTOR_FORMAT.into(),
            snapshot,
            manifest: snapshot,
            size: 0,
            files: 0,
            requires: vec![],
            runtime: Default::default(),
            signatures: vec![],
            release,
        }
    }

    #[test]
    fn statements_bind_every_field() {
        let k = SecretKey::generate().unwrap();
        let id = ObjectId::blob(b"a");
        let mut r =
            statement(&id, "stable", None, &ReleaseOptions { keys: vec![k.into()], ..Default::default() }).unwrap();
        let trusted = [PublicKey::parse(&r.signatures[0].key).unwrap()];
        assert!(matches!(r.check_signatures(&id, &trusted).unwrap(), Authenticity::Trusted { .. }));
        assert!(r.check_signatures(&ObjectId::blob(b"b"), &trusted).is_err());
        for change in 0..5 {
            let mut t = r.clone();
            match change {
                0 => t.channel = "beta".into(),
                1 => t.sequence += 1,
                2 => t.expires = Some(t.issued + 10),
                3 => t.platforms = vec!["linux-x86_64".into()],
                _ => t.min_receiver = Some("9.0.0".into()),
            }
            assert!(t.check_signatures(&id, &trusted).is_err(), "field {change} is not covered");
        }
        r.platforms = vec!["Linux x86".into()];
        assert!(r.validate().is_err());
    }

    #[test]
    fn detached_descriptors_get_the_release_checks_a_bucket_would() {
        use crate::root::{Role, Root};
        let k: std::sync::Arc<SecretKey> = SecretKey::generate().unwrap().into();
        let a = ObjectId::blob(b"a");
        let opts = ReleaseOptions { keys: vec![k.clone()], ..Default::default() };
        let good = desc(a, Some(statement(&a, "stable", None, &opts).unwrap()));
        let keyed = TrustPolicy { trusted: vec![k.public()], require_release: true, ..Default::default() };
        assert!(keyed.enforce_detached(&good).is_ok());

        // Required but absent, or signed by someone else.
        let mut unsigned = desc(a, None);
        unsigned.signatures.push(k.sign(&a));
        assert!(keyed.enforce_detached(&unsigned).unwrap_err().to_string().contains("no release statement"));
        assert!(keyed.enforce_descriptor(&unsigned).is_ok(), "the bucket path checks this in admit");

        // Expired, or older than max_age: re-signed so only the dates differ.
        let mut stale = good.release.clone().unwrap();
        stale.issued -= 7200;
        stale.expires = Some(stale.issued + 60);
        stale.signatures.clear();
        stale.sign(&a, &k);
        let stale = desc(a, Some(stale));
        assert!(keyed.enforce_detached(&stale).unwrap_err().to_string().contains("expired"));
        let mut old = good.release.clone().unwrap();
        old.issued -= 7200;
        old.signatures.clear();
        old.sign(&a, &k);
        let old = desc(a, Some(old));
        let fresh = TrustPolicy { max_age: Some(3600), ..keyed.clone() };
        assert!(fresh.enforce_detached(&old).unwrap_err().to_string().contains("longer than"));
        assert!(keyed.enforce_detached(&old).is_ok());

        // A pinned root: its release role decides, for detached checks and
        // plain snapshot signatures alike, and it must not have expired.
        let rk = SecretKey::generate().unwrap();
        let mut root = Root::new(1, None, Role::new(&[rk.public()], 1), Role::new(&[k.public()], 1));
        root.sign(&rk).unwrap();
        let rooted = TrustPolicy { root: Some(root.clone().into()), ..Default::default() };
        assert!(rooted.enforce_detached(&good).is_ok());
        assert!(rooted.enforce(&a, &[k.sign(&a)]).is_ok());
        assert!(rooted.enforce(&a, &[rk.sign(&a)]).is_err());
        let mut expired = Root::new(1, Some(10), Role::new(&[rk.public()], 1), Role::new(&[k.public()], 1));
        expired.sign(&rk).unwrap();
        let rooted = TrustPolicy { root: Some(expired.into()), ..Default::default() };
        assert!(rooted.enforce_detached(&good).unwrap_err().to_string().contains("expired"));
    }

    #[test]
    fn admission_refuses_rollback_freeze_and_substitution() {
        let dir = std::env::temp_dir().join(format!("websnap-release-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = ReleaseState::in_dir(&dir.join("state"));
        let k: std::sync::Arc<SecretKey> = SecretKey::generate().unwrap().into();
        let policy = TrustPolicy { trusted: vec![k.public()], require_signature: true, ..Default::default() };
        let opts = ReleaseOptions { keys: vec![k.clone()], expires_in: Some(3600), ..Default::default() };
        let (a, b) = (ObjectId::blob(b"a"), ObjectId::blob(b"b"));
        let r1 = statement(&a, "stable", None, &opts).unwrap();
        let d1 = desc(a, Some(r1));
        let r2 = statement(&b, "stable", Some(&d1), &opts).unwrap();
        assert_eq!(r2.sequence, 2);
        let d2 = desc(b, Some(r2.clone()));
        let key = "refs/stable.snap.json";
        let t = now();

        state.record(state.admit(&policy, "s3://b", key, &d1, t).unwrap()).unwrap();
        state.record(state.admit(&policy, "s3://b", key, &d2, t).unwrap()).unwrap();
        // Rollback to 1, unless a downgrade is intended.
        assert!(state.admit(&policy, "s3://b", key, &d1, t).unwrap_err().to_string().contains("rollback"));
        let lax = TrustPolicy { allow_downgrade: true, ..policy.clone() };
        assert!(state.admit(&lax, "s3://b", key, &d1, t).is_ok());
        // Another bucket's channel is tracked separately.
        assert!(state.admit(&policy, "s3://other", key, &d1, t).is_ok());
        // Freeze: an expired statement.
        assert!(state.admit(&policy, "s3://b", key, &d2, t + 7200).unwrap_err().to_string().contains("expired"));
        // Substitution: stable's statement served as beta.
        assert!(
            state.admit(&policy, "s3://b", "refs/beta.snap.json", &d2, t).unwrap_err().to_string().contains("copied")
        );
        // Stripping the statement once the channel had one.
        assert!(state.admit(&policy, "s3://b", key, &desc(b, None), t).is_err());
        // Same number, different snapshot.
        let mut forged = r2.clone();
        forged.signatures.clear();
        forged.sign(&a, &k);
        assert!(
            state
                .admit(&policy, "s3://b", key, &desc(a, Some(forged)), t)
                .unwrap_err()
                .to_string()
                .contains("same number")
        );
        // Platform mismatch is refused before any transfer.
        let other = ReleaseOptions { platforms: vec!["plan9-mips".into()], ..opts.clone() };
        let r3 = statement(&a, "stable", Some(&d2), &other).unwrap();
        assert_eq!(
            state.admit(&policy, "s3://b", key, &desc(a, Some(r3)), t).unwrap_err().kind(),
            crate::ErrorKind::Unsupported
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_updates_to_one_state_file_are_all_kept() {
        let dir = std::env::temp_dir().join(format!("websnap-state-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("published.json");
        std::thread::scope(|s| {
            for i in 0..16 {
                let p = Published { path: path.clone() };
                s.spawn(move || {
                    for seq in 1..=10 {
                        p.record(&format!("channel-{i}"), seq).unwrap();
                    }
                });
            }
        });
        let all: BTreeMap<String, u64> = read_json(&path).unwrap();
        assert_eq!(all.len(), 16, "{all:?}");
        assert!(all.values().all(|&s| s == 10), "{all:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
