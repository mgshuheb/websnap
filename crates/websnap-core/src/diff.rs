//! Snapshot comparison.

use std::collections::{BTreeMap, HashSet};

use crate::manifest::{EntryKind, Manifest};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Change {
    Added,
    Removed,
    Modified,
    /// Same content, different mode or link target.
    Metadata,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PathChange {
    pub path: String,
    pub change: Change,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct DiffReport {
    pub changes: Vec<PathChange>,
    /// Logical bytes of `new` whose blobs also occur in `old`.
    pub shared_bytes: u64,
    /// Logical bytes of distinct blobs that only `new` references: the
    /// payload an incremental transfer from `old` to `new` must carry.
    pub new_bytes: u64,
    pub new_blobs: u64,
}

pub fn compare(old: &Manifest, new: &Manifest) -> DiffReport {
    let index = |m: &Manifest| -> BTreeMap<Vec<u8>, EntryKind> {
        m.entries.iter().map(|e| (e.path.clone(), e.kind.clone())).collect()
    };
    let (a, b) = (index(old), index(new));
    let mut changes = Vec::new();
    for (path, kind) in &b {
        let change = match a.get(path) {
            None => Some(Change::Added),
            Some(prev) => classify(prev, kind),
        };
        if let Some(change) = change {
            changes.push(PathChange {
                path: String::from_utf8_lossy(path).into_owned(),
                change,
            });
        }
    }
    for path in a.keys().filter(|p| !b.contains_key(*p)) {
        changes.push(PathChange {
            path: String::from_utf8_lossy(path).into_owned(),
            change: Change::Removed,
        });
    }
    changes.sort_by(|x, y| x.path.cmp(&y.path));

    let old_blobs: HashSet<_> = old.unique_blobs().into_iter().map(|(id, _)| id).collect();
    let mut report = DiffReport {
        changes,
        ..Default::default()
    };
    for (id, len) in new.unique_blobs() {
        if old_blobs.contains(&id) {
            report.shared_bytes += len;
        } else {
            report.new_bytes += len;
            report.new_blobs += 1;
        }
    }
    report
}

fn classify(a: &EntryKind, b: &EntryKind) -> Option<Change> {
    match (a, b) {
        (EntryKind::Dir, EntryKind::Dir) => None,
        (
            EntryKind::File {
                content: c1,
                executable: x1,
                ..
            },
            EntryKind::File {
                content: c2,
                executable: x2,
                ..
            },
        ) => {
            if c1 != c2 {
                Some(Change::Modified)
            } else if x1 != x2 {
                Some(Change::Metadata)
            } else {
                None
            }
        }
        (EntryKind::Symlink { target: t1 }, EntryKind::Symlink { target: t2 }) => {
            (t1 != t2).then_some(Change::Metadata)
        }
        _ => Some(Change::Modified),
    }
}
