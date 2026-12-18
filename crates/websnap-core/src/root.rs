//! Trust roots: who may sign releases, how many of them must agree, and how
//! that changes over time.
//!
//! A root document names two roles, each a set of Ed25519 keys and a
//! threshold:
//!
//! - `root` signs root documents, and so decides every key;
//! - `release` signs release statements (and snapshots): a statement is
//!   trusted when `threshold` distinct release keys signed it.
//!
//! Roots are versioned. A receiver pins one root (out of band, like a
//! certificate) and follows rotations published in the bucket as
//! `roots/<version>.root.json`: version N+1 is accepted only when a
//! threshold of version N's root keys *and* a threshold of its own root keys
//! signed it. A root past its expiry is refused, so a receiver cannot be
//! held on a root whose keys were rotated away. Compromised release keys are
//! revoked by publishing a root without them; compromised root keys below
//! the threshold cannot sign anything on their own.
//!
//! The signed message is `"websnap-root-v1\0" || u64(version) ||
//! u64(expires or 0)` followed, for the `root` then the `release` role, by
//! `u64(threshold) || u64(number of keys) || keys`, each key its 32 raw bytes
//! in ascending order (`u64` is 8 bytes big-endian).
//!
//! Like release statements, this borrows The Update Framework's root
//! rotation and thresholds but is not TUF: there are two roles, no
//! delegations and no separate snapshot or timestamp roles.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::sign::{PublicKey, SecretKey, Signature};
use crate::{Error, Result};

