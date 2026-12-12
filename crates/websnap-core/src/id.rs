//! Object identities and domain-separated hashing.

use std::fmt;
use std::str::FromStr;

/// BLAKE3 derive-key contexts. Each logical object type hashes under its own
/// context so that identities of different types can never collide.
pub mod domain {
    /// File contents and content-defined chunks share one namespace, so a file
    /// that fits in a single chunk is stored exactly once.
    pub const BLOB: &str = "websnap v1 blob";
    /// Complete manifests, including the physical chunk layout.
    pub const MANIFEST: &str = "websnap v1 manifest";
    /// Logical snapshot trees (manifest without chunk layout).
    pub const SNAPSHOT: &str = "websnap v1 snapshot";
    /// Pack index checksums.
    pub const PACK_INDEX: &str = "websnap v1 pack index";
}

/// A 32-byte BLAKE3 identity.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ObjectId(pub [u8; 32]);

impl ObjectId {
    pub const LEN: usize = 32;

    pub fn hash(context: &'static str, data: &[u8]) -> ObjectId {
        let mut h = blake3::Hasher::new_derive_key(context);
        h.update(data);
        ObjectId(*h.finalize().as_bytes())
    }

    /// Identity of a content blob (file contents or chunk).
    pub fn blob(data: &[u8]) -> ObjectId {
        Self::hash(domain::BLOB, data)
    }

    /// Hashes large inputs with the multithreaded BLAKE3 implementation.
    pub fn blob_parallel(data: &[u8]) -> ObjectId {
        if data.len() < 1 << 20 {
            return Self::blob(data);
        }
        let mut h = blake3::Hasher::new_derive_key(domain::BLOB);
        h.update_rayon(data);
        ObjectId(*h.finalize().as_bytes())
    }

    pub fn blob_hasher() -> blake3::Hasher {
        blake3::Hasher::new_derive_key(domain::BLOB)
    }

    pub fn from_slice(bytes: &[u8]) -> Option<ObjectId> {
        bytes.try_into().ok().map(ObjectId)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push(char::from(HEX[(b >> 4) as usize]));
            s.push(char::from(HEX[(b & 15) as usize]));
        }
        s
    }

    pub fn from_hex(s: &str) -> Option<ObjectId> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, pair) in bytes.chunks_exact(2).enumerate() {
            out[i] = (hex_val(pair[0])? << 4) | hex_val(pair[1])?;
        }
        Some(ObjectId(out))
    }

    /// Abbreviated form for human-readable output.
    pub fn short(&self) -> String {
        format!("b3:{}", &self.to_hex()[..12])
    }
}

const HEX: &[u8; 16] = b"0123456789abcdef";

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "b3:{}", self.to_hex())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.short())
    }
}

/// Parses `b3:<64 lowercase hex>` or bare hex.
impl FromStr for ObjectId {
    type Err = InvalidId;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let hex = s.strip_prefix("b3:").unwrap_or(s);
        ObjectId::from_hex(hex).ok_or(InvalidId)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidId;

impl fmt::Display for InvalidId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("expected an identity of the form b3:<64 lowercase hex digits>")
    }
}

impl std::error::Error for InvalidId {}

impl serde::Serialize for ObjectId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> serde::Deserialize<'de> for ObjectId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        if !s.starts_with("b3:") {
            return Err(serde::de::Error::custom("identity must start with b3:"));
        }
        s.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip_and_parse() {
        let id = ObjectId::blob(b"hello");
        let s = id.to_string();
        assert_eq!(s.parse::<ObjectId>().unwrap(), id);
        assert!("b3:00".parse::<ObjectId>().is_err());
        assert!(s.to_uppercase().parse::<ObjectId>().is_err());
    }

    #[test]
    fn domains_are_separated() {
        assert_ne!(
            ObjectId::hash(domain::BLOB, b"x"),
            ObjectId::hash(domain::MANIFEST, b"x")
        );
    }

    #[test]
    fn parallel_hash_matches_serial() {
        let data: Vec<u8> = (0..3_000_000u32).map(|i| (i * 31 % 251) as u8).collect();
        assert_eq!(ObjectId::blob(&data), ObjectId::blob_parallel(&data));
    }
}
