//! Ed25519 snapshot signatures.
//!
//! A signature covers the domain-separated message
//! `"websnap-signature-v1\0" || snapshot_id` (32 raw bytes). The snapshot
//! identity commits to the complete logical tree, so a valid signature
//! authenticates every path, mode, link target and content byte.

use std::fs;
use std::path::Path;
use zeroize::Zeroizing;

use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{Error, ObjectId, Result};

const MESSAGE_PREFIX: &[u8] = b"websnap-signature-v1\0";
pub(crate) const SECRET_PREFIX: &str = "websnap-ed25519-secret:";
const PUBLIC_PREFIX: &str = "ed25519:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signature {
    /// Public key of the signer, `ed25519:<64 hex>`.
    pub key: String,
    /// Signature bytes, 128 hex digits.
    pub sig: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PublicKey(VerifyingKey);

pub struct SecretKey(SigningKey);

fn message(snapshot: &ObjectId) -> Vec<u8> {
    [MESSAGE_PREFIX, snapshot.as_bytes()].concat()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != N * 2 || !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; N];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

impl PublicKey {
    pub fn parse(s: &str) -> Result<PublicKey> {
        let bytes = s
            .trim()
            .strip_prefix(PUBLIC_PREFIX)
            .and_then(unhex::<32>)
            .ok_or_else(|| Error::InvalidArgument("public key must be ed25519:<64 hex digits>".into()))?;
        VerifyingKey::from_bytes(&bytes)
            .map(PublicKey)
            .map_err(|_| Error::InvalidArgument("public key is not a valid Ed25519 point".into()))
    }

    pub fn load(path: &Path) -> Result<PublicKey> {
        Self::parse(&fs::read_to_string(path).map_err(Error::io("read", path))?)
    }

    /// Parses `ed25519:<hex>` or reads a file containing it.
    pub fn from_spec(spec: &str) -> Result<PublicKey> {
        if Path::new(spec).is_file() { PublicKey::load(Path::new(spec)) } else { PublicKey::parse(spec) }
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        self.0.as_bytes()
    }

    pub fn verify(&self, snapshot: &ObjectId, sig: &Signature) -> Result<()> {
        self.verify_message(&message(snapshot), sig)
            .map_err(|_| Error::Signature(format!("invalid signature by {self} for snapshot {snapshot}")))
    }

    /// Verifies a signature over a domain-separated message.
    pub(crate) fn verify_message(&self, msg: &[u8], sig: &Signature) -> Result<()> {
        if PublicKey::parse(&sig.key)? != *self {
            return Err(Error::Signature("signature was made by a different key".into()));
        }
        let bytes = unhex::<64>(&sig.sig).ok_or_else(|| Error::Signature("malformed signature".into()))?;
        self.0
            .verify_strict(msg, &ed25519_dalek::Signature::from_bytes(&bytes))
            .map_err(|_| Error::Signature(format!("invalid signature by {self}")))
    }
}

impl std::fmt::Display for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{PUBLIC_PREFIX}{}", hex(self.0.as_bytes()))
    }
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self}")
    }
}

impl SecretKey {
    pub fn generate() -> Result<SecretKey> {
        let mut seed = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut *seed).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
        Ok(SecretKey(SigningKey::from_bytes(&seed)))
    }

    pub fn public(&self) -> PublicKey {
        PublicKey(self.0.verifying_key())
    }

    pub fn sign(&self, snapshot: &ObjectId) -> Signature {
        self.sign_message(&message(snapshot))
    }

    /// Signs a domain-separated message.
    pub(crate) fn sign_message(&self, msg: &[u8]) -> Signature {
        Signature { key: self.public().to_string(), sig: hex(&self.0.sign(msg).to_bytes()) }
    }

    /// Serialized form. Treat as secret; it is wiped from memory when dropped.
    pub fn to_secret_string(&self) -> Zeroizing<String> {
        let seed = Zeroizing::new(self.0.to_bytes());
        let digits = Zeroizing::new(hex(&*seed));
        Zeroizing::new(format!("{SECRET_PREFIX}{}\n", *digits))
    }

    pub fn parse(s: &str) -> Result<SecretKey> {
        let seed = Zeroizing::new(
            s.trim()
                .strip_prefix(SECRET_PREFIX)
                .and_then(unhex::<32>)
                .ok_or_else(|| Error::InvalidArgument("not a WebSnap secret key".into()))?,
        );
        Ok(SecretKey(SigningKey::from_bytes(&seed)))
    }

    pub fn load(path: &Path) -> Result<SecretKey> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(path).map_err(Error::io("read", path))?;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(Error::InvalidArgument(format!(
                    "secret key {} is accessible by other users; run chmod 600 on it",
                    path.display()
                )));
            }
        }
        Self::parse(&Zeroizing::new(fs::read_to_string(path).map_err(Error::io("read", path))?))
    }

    /// Writes the key to a new file readable only by the owner.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(path).map_err(Error::io("create", path))?;
        f.write_all(self.to_secret_string().as_bytes()).and_then(|_| f.sync_all()).map_err(Error::io("write", path))
    }
}

