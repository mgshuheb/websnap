#![cfg(feature = "http")]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;

use common::*;
use websnap_core::bucket::{self, DirBucket};
use websnap_core::http::HttpOptions;
use websnap_core::sign::{SecretKey, TrustPolicy};
use websnap_core::{ErrorKind, PackOptions, RestoreOptions, create_snapshot, restore};

fn object_files(root: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for shard in fs::read_dir(root.join("objects")).unwrap() {
        for f in fs::read_dir(shard.unwrap().path()).unwrap() {
            out.push(f.unwrap().path());
        }
    }
    out
}

#[test]
fn publishes_and_fetches_only_missing_objects() {
    let t = TempDir::new("bucket");
    let src = t.join("src");
    sample_app(&src, 1);
    write(&src, "assets/big.bin", &noise(3 << 20, 4));
    // Content that starts like a zstd frame must survive as raw content.
    write(&src, "assets/tricky.bin", &[&[0x28, 0xB5, 0x2F, 0xFD][..], b"looks like zstd"].concat());
    let publisher = store_at(&t.join("publisher"));
    let (m1, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let b = DirBucket::new(t.join("bucket"));

    let r1 = bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("main"), &Default::default()).unwrap();
    assert_eq!(r1.objects_sent as usize, m1.unique_blobs().len());
    assert!(t.join("bucket/refs/main.snap.json").is_file());
    assert!(t.join(&format!("bucket/snapshots/{}.snap.json", m1.snapshot_id().to_hex())).is_file());

    // Publishing again sends nothing.
    let again = bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("main"), &Default::default()).unwrap();
    assert!(again.up_to_date);
    assert_eq!(again.objects_sent, 0);

    let reader = store_at(&t.join("reader"));
    let f1 = bucket::fetch(&reader, &b, "refs/main.snap.json", None, Some("main"), &TrustPolicy::default()).unwrap();
    assert_eq!(f1.snapshot, m1.snapshot_id());
    assert_eq!(reader.get_ref("main").unwrap(), Some(m1.snapshot_id()));
    restore(&reader, &m1, &t.join("out1"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out1")), m1.snapshot_id());

    // One changed file: one object up, one object down.
    write(&src, "index.html", b"<h1>v2</h1>");
    let (m2, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let r2 = bucket::publish(&publisher, &b, &m2.snapshot_id(), Some("main"), &Default::default()).unwrap();
    assert_eq!(r2.objects_sent, 1);
    let f2 = bucket::fetch(&reader, &b, "refs/main.snap.json", None, None, &TrustPolicy::default()).unwrap();
    assert_eq!(f2.objects_sent, 1);
    assert_eq!(f2.missing_bytes, 11);
    restore(&reader, &m2, &t.join("out2"), &RestoreOptions::default()).unwrap();
    assert_eq!(fs::read(t.join("out2/index.html")).unwrap(), b"<h1>v2</h1>");

    // A snapshot can also be fetched by identity, and a wrong expectation
    // is refused.
    let key = bucket::descriptor_key(&m1.snapshot_id().to_string()).unwrap();
    bucket::fetch(&reader, &b, &key, Some(&m1.snapshot_id().to_string()), None, &TrustPolicy::default()).unwrap();
    let e = bucket::fetch(&reader, &b, &key, Some("b3:00000000"), None, &TrustPolicy::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::InvalidInput);
}

#[test]
fn tampered_objects_are_rejected() {
    let t = TempDir::new("bucket-tamper");
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    let (m, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let b = DirBucket::new(t.join("bucket"));
    bucket::publish(&publisher, &b, &m.snapshot_id(), Some("main"), &Default::default()).unwrap();
    for f in object_files(&t.join("bucket")) {
        let mut data = fs::read(&f).unwrap();
        if data.is_empty() {
            continue;
        }
        let last = data.len() - 1;
        data[last] ^= 1;
        fs::write(&f, data).unwrap();
    }
    let reader = store_at(&t.join("reader"));
    let e = bucket::fetch(&reader, &b, "refs/main.snap.json", None, Some("main"), &TrustPolicy::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Integrity, "{e}");
    assert_eq!(reader.get_ref("main").unwrap(), None);
    assert!(!reader.has_snapshot(&m.snapshot_id()));
}

#[test]
fn trust_policy_is_checked_before_fetching() {
    let t = TempDir::new("bucket-trust");
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    let (m, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let b = DirBucket::new(t.join("bucket"));
    bucket::publish(&publisher, &b, &m.snapshot_id(), Some("main"), &Default::default()).unwrap();

    let key = SecretKey::generate().unwrap();
    let policy = TrustPolicy::from_specs(&[key.public().to_string()], true).unwrap();
    let reader = store_at(&t.join("reader"));
    let e = bucket::fetch(&reader, &b, "refs/main.snap.json", None, None, &policy).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Authentication);
    assert!(reader.list_snapshots().unwrap().is_empty());
    assert!(!reader.has_manifest(&m.id()));
}

/// Serves a directory over plain HTTP, GET only.
fn serve_dir(root: PathBuf) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let root = root.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut request = String::new();
                    if reader.read_line(&mut request).unwrap_or(0) == 0 {
                        return;
                    }
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let path = request.split_whitespace().nth(1).unwrap_or("/");
                    let path = path.split('?').next().unwrap().trim_start_matches('/');
                    let resp = match fs::read(root.join(path)) {
                        Ok(body) if !path.contains("..") => {
                            let mut r =
                                format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
                            r.extend(body);
                            r
                        }
                        _ => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                    };
                    if stream.write_all(&resp).is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{addr}")
}

#[test]
fn reads_a_bucket_from_any_web_server() {
    let t = TempDir::new("bucket-http");
    let src = t.join("src");
    sample_app(&src, 2);
    let publisher = store_at(&t.join("publisher"));
    let (m, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(
        &publisher,
        &DirBucket::new(t.join("www/app")),
        &m.snapshot_id(),
        Some("production"),
        &Default::default(),
    )
    .unwrap();
    let base = serve_dir(t.join("www"));

    let url = format!("{base}/app/refs/production.snap.json");
    assert!(bucket::open_descriptor_url(&url, &HttpOptions::default()).is_err(), "plain http needs an opt-in");
    let http = HttpOptions { allow_insecure: true, ..Default::default() };
    let (b, key) = bucket::open_descriptor_url(&url, &http).unwrap();
    assert!(b.put("x", b"", "text/plain", bucket::Mutability::Mutable).is_err());
    let reader = store_at(&t.join("reader"));
    let r = bucket::fetch(&reader, b.as_ref(), &key, None, None, &TrustPolicy::default()).unwrap();
    assert_eq!(r.snapshot, m.snapshot_id());
    restore(&reader, &m, &t.join("out"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out")), m.snapshot_id());

    let missing = format!("{base}/app/refs/staging.snap.json");
    let (b, key) = bucket::open_descriptor_url(&missing, &http).unwrap();
    let e = bucket::fetch(&reader, b.as_ref(), &key, None, None, &TrustPolicy::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
}

#[test]
fn shared_push_path_recognizes_buckets() {
    // The Node SDK and framework integrations push through remote::push_to:
    // a bucket must never be taken for a local directory named "s3:".
    let t = TempDir::new("bucket-route");
    let src = t.join("src");
    sample_app(&src, 1);
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let send = websnap_core::sync::SendOptions { activate: true, ..Default::default() };
    let opts = websnap_core::StoreOptions::default();
    for dest in ["s3://releases/app", "gs://releases/app", "azure://acct/releases/app"] {
        let e = websnap_core::remote::push_to(&store, &m.snapshot_id(), dest, &send, &opts).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{dest}: {e}");
        assert!(e.to_string().contains("activate"), "{dest}: {e}");
    }
    assert!(!std::path::Path::new("s3:").exists());
}

#[cfg(unix)]
#[test]
fn update_release_follows_a_reference() {
    use websnap_core::deploy::ReleaseRoot;
    use websnap_core::store::{Access, StoreOptions};

    let t = TempDir::new("bucket-follow");
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    let b = DirBucket::new(t.join("bucket"));
    let (m1, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("main"), &Default::default()).unwrap();

    let rr = ReleaseRoot::new(t.join("site"));
    // A dry run reads the descriptor and writes nothing.
    let would = bucket::check_release(&rr, &b, "refs/main.snap.json", None, &TrustPolicy::default()).unwrap();
    assert!(would.changed && would.snapshot == m1.snapshot_id());
    assert!(!t.join("site").exists());
    let open = || rr.open_store(Access::Shared, StoreOptions::default()).unwrap();
    let u1 =
        bucket::update_release(&rr, &open(), &b, "refs/main.snap.json", None, Some("main"), &TrustPolicy::default())
            .unwrap();
    assert!(u1.changed);
    assert_eq!(rr.current().unwrap(), Some(m1.snapshot_id()));
    assert_eq!(scan_id(&t.join("site/current")), m1.snapshot_id());

    // Unchanged: nothing fetched, activated or recorded.
    let store = open();
    let history = store.history().unwrap().len();
    let same =
        bucket::update_release(&rr, &store, &b, "refs/main.snap.json", None, Some("main"), &TrustPolicy::default())
            .unwrap();
    assert!(!same.changed && same.fetched.is_none() && same.activated.is_none());
    assert!(!bucket::check_release(&rr, &b, "refs/main.snap.json", None, &TrustPolicy::default()).unwrap().changed);
    assert_eq!(store.history().unwrap().len(), history);
    drop(store);

    // A new snapshot behind the same reference: only the changed object.
    write(&src, "index.html", b"<h1>v2</h1>");
    let (m2, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &b, &m2.snapshot_id(), Some("main"), &Default::default()).unwrap();
    let u2 =
        bucket::update_release(&rr, &open(), &b, "refs/main.snap.json", None, Some("main"), &TrustPolicy::default())
            .unwrap();
    assert_eq!(u2.fetched.unwrap().objects_sent, 1);
    assert_eq!(u2.activated.unwrap().previous, Some(m1.snapshot_id()));
    assert_eq!(fs::read(t.join("site/current/index.html")).unwrap(), b"<h1>v2</h1>");

    // A refused descriptor leaves the current release alone.
    write(&src, "index.html", b"<h1>v3</h1>");
    let (m3, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &b, &m3.snapshot_id(), Some("main"), &Default::default()).unwrap();
    let strict = TrustPolicy {
        trusted: vec![SecretKey::generate().unwrap().public()],
        require_signature: true,
        ..Default::default()
    };
    let err = bucket::update_release(&rr, &open(), &b, "refs/main.snap.json", None, None, &strict).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Authentication);
    assert_eq!(rr.current().unwrap(), Some(m2.snapshot_id()));
    assert!(!open().has_snapshot(&m3.snapshot_id()));
}

#[test]
fn release_statements_order_and_bind_references() {
    use websnap_core::release::ReleaseOptions;
    let t = TempDir::new("bucket-release");
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    let b = DirBucket::new(t.join("bucket"));
    let key: std::sync::Arc<SecretKey> = SecretKey::generate().unwrap().into();
    let signed = ReleaseOptions { key: Some(key.clone()), expires_in: Some(86400), ..Default::default() };
    let policy = TrustPolicy { trusted: vec![key.public()], require_signature: true, ..Default::default() };
    let refs = t.join("bucket/refs");
    let read = |n: &str| std::fs::read(refs.join(format!("{n}.snap.json"))).unwrap();

    let (m1, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("stable"), &signed).unwrap();
    let d1 = websnap_core::Descriptor::from_json(&read("stable")).unwrap();
    let r1 = d1.release.as_ref().unwrap();
    assert_eq!((r1.channel.as_str(), r1.sequence), ("stable", 1));
    // The immutable snapshot key carries no statement.
    let by_id = std::fs::read(t.join(&format!("bucket/snapshots/{}.snap.json", m1.snapshot_id().to_hex()))).unwrap();
    assert!(websnap_core::Descriptor::from_json(&by_id).unwrap().release.is_none());
    let stable_v1 = read("stable");

    let reader = store_at(&t.join("reader"));
    // A trusted release statement satisfies a signature requirement: it
    // covers the snapshot identity.
    bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap();

    write(&src, "index.html", b"<h1>v2</h1>");
    let (m2, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &b, &m2.snapshot_id(), Some("stable"), &signed).unwrap();
    bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("beta"), &signed).unwrap();
    bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap();
    let stable_v2 = read("stable");

    // Rollback: the bucket serves stable's first release again.
    std::fs::write(refs.join("stable.snap.json"), &stable_v1).unwrap();
    let e = bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Authentication, "{e}");
    let downgrade = TrustPolicy { allow_downgrade: true, ..policy.clone() };
    bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &downgrade).unwrap();

    // Substitution: stable's statement served as beta.
    std::fs::write(refs.join("beta.snap.json"), &stable_v2).unwrap();
    let e = bucket::fetch(&reader, &b, "refs/beta.snap.json", None, None, &policy).unwrap_err();
    assert!(e.to_string().contains("copied"), "{e}");

    // Once a channel had a trusted statement, one without is refused, even
    // under a policy that would otherwise accept unsigned content.
    std::fs::write(refs.join("stable.snap.json"), &by_id).unwrap();
    let e = bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &TrustPolicy::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Authentication, "{e}");
    // A fresh receiver that asks for statements refuses it too.
    let fresh = store_at(&t.join("fresh"));
    let strict = TrustPolicy { require_release: true, ..policy.clone() };
    assert!(bucket::fetch(&fresh, &b, "refs/stable.snap.json", None, None, &strict).is_err());

    // A release for another platform, or a newer receiver, is refused
    // before anything is fetched.
    std::fs::write(refs.join("stable.snap.json"), &stable_v2).unwrap();
    write(&src, "index.html", b"<h1>v3</h1>");
    let (m3, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let other = ReleaseOptions { platforms: vec!["plan9-mips".into()], ..signed.clone() };
    bucket::publish(&publisher, &b, &m3.snapshot_id(), Some("stable"), &other).unwrap();
    let e = bucket::fetch(&fresh, &b, "refs/stable.snap.json", None, None, &policy).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Unsupported, "{e}");
    let newer = ReleaseOptions { min_receiver: Some("999.0.0".into()), ..signed.clone() };
    bucket::publish(&publisher, &b, &m3.snapshot_id(), Some("stable"), &newer).unwrap();
    assert_eq!(
        bucket::fetch(&fresh, &b, "refs/stable.snap.json", None, None, &policy).unwrap_err().kind(),
        ErrorKind::Unsupported
    );
    assert!(!fresh.has_manifest(&m3.id()));
    let here = ReleaseOptions { platforms: vec![websnap_core::release::current_platform()], ..signed };
    bucket::publish(&publisher, &b, &m3.snapshot_id(), Some("stable"), &here).unwrap();
    bucket::fetch(&fresh, &b, "refs/stable.snap.json", None, None, &policy).unwrap();
}