pub const ROOT_FORMAT: &str = "websnap-root/1";
const PREFIX: &[u8] = b"websnap-root-v1\0";
const MAX_KEYS: usize = 64;
/// Rotations a receiver follows in one read, a bound on a hostile bucket.
pub const MAX_ROTATIONS: u64 = 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Role {
    /// `ed25519:<hex>` public keys.
    pub keys: Vec<String>,
    /// Distinct keys that must sign.
    pub threshold: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roles {
    pub root: Role,
    pub release: Role,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Root {
    pub format: String,
    pub version: u64,
    /// Seconds since the Unix epoch after which the root is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<u64>,
    pub roles: Roles,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<Signature>,
}

impl Role {
    pub fn new(keys: &[PublicKey], threshold: u32) -> Role {
        let mut keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        keys.sort();
        keys.dedup();
        Role { keys, threshold }
    }

    /// The role's keys, parsed and in ascending byte order.
    pub fn public_keys(&self) -> Result<Vec<PublicKey>> {
        let mut keys = self.keys.iter().map(|k| PublicKey::parse(k)).collect::<Result<Vec<_>>>()?;
        keys.sort_by_key(|k| *k.as_bytes());
        Ok(keys)
    }

    fn validate(&self, name: &str) -> Result<()> {
        let bad = |m: String| Err(Error::InvalidManifest(format!("trust root: {name} role: {m}")));
        let keys = self.public_keys()?;
        let distinct: BTreeSet<[u8; 32]> = keys.iter().map(|k| *k.as_bytes()).collect();
        if distinct.len() != keys.len() {
            return bad("a key is listed twice".into());
        }
        if keys.is_empty() || keys.len() > MAX_KEYS {
            return bad(format!("needs 1 to {MAX_KEYS} keys"));
        }
        if self.threshold == 0 || self.threshold as usize > keys.len() {
            return bad(format!("threshold {} must be between 1 and {}", self.threshold, keys.len()));
        }
        Ok(())
    }

    /// Counts the distinct keys of this role with a valid signature over
    /// `msg`. Any invalid signature is an error, whoever made it.
    pub(crate) fn signers(&self, msg: &[u8], sigs: &[Signature]) -> Result<usize> {
        let keys = self.public_keys()?;
        let mut seen = BTreeSet::new();
        for s in sigs {
            let key = PublicKey::parse(&s.key).map_err(|_| Error::Signature("malformed signer key".into()))?;
            key.verify_message(msg, s).map_err(|_| Error::Signature(format!("invalid signature by {key}")))?;
            if keys.contains(&key) {
                seen.insert(*key.as_bytes());
            }
        }
        Ok(seen.len())
    }
}

impl Root {
    pub fn new(version: u64, expires: Option<u64>, root: Role, release: Role) -> Root {
        Root { format: ROOT_FORMAT.into(), version, expires, roles: Roles { root, release }, signatures: Vec::new() }
    }

    pub fn message(&self) -> Result<Vec<u8>> {
        let mut m = Vec::with_capacity(256);
        m.extend_from_slice(PREFIX);
        m.extend_from_slice(&self.version.to_be_bytes());
        m.extend_from_slice(&self.expires.unwrap_or(0).to_be_bytes());
        for role in [&self.roles.root, &self.roles.release] {
            let keys = role.public_keys()?;
            m.extend_from_slice(&(role.threshold as u64).to_be_bytes());
            m.extend_from_slice(&(keys.len() as u64).to_be_bytes());
            for k in keys {
                m.extend_from_slice(k.as_bytes());
            }
        }
        Ok(m)
    }

    pub fn sign(&mut self, key: &SecretKey) -> Result<()> {
        let sig = key.sign_message(&self.message()?);
        self.signatures.retain(|s| s.key != sig.key);
        self.signatures.push(sig);
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        if self.format != ROOT_FORMAT {
            return Err(Error::Unsupported(format!("trust root format {:?}", self.format)));
        }
        if self.version == 0 {
            return Err(Error::InvalidManifest("trust root: versions start at 1".into()));
        }
        if self.signatures.len() > 2 * MAX_KEYS {
            return Err(Error::LimitExceeded("trust root: too many signatures".into()));
        }
        self.roles.root.validate("root")?;
        self.roles.release.validate("release")
    }

    /// Checks that a threshold of this root's own root keys signed it.
    pub fn verify_self(&self) -> Result<()> {
        self.validate()?;
        let n = self.roles.root.signers(&self.message()?, &self.signatures)?;
        if n < self.roles.root.threshold as usize {
            return Err(Error::Signature(format!(
                "trust root version {} has {n} of the {} root signatures it requires",
                self.version, self.roles.root.threshold
            )));
        }
        Ok(())
    }

    /// Checks that `next` may replace this root: it is the next version,
    /// valid, and signed by a threshold of this root's root keys and of its
    /// own.
    pub fn verify_successor(&self, next: &Root) -> Result<()> {
        if next.version != self.version + 1 {
            return Err(Error::Signature(format!(
                "trust root version {} cannot follow version {}",
                next.version, self.version
            )));
        }
        next.verify_self()?;
        let n = self.roles.root.signers(&next.message()?, &next.signatures)?;
        if n < self.roles.root.threshold as usize {
            return Err(Error::Signature(format!(
                "trust root version {} has {n} of the {} signatures by version {}'s root keys it requires",
                next.version, self.roles.root.threshold, self.version
            )));
        }
        Ok(())
    }

    pub fn check_expiry(&self, now: u64) -> Result<()> {
        match self.expires {
            Some(e) if now >= e => Err(Error::Signature(format!(
                "trust root version {} expired {} s ago; the publisher has to publish a new one",
                self.version,
                now - e
            ))),
            _ => Ok(()),
        }
    }

    /// The keys trusted to sign releases.
    pub fn release_keys(&self) -> Result<Vec<PublicKey>> {
        self.roles.release.public_keys()
    }

    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("root serializes");
        s.push('\n');
        s
    }

    pub fn from_json(bytes: &[u8]) -> Result<Root> {
        if bytes.len() > 1 << 20 {
            return Err(Error::LimitExceeded("trust root larger than 1 MiB".into()));
        }
        let r: Root = serde_json::from_slice(bytes).map_err(|e| Error::InvalidManifest(format!("trust root: {e}")))?;
        r.validate()?;
        Ok(r)
    }

    pub fn load(path: &std::path::Path) -> Result<Root> {
        Root::from_json(&std::fs::read(path).map_err(Error::io("read", path))?)
    }

    /// An identity of the signed content, for telling roots apart.
    pub fn digest(&self) -> Result<String> {
        Ok(blake3::hash(&self.message()?).to_hex().to_string())
    }

    /// The bucket key of a root version.
    pub fn key(version: u64) -> String {
        format!("roots/{version}.root.json")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Followed {
    /// Digest of the pinned root the chain started from.
    anchor: String,
    /// The newest root reached from it.
    root: Root,
}

/// Follows the rotations a bucket publishes from `pinned` to its newest
/// root, resuming from the newest one already verified for this bucket and
/// pinned root (kept in `<state_dir>/roots.json`), and fails if that root
/// has expired. Returns the root whose release role is to be trusted.
#[cfg(feature = "http")]
pub(crate) fn follow(
    bucket: &dyn crate::bucket::Bucket,
    pinned: &Root,
    state_dir: &std::path::Path,
    now: u64,
) -> Result<Root> {
    use std::collections::BTreeMap;
    pinned.verify_self()?;
    let path = state_dir.join("roots.json");
    let source = bucket.describe();
    let anchor = pinned.digest()?;
    let known: BTreeMap<String, Followed> = crate::release::read_json(&path)?;
    let start = match known.get(&source) {
        Some(f) if f.anchor == anchor && f.root.version >= pinned.version => {
            f.root.verify_self()?;
            f.root.clone()
        }
        _ => pinned.clone(),
    };
    let mut cur = start.clone();
    for _ in 0..MAX_ROTATIONS {
        let Some(body) = bucket.get(&Root::key(cur.version + 1), 1 << 20)? else { break };
        let next = Root::from_json(&body)?;
        cur.verify_successor(&next)?;
        cur = next;
    }
    // Recorded under the state lock, never over a newer root another
    // process recorded meanwhile.
    crate::release::update_json(&path, |all: &mut BTreeMap<String, Followed>| {
        let newer = all.get(&source).is_some_and(|f| f.anchor == anchor && f.root.version >= cur.version);
        if newer {
            return Ok((false, ()));
        }
        all.insert(source.clone(), Followed { anchor, root: cur.clone() });
        Ok((true, ()))
    })?;
    cur.check_expiry(now)?;
    Ok(cur)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(n: usize) -> Vec<SecretKey> {
        (0..n).map(|_| SecretKey::generate().unwrap()).collect()
    }

    fn pubs(k: &[SecretKey]) -> Vec<PublicKey> {
        k.iter().map(|k| k.public()).collect()
    }

    #[test]
    fn thresholds_and_rotation() {
        let (root_keys, release_keys) = (keys(3), keys(2));
        let mut v1 = Root::new(1, None, Role::new(&pubs(&root_keys), 2), Role::new(&pubs(&release_keys), 1));
        v1.sign(&root_keys[0]).unwrap();
        assert!(v1.verify_self().is_err(), "one of two required root signatures");
        v1.sign(&root_keys[2]).unwrap();
        v1.verify_self().unwrap();
        let back = Root::from_json(v1.to_json().as_bytes()).unwrap();
        back.verify_self().unwrap();

        // Rotate: drop root key 0 and a release key.
        let new_root = keys(1);
        let mut root2 = pubs(&root_keys[1..]);
        root2.extend(pubs(&new_root));
        let mut v2 = Root::new(2, None, Role::new(&root2, 2), Role::new(&pubs(&release_keys[1..]), 1));
        v2.sign(&root_keys[1]).unwrap();
        v2.sign(&new_root[0]).unwrap();
        // Signed by a threshold of the new root keys, but only one old key.
        assert!(v1.verify_successor(&v2).is_err());
        v2.sign(&root_keys[2]).unwrap();
        v1.verify_successor(&v2).unwrap();
        // Versions must follow each other.
        let mut v3 = v2.clone();
        v3.version = 4;
        assert!(v2.verify_successor(&v3).is_err());

        // A changed field invalidates every signature.
        let mut forged = v2.clone();
        forged.roles.release.threshold = 1;
        forged.roles.release = Role::new(&pubs(&keys(1)), 1);
        assert!(forged.verify_self().is_err());

        let mut bad = v1.clone();
        bad.roles.release.threshold = 3;
        assert!(bad.validate().is_err());
        assert!(v1.check_expiry(0).is_ok());
        let mut old = v1;
        old.expires = Some(10);
        assert!(old.check_expiry(11).is_err());
    }
}
