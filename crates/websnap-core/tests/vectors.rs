//! Golden vectors in `spec/test-vectors`. They pin identities, canonical
//! encodings, chunk boundaries, signatures and the bundle layout, so any
//! change to the format is caught. Regenerate deliberately with
//! `WEBSNAP_UPDATE_VECTORS=1 cargo test --test vectors` and bump the format
//! or profile version when they change.

mod common;

use std::path::PathBuf;

use common::*;
use serde_json::{Value, json};
use websnap_core::chunk::PROFILE_1;
use websnap_core::manifest::{Entry, EntryKind, Manifest};
use websnap_core::sign::SecretKey;
use websnap_core::{ObjectId, PackOptions, create_snapshot};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../spec/test-vectors")
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// The generator specified in `spec/snapshot.md` (Test vectors).
fn xorshift_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn small_manifest() -> Manifest {
    let f = |path: &str, data: &[u8], executable: bool| Entry {
        path: path.as_bytes().to_vec(),
        kind: EntryKind::File {
            executable,
            size: data.len() as u64,
            content: ObjectId::blob(data),
            chunks: vec![],
        },
    };
    Manifest {
        profile: 1,
        entries: vec![
            Entry {
                path: b"a".to_vec(),
                kind: EntryKind::Dir,
            },
            f("a/b.txt", b"hello\n", true),
            f("c", b"", false),
            Entry {
                path: b"l".to_vec(),
                kind: EntryKind::Symlink {
                    target: b"a/b.txt".to_vec(),
                },
            },
        ],
    }
}

fn compute() -> Value {
    let m = small_manifest();
    let data = xorshift_bytes(1 << 20, 1);
    let cuts = PROFILE_1.cut(&data);
    let key = SecretKey::parse(&format!("websnap-ed25519-secret:{}", "01".repeat(32))).unwrap();
    let sig = key.sign(&m.snapshot_id());
    json!({
        "blob": {
            "empty": ObjectId::blob(b"").to_string(),
            "abc": ObjectId::blob(b"abc").to_string(),
        },
        "manifest": {
            "cbor": hex(&m.encode()),
            "tree_cbor": hex(&m.encode_tree()),
            "manifest_id": m.id().to_string(),
            "snapshot_id": m.snapshot_id().to_string(),
        },
        "chunking_profile_1": {
            "input": "xorshift64 seed=1 length=1048576",
            "chunks": cuts.iter().map(|&(o, l)| json!([o, l, ObjectId::blob(&data[o..o + l]).to_string()])).collect::<Vec<_>>(),
        },
        "signature": {
            "secret_seed": "01".repeat(32),
            "public_key": key.public().to_string(),
            "snapshot": m.snapshot_id().to_string(),
            "signature": sig.sig,
        },
    })
}

/// Builds the small tree on disk, packs it and exports a portable bundle.
fn small_bundle(t: &TempDir) -> Vec<u8> {
    let src = t.join("src");
    write(&src, "a/b.txt", b"hello\n");
    write(&src, "c", b"");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(src.join("a/b.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("a/b.txt", src.join("l")).unwrap();
    }
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    assert_eq!(m, small_manifest());
    let out = t.join("small.snap");
    websnap_core::bundle::export(&store, &m.snapshot_id(), &[], &out).unwrap();
    std::fs::read(out).unwrap()
}

#[test]
fn golden_vectors() {
    let actual = compute();
    let path = dir().join("vectors.json");
    if std::env::var_os("WEBSNAP_UPDATE_VECTORS").is_some() {
        std::fs::write(&path, serde_json::to_string_pretty(&actual).unwrap() + "\n").unwrap();
    }
    let expected: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(actual, expected, "format output changed; see spec/snapshot.md");
}

#[cfg(unix)]
#[test]
fn golden_bundle() {
    let t = TempDir::new("vectors");
    let bytes = small_bundle(&t);
    let path = dir().join("small.snap");
    if std::env::var_os("WEBSNAP_UPDATE_VECTORS").is_some() {
        std::fs::write(&path, &bytes).unwrap();
    }
    assert_eq!(bytes, std::fs::read(&path).unwrap(), "bundle layout changed");
    // The checked-in bundle restores to the expected tree.
    let store = store_at(&t.join("fresh"));
    let r = websnap_core::bundle::BundleReader::open(&path, store.limits()).unwrap();
    r.import(&store).unwrap();
    assert_eq!(r.index.descriptor.snapshot, small_manifest().snapshot_id());
}
