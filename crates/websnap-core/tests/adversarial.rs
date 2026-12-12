//! Hostile manifests and bundles must be rejected before anything is written.

mod common;

use common::*;
use websnap_core::cbor::{self, Value};
use websnap_core::id::domain;
use websnap_core::{Error, Limits, Manifest, ObjectId};

fn file(path: &[u8], data: &[u8]) -> Value {
    Value::Map(vec![
        (0, Value::Bytes(path.to_vec())),
        (1, Value::Uint(1)),
        (3, Value::Uint(data.len() as u64)),
        (4, Value::Bytes(ObjectId::blob(data).0.to_vec())),
    ])
}

fn dir(path: &[u8]) -> Value {
    Value::Map(vec![(0, Value::Bytes(path.to_vec())), (1, Value::Uint(0))])
}

fn symlink(path: &[u8], target: &[u8]) -> Value {
    Value::Map(vec![
        (0, Value::Bytes(path.to_vec())),
        (1, Value::Uint(2)),
        (5, Value::Bytes(target.to_vec())),
    ])
}

fn manifest(entries: Vec<Value>) -> Vec<u8> {
    cbor::encode(&Value::Map(vec![
        (0, Value::Uint(1)),
        (1, Value::Uint(1)),
        (2, Value::Array(entries)),
    ]))
}

fn rejected(entries: Vec<Value>) -> Error {
    Manifest::decode(&manifest(entries), &Limits::default()).unwrap_err()
}

#[test]
fn traversal_and_absolute_paths() {
    for p in [
        &b"../evil"[..],
        b"/etc/passwd",
        b"a/../../evil",
        b"./x",
        b"a//b",
        b"a\0b",
        b"",
    ] {
        let e = rejected(vec![file(p, b"x")]);
        assert!(matches!(e, Error::InvalidPath { .. }), "{p:?}: {e}");
    }
}

#[test]
fn writes_through_symlinks_are_impossible() {
    // A symlink cannot act as a parent directory of another entry.
    let e = rejected(vec![symlink(b"a", b"."), file(b"a/x", b"x")]);
    assert!(matches!(e, Error::InvalidPath { .. }), "{e}");
    for t in [&b"/etc"[..], b"../..", b"..", b"x/../../..", b"C:\\Windows"] {
        assert!(
            Manifest::decode(&manifest(vec![symlink(b"l", t)]), &Limits::default()).is_err(),
            "{t:?}"
        );
    }
}

#[test]
fn duplicates_and_ordering() {
    rejected(vec![file(b"a", b"1"), file(b"a", b"2")]);
    rejected(vec![file(b"b", b"1"), file(b"a", b"2")]);
    rejected(vec![dir(b"a"), dir(b"a")]);
}

#[test]
fn inconsistent_chunk_layout() {
    let chunk = |len: u64| Value::Array(vec![Value::Bytes(vec![7; 32]), Value::Uint(len)]);
    let with_chunks = |size: u64, chunks: Vec<Value>| {
        Value::Map(vec![
            (0, Value::Bytes(b"f".to_vec())),
            (1, Value::Uint(1)),
            (3, Value::Uint(size)),
            (4, Value::Bytes(vec![1; 32])),
            (6, Value::Array(chunks)),
        ])
    };
    rejected(vec![with_chunks(10, vec![chunk(4), chunk(4)])]); // sum mismatch
    rejected(vec![with_chunks(5, vec![chunk(5)])]); // single chunk listed
    rejected(vec![with_chunks(1 << 30, vec![chunk(1 << 29), chunk(1 << 29)])]); // chunk above profile max
    rejected(vec![with_chunks(0, vec![chunk(0), chunk(0)])]);
    // A single-blob file larger than the profile allows.
    rejected(vec![Value::Map(vec![
        (0, Value::Bytes(b"f".to_vec())),
        (1, Value::Uint(1)),
        (3, Value::Uint(1 << 30)),
        (4, Value::Bytes(vec![1; 32])),
    ])]);
}

#[test]
fn resource_limits() {
    let limits = Limits {
        max_entries: 10,
        ..Default::default()
    };
    let entries = (0..11).map(|i| file(format!("f{i:02}").as_bytes(), b"")).collect();
    assert!(matches!(
        Manifest::decode(&manifest(entries), &limits),
        Err(Error::LimitExceeded(_))
    ));
    let limits = Limits {
        max_manifest_bytes: 16,
        ..Default::default()
    };
    assert!(matches!(
        Manifest::decode(&manifest(vec![file(b"abc", b"")]), &limits),
        Err(Error::LimitExceeded(_))
    ));
    let deep: Vec<u8> = (0..300).flat_map(|_| b"d/".iter().copied()).chain(*b"f").collect();
    assert!(Manifest::decode(&manifest(vec![file(&deep, b"")]), &Limits::default()).is_err());
}

#[test]
fn unknown_fields_and_versions() {
    let doc = cbor::encode(&Value::Map(vec![
        (0, Value::Uint(2)),
        (1, Value::Uint(1)),
        (2, Value::Array(vec![])),
    ]));
    assert!(matches!(
        Manifest::decode(&doc, &Limits::default()),
        Err(Error::Unsupported(_))
    ));
    let doc = cbor::encode(&Value::Map(vec![
        (0, Value::Uint(1)),
        (1, Value::Uint(99)),
        (2, Value::Array(vec![])),
    ]));
    assert!(matches!(
        Manifest::decode(&doc, &Limits::default()),
        Err(Error::Unsupported(_))
    ));
    let mut f = file(b"a", b"");
    if let Value::Map(m) = &mut f {
        m.push((9, Value::Uint(0)));
    }
    assert!(Manifest::decode(&manifest(vec![f]), &Limits::default()).is_err());
}

#[test]
fn store_rejects_mismatched_content_and_manifests() {
    let t = TempDir::new("adv-store");
    let store = store_at(&t.join("store"));
    let id = ObjectId::blob(b"good");
    assert!(
        store
            .put_blob_untrusted(&id, b"evil", websnap_core::store::Compression::Auto)
            .is_err()
    );
    assert!(!store.has_blob(&id));
    let bytes = manifest(vec![file(b"../x", b"")]);
    let mid = ObjectId::hash(domain::MANIFEST, &bytes);
    assert!(store.put_manifest_bytes(&mid, &bytes).is_err());
    assert!(!store.has_manifest(&mid));
    // Decompression bomb: a tiny zstd payload declaring a huge size.
    let bomb = zstd::bulk::compress(&vec![0u8; 100 << 20], 1).unwrap();
    let r = store.put_encoded_untrusted(
        &ObjectId::blob(b"x"),
        websnap_core::codec::Codec::Zstd,
        &bomb,
        100 << 20,
    );
    assert!(matches!(r, Err(Error::LimitExceeded(_))), "{r:?}");
    let r = store.put_encoded_untrusted(&ObjectId::blob(b"x"), websnap_core::codec::Codec::Zstd, &bomb, 1 << 20);
    assert!(r.is_err());
}
