//! WebSnap: content-addressed snapshots of application artifacts with
//! incremental transfer and verified, atomic reconstruction.
//!
//! The stable entry points are [`create_snapshot`], [`Store`],
//! [`restore`], [`bundle`] and [`sync`]. The on-disk and wire formats are
//! specified in `spec/snapshot.md` and `spec/transfer.md`.

#[cfg(feature = "http")]
pub mod bucket;
pub mod bundle;
pub mod cbor;
#[cfg(feature = "http")]
pub mod channel;
pub mod chunk;
pub mod codec;
pub mod control;
pub mod deploy;
pub mod descriptor;
pub mod diff;
mod error;
pub mod hooks;
#[cfg(feature = "http")]
pub mod hosting;
#[cfg(feature = "http")]
pub mod http;
pub mod id;
pub mod manifest;
#[cfg(feature = "http")]
pub mod mesh;
#[cfg(feature = "http")]
pub mod oci;
pub mod pack;
mod par;
#[cfg(feature = "http")]
pub mod peer;
pub mod protocol;
pub mod release;
pub mod remote;
pub mod restore;
pub mod root;
pub mod sign;
pub mod ssh;
pub mod store;
pub mod sync;

pub use descriptor::Descriptor;
pub use error::{Error, ErrorKind, Result};
pub use id::ObjectId;
pub use manifest::Manifest;
pub use pack::{PackOptions, PackReport, create_snapshot};
pub use restore::{RestoreOptions, RestoreReport, restore};
pub use store::{Store, StoreOptions};

/// Resource limits applied to untrusted input. The defaults accept large
/// real-world artifacts while bounding memory and work for hostile input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub max_entries: u64,
    pub max_manifest_bytes: u64,
    /// Largest single stored object (blob) in bytes.
    pub max_object_size: u64,
    pub max_file_size: u64,
    pub max_total_size: u64,
    pub max_path_len: usize,
    pub max_path_depth: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_entries: 4_000_000,
            max_manifest_bytes: 1 << 30,
            max_object_size: 64 << 20,
            max_file_size: 1 << 40,
            max_total_size: 1 << 42,
            max_path_len: 4096,
            max_path_depth: 256,
        }
    }
}
