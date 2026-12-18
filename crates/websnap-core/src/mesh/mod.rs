//! WebSnap Mesh: optional, authenticated, peer-assisted distribution of
//! snapshots across a fleet.
//!
//! Nothing here changes snapshots or their identities. A snapshot fetched
//! through the mesh is the same snapshot, checked the same way, as one
//! fetched from a bucket; the mesh only adds places to fetch objects from.
//!
//! - [`tls`]: mutual TLS. A distribution group is a certificate authority;
//!   only nodes holding a certificate from it can connect.
//! - [`serve`]: a read-only server for one group. It serves the snapshots
//!   that were admitted to that group on this node ([`admit`]), and only
//!   their descriptors, manifests and objects: knowing a hash is not enough
//!   to read content, and content admitted to another group is never served.
//!   Objects are served as soon as they are verified and stored, while the
//!   node is still receiving the rest.
//! - [`MeshBucket`]: a [`crate::bucket::Bucket`] that fetches each object
//!   from the best available source (peers that hold it, or the origin),
//!   verifies everything it receives, and reassigns work when a source
//!   fails. Used with [`crate::bucket::fetch`], it reconstructs exactly the
//!   snapshot asked for, or fails without publishing anything.
//!
//! Wire format: HTTP/1.1 keep-alive over TLS 1.3, with these requests (all
//! scoped to snapshots admitted to the server's group):
//!
//! ```text
//! GET  /v1/info                    node, group, admitted snapshots (JSON)
//! GET  /v1/snapshots/<hex>         descriptor
//! GET  /v1/manifests/<hex>         manifest (zstd)
//! POST /v1/have                    snapshot id, then object ids -> bitmap
//! POST /v1/objects                 snapshot id, then object ids -> frames
//! ```
//!
//! An object frame is a status byte (0 found, 1 missing, 2 not sent: ask
//! again), a little-endian u64 length, then the object in the bucket
//! encoding (a zstd frame, or raw bytes).

pub mod fleet;
pub mod issue;
pub mod tls;
mod wire;

mod client;
mod server;
mod source;

pub use client::{AdmittedSnapshot, Fetched, Peer, PeerInfo};
pub use server::{ServeOptions, ServerStats, StatsSnapshot, serve};
pub use source::{MeshBucket, MeshOptions, MeshStats, Neighbour, Origin, Role, SourceStats, Strategy};

use std::path::{Path, PathBuf};

use crate::{Descriptor, Error, ObjectId, Result, Store};

/// Snapshots kept admitted per group on a node; older admissions are
/// dropped when a new one is made.
pub const KEEP_ADMITTED: usize = 3;
/// Most object ids in one `have` request.
pub const MAX_HAVE: usize = 8192;
/// Most object ids in one `objects` request.
pub const MAX_BATCH: usize = 256;
/// Bytes of objects a server puts in one `objects` answer; the first
/// object is always sent, whatever its size.
pub const BATCH_BYTES: u64 = 8 << 20;

pub(crate) const FOUND: u8 = 0;
pub(crate) const MISSING: u8 = 1;
pub(crate) const NOT_SENT: u8 = 2;

/// Checks a group name: 1 to 64 of `A-Z a-z 0-9 . _ -`, not starting with a dot.
pub fn validate_group(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if ok { Ok(()) } else { Err(Error::InvalidArgument(format!("invalid group name {name:?}"))) }
}

pub(crate) fn group_dir(store_root: &Path, group: &str) -> PathBuf {
    store_root.join("mesh").join(group)
}

/// Admits a snapshot to `group` on this node: from now on this node's
/// server for that group may serve its content to the group's members,
/// including while the content is still arriving. Admitting is what scopes
/// sharing; content that was never admitted to a group is never served to
/// it. Keeps the [`KEEP_ADMITTED`] most recent admissions.
pub fn admit(store: &Store, group: &str, desc: &Descriptor) -> Result<()> {
    validate_group(group)?;
    let dir = group_dir(store.root(), group);
    std::fs::create_dir_all(&dir).map_err(Error::io("create directory", &dir))?;
    let mut d = desc.clone();
    d.release = None;
    let name = format!("{}.snap.json", d.snapshot.to_hex());
    let tmp = dir.join(format!(".{name}.{}", std::process::id()));
    std::fs::write(&tmp, d.to_json()).map_err(Error::io("write", &tmp))?;
    let path = dir.join(&name);
    std::fs::rename(&tmp, &path).map_err(Error::io("rename", &path))?;
    // Covers the time until a server on this store renews its own leases.
    store.lease(&d.manifest, "admitted", server::LEASE_TTL)?;
    let mut all = admitted(store.root(), group)?;
    all.retain(|(id, _)| *id != d.snapshot);
    for (_, p) in all.into_iter().skip(KEEP_ADMITTED.saturating_sub(1)) {
        let _ = std::fs::remove_file(p);
    }
    Ok(())
}

/// Withdraws a snapshot from `group` on this node.
pub fn withdraw(store: &Store, group: &str, snapshot: &ObjectId) -> Result<()> {
    validate_group(group)?;
    let p = group_dir(store.root(), group).join(format!("{}.snap.json", snapshot.to_hex()));
    match std::fs::remove_file(&p) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io("remove", &p)(e)),
        _ => Ok(()),
    }
}

/// Snapshots admitted to `group`, newest first.
pub(crate) fn admitted(store_root: &Path, group: &str) -> Result<Vec<(ObjectId, PathBuf)>> {
    let dir = group_dir(store_root, group);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read directory", &dir)(e)),
    };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(hex) = name.to_str().and_then(|n| n.strip_suffix(".snap.json")) else { continue };
        let Some(id) = ObjectId::from_hex(hex) else { continue };
        let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
        out.push((t, id, e.path()));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.0.cmp(&b.1.0)));
    Ok(out.into_iter().map(|(_, id, p)| (id, p)).collect())
}

/// Encodes a snapshot id followed by object ids.
pub(crate) fn encode_ids(snapshot: &ObjectId, ids: &[ObjectId]) -> Vec<u8> {
    let mut b = Vec::with_capacity(32 * (ids.len() + 1));
    b.extend_from_slice(&snapshot.0);
    for id in ids {
        b.extend_from_slice(&id.0);
    }
    b
}

pub(crate) fn decode_ids(body: &[u8], max: usize) -> Option<(ObjectId, Vec<ObjectId>)> {
    if body.len() < 32 || !body.len().is_multiple_of(32) || body.len() / 32 - 1 > max {
        return None;
    }
    let (ids, _) = body.as_chunks::<32>();
    let mut it = ids.iter().map(|c| ObjectId(*c));
    let snapshot = it.next()?;
    Some((snapshot, it.collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_and_ids() {
        for g in ["production", "eu-west.1", "a_b"] {
            validate_group(g).unwrap();
        }
        for g in ["", ".hidden", "a/b", "a b", &"x".repeat(65)] {
            assert!(validate_group(g).is_err(), "{g}");
        }
        let s = ObjectId::blob(b"s");
        let ids = vec![ObjectId::blob(b"a"), ObjectId::blob(b"b")];
        assert_eq!(decode_ids(&encode_ids(&s, &ids), 2), Some((s, ids.clone())));
        assert_eq!(decode_ids(&encode_ids(&s, &ids), 1), None);
        assert_eq!(decode_ids(&[0; 33], 8), None);
        assert_eq!(decode_ids(&[], 8), None);
    }
}