/// Outcome of checking a snapshot's signatures against a trust policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Authenticity {
    /// No signatures present.
    Unsigned,
    /// Valid signatures exist, but none from a trusted key.
    SignedUntrusted,
    /// Signed by one of the configured trusted keys.
    Trusted { key: String },
}

/// Checks signatures. Every present signature must be cryptographically valid;
/// a malformed or invalid signature is an error even when untrusted.
pub fn check(snapshot: &ObjectId, sigs: &[Signature], trusted: &[PublicKey]) -> Result<Authenticity> {
    Ok(tally(&message(snapshot), sigs, trusted, 1)?.0)
}

/// Verifies every signature over `msg` (an invalid one is an error, whoever
/// made it) and counts the distinct trusted keys among the signers. The
/// result is `Trusted` when at least `threshold` of them signed.
pub(crate) fn tally(
    msg: &[u8],
    sigs: &[Signature],
    trusted: &[PublicKey],
    threshold: usize,
) -> Result<(Authenticity, usize)> {
    let mut signers: Vec<PublicKey> = Vec::new();
    for s in sigs {
        let key = PublicKey::parse(&s.key).map_err(|_| Error::Signature("malformed signer key".into()))?;
        key.verify_message(msg, s)?;
        if trusted.contains(&key) && !signers.contains(&key) {
            signers.push(key);
        }
    }
    let auth = match signers.first() {
        Some(k) if signers.len() >= threshold.max(1) => Authenticity::Trusted { key: k.to_string() },
        _ if sigs.is_empty() => Authenticity::Unsigned,
        _ => Authenticity::SignedUntrusted,
    };
    Ok((auth, signers.len()))
}

fn shortfall(what: &str, n: usize, threshold: usize, auth: &Authenticity) -> Error {
    Error::Signature(match (auth, threshold) {
        (Authenticity::Unsigned, _) => format!("{what} is not signed"),
        (_, 1) => format!("{what} is not signed by a trusted key"),
        _ => format!("{what} is signed by {n} of the {threshold} trusted keys it requires"),
    })
}

/// Which signers a consumer trusts and whether a trusted signature is
/// required. Naming any trusted key implies the requirement.
#[derive(Debug, Clone, Default)]
pub struct TrustPolicy {
    pub trusted: Vec<PublicKey>,
    pub require_signature: bool,
    /// Refuse a reference whose release statement is not signed by a
    /// trusted key. A channel once seen with such a statement requires one
    /// from then on, whatever this says.
    pub require_release: bool,
    /// Accept a release statement older than one already accepted for the
    /// same channel (an intended downgrade).
    pub allow_downgrade: bool,
    /// Distinct trusted keys that must sign (0 or 1: one). Taken from the
    /// trust root's release role when one is pinned.
    pub threshold: usize,
    /// A pinned trust root. Its release role replaces `trusted` and
    /// `threshold`, and release statements become required; rotations
    /// published in the bucket are followed (see [`crate::root`]).
    pub root: Option<std::sync::Arc<crate::root::Root>>,
    /// Refuse a release statement issued longer ago than this many seconds,
    /// which bounds how old a release a receiver can be given when it has no
    /// record of the channel yet.
    pub max_age: Option<u64>,
    /// Where receiver state (accepted releases, followed roots) is kept.
    /// Default: `$WEBSNAP_STATE_DIR`, else the store's `state` directory.
    pub state_dir: Option<std::path::PathBuf>,
}

impl TrustPolicy {
    /// Builds a policy from keys given as `ed25519:<hex>` or as paths to
    /// files containing one.
    pub fn from_specs(keys: &[String], require_signature: bool) -> Result<TrustPolicy> {
        let trusted = keys.iter().map(|k| PublicKey::from_spec(k)).collect::<Result<_>>()?;
        Ok(TrustPolicy { trusted, require_signature, ..Default::default() })
    }

    pub fn required(&self) -> bool {
        self.require_signature || !self.trusted.is_empty() || self.root.is_some()
    }

    pub fn threshold(&self) -> usize {
        self.threshold.max(1)
    }

    /// This policy with `root`'s release role as the trusted keys and
    /// threshold, and release statements required.
    pub fn under_root(&self, root: &crate::root::Root) -> Result<TrustPolicy> {
        Ok(TrustPolicy {
            trusted: root.release_keys()?,
            threshold: root.roles.release.threshold as usize,
            require_signature: true,
            require_release: true,
            root: None,
            ..self.clone()
        })
    }

    /// Pins the trust root in a file.
    pub fn with_root_file(mut self, path: &Path) -> Result<TrustPolicy> {
        let root = crate::root::Root::load(path)?;
        root.verify_self()?;
        self.root = Some(std::sync::Arc::new(root));
        Ok(self)
    }

