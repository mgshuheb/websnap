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
const SECRET_PREFIX: &str = "websnap-ed25519-secret:";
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
    let mut result = if sigs.is_empty() { Authenticity::Unsigned } else { Authenticity::SignedUntrusted };
    for s in sigs {
        let key = PublicKey::parse(&s.key).map_err(|_| Error::Signature("malformed signer key".into()))?;
        key.verify(snapshot, s)?;
        if trusted.contains(&key) {
            result = Authenticity::Trusted { key: key.to_string() };
        }
    }
    Ok(result)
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
}

impl TrustPolicy {
    /// Builds a policy from keys given as `ed25519:<hex>` or as paths to
    /// files containing one.
    pub fn from_specs(keys: &[String], require_signature: bool) -> Result<TrustPolicy> {
        let trusted = keys
            .iter()
            .map(|k| if Path::new(k).is_file() { PublicKey::load(Path::new(k)) } else { PublicKey::parse(k) })
            .collect::<Result<_>>()?;
        Ok(TrustPolicy { trusted, require_signature, ..Default::default() })
    }

    pub fn required(&self) -> bool {
        self.require_signature || !self.trusted.is_empty()
    }

    /// Checks a descriptor's snapshot signatures and its release statement's
    /// signatures, and fails if the policy is not met. A trusted release
    /// signature authenticates the snapshot too, since the statement covers
    /// the snapshot identity.
    pub fn enforce_descriptor(&self, d: &crate::Descriptor) -> Result<Authenticity> {
        let mut auth = check(&d.snapshot, &d.signatures, &self.trusted)?;
        if let Some(r) = &d.release {
            match r.check_signatures(&d.snapshot, &self.trusted)? {
                a @ Authenticity::Trusted { .. } => auth = a,
                Authenticity::SignedUntrusted if auth == Authenticity::Unsigned => auth = Authenticity::SignedUntrusted,
                _ => {}
            }
        }
        if self.required() && !matches!(auth, Authenticity::Trusted { .. }) {
            return Err(Error::Signature(match auth {
                Authenticity::Unsigned => "snapshot is not signed".into(),
                _ => "snapshot is not signed by a trusted key".into(),
            }));
        }
        Ok(auth)
    }

    /// Checks a snapshot's signatures and fails if the policy is not met.
    pub fn enforce(&self, snapshot: &ObjectId, sigs: &[Signature]) -> Result<Authenticity> {
        let auth = check(snapshot, sigs, &self.trusted)?;
        if self.required() && !matches!(auth, Authenticity::Trusted { .. }) {
            return Err(Error::Signature(match auth {
                Authenticity::Unsigned => "snapshot is not signed".into(),
                _ => "snapshot is not signed by a trusted key".into(),
            }));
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
