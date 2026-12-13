//! Reference snapshot descriptors (`.snap.json`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::manifest::{EntryKind, Manifest};
use crate::{Error, ObjectId, Result};

pub const DESCRIPTOR_FORMAT: &str = "websnap-snapshot/1";

/// Capabilities a reader must implement to restore a snapshot.
pub const KNOWN_CAPABILITIES: &[&str] = &["symlinks", "executables"];

/// A small, human-readable reference to a snapshot whose content objects are
/// stored elsewhere. It does not contain application bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Descriptor {
    pub format: String,
    pub snapshot: ObjectId,
    pub manifest: ObjectId,
    /// Total logical file bytes.
    pub size: u64,
    pub files: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<String>,
    /// Optional runtime requirements declared by an integration, for example
    /// `{"node": ">=20"}`. Informational; never executed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runtime: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<crate::sign::Signature>,
    /// The publisher's statement about the channel this descriptor was
    /// read from; present on references, absent on snapshot keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<crate::release::Release>,
}

impl Descriptor {
    pub fn for_manifest(manifest: &Manifest) -> Descriptor {
        let stats = manifest.stats();
        let mut requires = Vec::new();
        if stats.symlinks > 0 {
            requires.push("symlinks".to_string());
        }
        if manifest.entries.iter().any(|e| matches!(e.kind, EntryKind::File { executable: true, .. })) {
            requires.push("executables".to_string());
        }
        Descriptor {
            format: DESCRIPTOR_FORMAT.to_string(),
            snapshot: manifest.snapshot_id(),
            manifest: manifest.id(),
            size: stats.bytes,
            files: stats.files,
            requires,
            runtime: BTreeMap::new(),
            signatures: Vec::new(),
            release: None,
        }
    }

    pub fn to_json(&self) -> String {
        let mut s = serde_json::to_string_pretty(self).expect("descriptor serializes");
        s.push('\n');
        s
    }

    pub fn from_json(bytes: &[u8]) -> Result<Descriptor> {
        if bytes.len() > 1 << 20 {
            return Err(Error::LimitExceeded("descriptor larger than 1 MiB".into()));
        }
        let d: Descriptor =
            serde_json::from_slice(bytes).map_err(|e| Error::InvalidManifest(format!("descriptor: {e}")))?;
        if d.format != DESCRIPTOR_FORMAT {
            return Err(Error::Unsupported(format!("descriptor format {:?}", d.format)));
        }
        if let Some(c) = d.requires.iter().find(|c| !KNOWN_CAPABILITIES.contains(&c.as_str())) {
            return Err(Error::Unsupported(format!("required capability {c:?}")));
        }
        if d.signatures.len() > 64 {
            return Err(Error::LimitExceeded("more than 64 signatures".into()));
        }
        Ok(d)
    }

    /// Checks that a manifest matches this descriptor.
    pub fn check_manifest(&self, manifest: &Manifest) -> Result<()> {
        if manifest.snapshot_id() != self.snapshot {
            return Err(Error::CorruptObject {
                id: self.manifest,
                reason: "manifest does not describe the snapshot named by the descriptor".into(),
            });
        }
        Ok(())
    }
}