    /// Checks a descriptor's snapshot signatures and its release statement's
    /// signatures, and fails if the policy is not met. A trusted release
    /// signature authenticates the snapshot too, since the statement covers
    /// the snapshot identity.
    ///
    /// With a pinned root and no bucket to follow its rotations from, the
    /// pinned root's release role decides.
    pub fn enforce_descriptor(&self, d: &crate::Descriptor) -> Result<Authenticity> {
        if let Some(root) = &self.root {
            return self.under_root(root)?.enforce_descriptor(d);
        }
        let t = self.threshold();
        let (mut auth, mut n) = tally(&message(&d.snapshot), &d.signatures, &self.trusted, t)?;
        if let Some(r) = &d.release {
            let (ra, rn) = r.tally(&d.snapshot, &self.trusted, t)?;
            match ra {
                Authenticity::Trusted { .. } => (auth, n) = (ra, rn),
                Authenticity::SignedUntrusted if auth == Authenticity::Unsigned => (auth, n) = (ra, rn),
                _ => n = n.max(rn),
            }
        }
        if self.required() && !matches!(auth, Authenticity::Trusted { .. }) {
            return Err(shortfall("snapshot", n, t, &auth));
        }
        Ok(auth)
    }

    /// Like [`Self::enforce_descriptor`], for a descriptor that arrived
    /// without a bucket to follow root rotations or keep receiver state in,
    /// such as one inside a bundle. The pinned root must not have expired,
    /// and a release statement that the policy requires, or that trusted
    /// keys signed, must be well formed, unexpired, within `max_age` and
    /// meant for this receiver. With no record of the channel, a rollback
    /// to an older release cannot be refused here.
    pub fn enforce_detached(&self, d: &crate::Descriptor) -> Result<Authenticity> {
        let now = crate::release::now();
        if let Some(root) = &self.root {
            root.check_expiry(now)?;
            return self.under_root(root)?.enforce_detached(d);
        }
        let auth = self.enforce_descriptor(d)?;
        let Some(r) = &d.release else {
            if self.require_release {
                return Err(Error::Signature("the snapshot has no release statement".into()));
            }
            return Ok(auth);
        };
        let (ra, n) = r.tally(&d.snapshot, &self.trusted, self.threshold())?;
        if !matches!(ra, Authenticity::Trusted { .. }) {
            if self.require_release {
                return Err(shortfall("release statement", n, self.threshold(), &ra));
            }
            return Ok(auth);
        }
        r.validate()?;
        if let Some(e) = r.expires
            && now >= e
        {
            return Err(Error::Signature(format!(
                "release {} of channel {} expired {} s ago; the publisher has to publish it again",
                r.sequence,
                r.channel,
                now - e
            )));
        }
        if let Some(age) = self.max_age
            && now > r.issued.saturating_add(age)
        {
            return Err(Error::Signature(format!(
                "release {} of channel {} was issued {} s ago, longer than the {age} s allowed; \
                 the publisher has to publish it again",
                r.sequence,
                r.channel,
                now - r.issued
            )));
        }
        r.check_compatible()?;
        Ok(auth)
    }

    /// Checks a snapshot's signatures and fails if the policy is not met.
    /// With a pinned root, its release role decides.
    pub fn enforce(&self, snapshot: &ObjectId, sigs: &[Signature]) -> Result<Authenticity> {
        if let Some(root) = &self.root {
            return self.under_root(root)?.enforce(snapshot, sigs);
        }
        let t = self.threshold();
        let (auth, n) = tally(&message(snapshot), sigs, &self.trusted, t)?;
        if self.required() && !matches!(auth, Authenticity::Trusted { .. }) {
            return Err(shortfall("snapshot", n, t, &auth));
        }
        Ok(auth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify() {
        let k = SecretKey::generate().unwrap();
        let id = ObjectId::blob(b"snapshot");
        let sig = k.sign(&id);
        assert!(k.public().verify(&id, &sig).is_ok());
        assert!(k.public().verify(&ObjectId::blob(b"other"), &sig).is_err());
        assert_eq!(
            check(&id, std::slice::from_ref(&sig), &[k.public()]).unwrap(),
            Authenticity::Trusted { key: k.public().to_string() }
        );
        let other = SecretKey::generate().unwrap();
        assert_eq!(check(&id, std::slice::from_ref(&sig), &[other.public()]).unwrap(), Authenticity::SignedUntrusted);
        let mut bad = sig;
        bad.sig.replace_range(0..2, if &bad.sig[0..2] == "00" { "01" } else { "00" });
        assert!(check(&id, &[bad], &[]).is_err());
    }

    #[test]
    fn key_serialization() {
        let k = SecretKey::generate().unwrap();
        let back = SecretKey::parse(&k.to_secret_string()).unwrap();
        assert_eq!(back.public(), k.public());
        assert_eq!(PublicKey::parse(&k.public().to_string()).unwrap(), k.public());
        assert!(PublicKey::parse("ed25519:zz").is_err());
    }
}
