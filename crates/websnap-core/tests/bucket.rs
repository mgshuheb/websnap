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

    // A descriptor stored under one identity must name that snapshot: a
    // bucket writer cannot serve v2 to a pull of v1 by identity.
    let v1 = t.join(&format!("bucket/snapshots/{}.snap.json", m1.snapshot_id().to_hex()));
    let v2 = t.join(&format!("bucket/snapshots/{}.snap.json", m2.snapshot_id().to_hex()));
    let original = fs::read(&v1).unwrap();
    fs::copy(&v2, &v1).unwrap();
    let fresh = store_at(&t.join("fresh"));
    let e = bucket::fetch(&fresh, &b, &key, None, None, &TrustPolicy::default()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Integrity, "{e}");
    assert!(fresh.list_snapshots().unwrap().is_empty());
    // Publishing v1 again replaces the substituted descriptor.
    bucket::publish(&publisher, &b, &m1.snapshot_id(), None, &Default::default()).unwrap();
    assert_eq!(fs::read(&v1).unwrap(), original);
    bucket::fetch(&fresh, &b, &key, None, None, &TrustPolicy::default()).unwrap();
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
    let signed = ReleaseOptions { keys: vec![key.clone()], expires_in: Some(86400), ..Default::default() };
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

#[test]
fn trust_roots_thresholds_rotation_and_state() {
    use std::sync::Arc;
    use websnap_core::release::ReleaseOptions;
    use websnap_core::root::{Role, Root};
    let t = TempDir::new("bucket-root");
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    let b = DirBucket::new(t.join("bucket"));
    let keys = |n| (0..n).map(|_| Arc::new(SecretKey::generate().unwrap())).collect::<Vec<_>>();
    let pubs = |k: &[Arc<SecretKey>]| k.iter().map(|k| k.public()).collect::<Vec<_>>();
    let (root_keys, rel) = (keys(2), keys(3));

    // Root v1: 2 of 3 release keys must sign.
    let mut v1 = Root::new(1, None, Role::new(&pubs(&root_keys), 2), Role::new(&pubs(&rel), 2));
    v1.sign(&root_keys[0]).unwrap();
    assert!(bucket::publish_root(&b, &v1, None).is_err(), "below the root threshold");
    v1.sign(&root_keys[1]).unwrap();
    bucket::publish_root(&b, &v1, None).unwrap();
    let policy = TrustPolicy { root: Some(Arc::new(v1.clone())), ..Default::default() };

    let (m1, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let one = ReleaseOptions { keys: vec![rel[0].clone()], ..Default::default() };
    bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("stable"), &one).unwrap();
    let reader = store_at(&t.join("reader"));
    let e = bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap_err();
    assert!(e.to_string().contains("1 of the 2"), "{e}");
    // A second release key co-signs the same statement.
    let r = bucket::cosign(&b, "stable", &[rel[1].as_ref()]).unwrap();
    assert_eq!((r.sequence, r.signatures.len()), (1, 2));
    bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap();
    // Signing twice with one key does not count twice.
    write(&src, "index.html", b"<h1>v2</h1>");
    let (m2, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let twice = ReleaseOptions { keys: vec![rel[2].clone(), rel[2].clone()], ..Default::default() };
    bucket::publish(&publisher, &b, &m2.snapshot_id(), Some("stable"), &twice).unwrap();
    assert!(bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).is_err());

    // Rotate: release key 0 is revoked, the threshold drops to 1, and a
    // new root key joins. v2 needs 2 of v1's root keys and 2 of its own.
    let new_root = keys(1);
    let mut root2 = pubs(&root_keys[..1]);
    root2.extend(pubs(&new_root));
    let mut v2 = Root::new(2, None, Role::new(&root2, 2), Role::new(&pubs(&rel[1..]), 1));
    v2.sign(&root_keys[0]).unwrap();
    v2.sign(&new_root[0]).unwrap();
    assert!(bucket::publish_root(&b, &v2, None).is_err(), "one of v1's two root keys");
    v2.sign(&root_keys[1]).unwrap();
    bucket::publish_root(&b, &v2, None).unwrap();
    // A different version 2 cannot replace it.
    let mut other = Root::new(2, None, Role::new(&root2, 1), Role::new(&pubs(&rel), 1));
    for k in [&root_keys[0], &root_keys[1], &new_root[0]] {
        other.sign(k).unwrap();
    }
    assert_eq!(bucket::publish_root(&b, &other, None).unwrap_err().kind(), ErrorKind::Conflict);

    // The receiver, still pinned to v1, follows to v2: one key now suffices.
    bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap();
    // The revoked key alone no longer does.
    write(&src, "index.html", b"<h1>v3</h1>");
    let (m3, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &b, &m3.snapshot_id(), Some("stable"), &one).unwrap();
    assert!(bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).is_err());
    // Removing v2 from the bucket does not take the receiver back to v1:
    // one release signature still suffices.
    fs::remove_file(t.join("bucket/roots/2.root.json")).unwrap();
    let good = ReleaseOptions { keys: vec![rel[1].clone()], ..Default::default() };
    bucket::publish(&publisher, &b, &m3.snapshot_id(), Some("stable"), &good).unwrap();
    bucket::fetch(&reader, &b, "refs/stable.snap.json", None, None, &policy).unwrap();
    // A fresh receiver pinned to v1 cannot reach v2 now, and needs two.
    let e = bucket::fetch(&store_at(&t.join("r1")), &b, "refs/stable.snap.json", None, None, &policy).unwrap_err();
    assert!(e.to_string().contains("1 of the 2"), "{e}");

    // An expired root is refused.
    let mut expired = Root::new(1, Some(1), Role::new(&pubs(&root_keys), 1), Role::new(&pubs(&rel), 1));
    expired.sign(&root_keys[0]).unwrap();
    let eb = DirBucket::new(t.join("expired-bucket"));
    bucket::publish(&publisher, &eb, &m3.snapshot_id(), Some("stable"), &good).unwrap();
    let ep = TrustPolicy { root: Some(Arc::new(expired)), ..Default::default() };
    let e = bucket::fetch(&store_at(&t.join("r2")), &eb, "refs/stable.snap.json", None, None, &ep).unwrap_err();
    assert!(e.to_string().contains("expired"), "{e}");

    // max_age bounds first contact; state_dir survives a deleted store.
    let keyed = TrustPolicy {
        trusted: vec![rel[1].public()],
        require_release: true,
        state_dir: Some(t.join("state")),
        ..Default::default()
    };
    let old = TrustPolicy { max_age: Some(0), ..keyed.clone() };
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let e = bucket::fetch(&store_at(&t.join("r3")), &b, "refs/stable.snap.json", None, None, &old).unwrap_err();
    assert!(e.to_string().contains("allowed"), "{e}");
    let held = fs::read(t.join("bucket/refs/stable.snap.json")).unwrap();
    bucket::fetch(&store_at(&t.join("r4")), &b, "refs/stable.snap.json", None, None, &keyed).unwrap();
    bucket::publish(&publisher, &b, &m2.snapshot_id(), Some("stable"), &good).unwrap();
    bucket::fetch(&store_at(&t.join("r4")), &b, "refs/stable.snap.json", None, None, &keyed).unwrap();
    fs::remove_dir_all(t.join("r4")).unwrap();
    fs::write(t.join("bucket/refs/stable.snap.json"), &held).unwrap();
    let e = bucket::fetch(&store_at(&t.join("r4")), &b, "refs/stable.snap.json", None, None, &keyed).unwrap_err();
    assert!(e.to_string().contains("rollback"), "{e}");

    // The publisher numbers past what it wrote before, even when the
    // reference it reads is stale.
    let seq = |p: &std::path::Path| {
        websnap_core::Descriptor::from_json(&fs::read(p).unwrap()).unwrap().release.unwrap().sequence
    };
    let before = seq(&t.join("bucket/refs/stable.snap.json"));
    bucket::publish(&publisher, &b, &m1.snapshot_id(), Some("stable"), &good).unwrap();
    assert!(seq(&t.join("bucket/refs/stable.snap.json")) > before);
}

#[test]
fn peers_serve_verified_content_and_fall_back_to_the_origin() {
    use websnap_core::peer::{PeerBucket, serve};
    let t = TempDir::new("bucket-peers");
    let src = t.join("src");
    sample_app(&src, 1);
    write(&src, "assets/big.bin", &noise(2 << 20, 9));
    let publisher = store_at(&t.join("publisher"));
    let (m1, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let origin_dir = t.join("bucket");
    bucket::publish(&publisher, &DirBucket::new(&origin_dir), &m1.snapshot_id(), Some("main"), &Default::default())
        .unwrap();

    // A neighbour that already fetched the release shares its store.
    let neighbour = t.join("neighbour");
    bucket::fetch(
        &store_at(&neighbour),
        &DirBucket::new(&origin_dir),
        "refs/main.snap.json",
        None,
        None,
        &TrustPolicy::default(),
    )
    .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let share = format!("http://{}", listener.local_addr().unwrap());
    let control = websnap_core::control::Control::new();
    let stop = control.clone();
    let server = std::thread::spawn(move || {
        let open =
            || websnap_core::Store::open_with(&neighbour, websnap_core::store::Access::Shared, Default::default());
        serve(&open, listener, &control)
    });

    // A peer that answers every request with the wrong bytes.
    let liar = TcpListener::bind("127.0.0.1:0").unwrap();
    let liar_url = format!("http://{}", liar.local_addr().unwrap());
    std::thread::spawn(move || {
        for c in liar.incoming() {
            let mut c = c.unwrap();
            let mut line = String::new();
            let mut r = BufReader::new(c.try_clone().unwrap());
            while r.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nnope");
        }
    });
    // A peer nobody listens on.
    let dead = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_url = format!("http://{}", dead.local_addr().unwrap());
    drop(dead);

    let peers = vec![dead_url, liar_url, share];
    let b = PeerBucket::new(Box::new(DirBucket::new(&origin_dir)), &peers, false).unwrap();
    let reader = store_at(&t.join("reader"));
    let r = bucket::fetch(&reader, &b, "refs/main.snap.json", None, None, &TrustPolicy::default()).unwrap();
    assert_eq!(r.snapshot, m1.snapshot_id());
    assert!(b.peer_bytes() > 2 << 20, "{}", b.peer_bytes());
    assert!(b.origin_bytes() < 4096, "only the descriptor comes from the origin: {}", b.origin_bytes());
    restore(&reader, &m1, &t.join("out"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out")), m1.snapshot_id());

    // What the neighbour lacks comes from the origin.
    write(&src, "assets/new.bin", &noise(1 << 20, 10));
    let (m2, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    bucket::publish(&publisher, &DirBucket::new(&origin_dir), &m2.snapshot_id(), Some("main"), &Default::default())
        .unwrap();
    let b = PeerBucket::new(Box::new(DirBucket::new(&origin_dir)), &peers[2..], false).unwrap();
    bucket::fetch(&reader, &b, "refs/main.snap.json", None, None, &TrustPolicy::default()).unwrap();
    assert!(b.origin_bytes() > 1 << 20);
    assert!(reader.has_snapshot(&m2.snapshot_id()));

    // Peers serve no references.
    assert!(ureq_get(&format!("{}/refs/main.snap.json", peers[2])).starts_with("HTTP/1.1 404"));
    stop.cancel();
    assert_eq!(server.join().unwrap().unwrap_err().kind(), ErrorKind::Cancelled);
}

#[test]
fn a_refused_peer_is_tried_again() {
    use websnap_core::bucket::Bucket;
    use websnap_core::peer::{PeerBucket, serve};
    let t = TempDir::new("bucket-peer-refused");
    let src = t.join("src");
    sample_app(&src, 1);
    let publisher = store_at(&t.join("publisher"));
    let (m, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let origin = t.join("bucket");
    bucket::publish(&publisher, &DirBucket::new(&origin), &m.snapshot_id(), Some("main"), &Default::default()).unwrap();
    let keys: Vec<String> = m
        .unique_blobs()
        .iter()
        .map(|(id, _)| {
            let hex = id.to_hex();
            format!("objects/{}/{hex}", &hex[..2])
        })
        .collect();

    // Nothing listens yet: the connection is refused, as a peer whose queue
    // of new connections is full refuses on Windows.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let b = PeerBucket::new(Box::new(DirBucket::new(&origin)), &[format!("http://{addr}")], false).unwrap();
    assert!(b.get(&keys[0], 1 << 20).unwrap().is_some());
    assert_eq!(b.peer_bytes(), 0);

    // Then it serves: after a short pause it is used, not dropped for the
    // rest of the transfer.
    let Ok(listener) = TcpListener::bind(addr) else {
        eprintln!("{addr} was taken in the meantime; skipping");
        return;
    };
    let control = websnap_core::control::Control::new();
    let stop = control.clone();
    let server = std::thread::spawn(move || {
        let open = || {
            websnap_core::Store::open_with(t.join("publisher"), websnap_core::store::Access::Shared, Default::default())
        };
        serve(&open, listener, &control)
    });
    std::thread::sleep(std::time::Duration::from_secs(1));
    for k in &keys[1..] {
        assert!(b.get(k, 1 << 20).unwrap().is_some());
    }
    assert!(b.peer_bytes() > 0, "the peer was not asked again");
    stop.cancel();
    let _ = server.join();
}

#[test]
fn a_burst_of_refusals_does_not_drop_a_peer() {
    use websnap_core::bucket::Bucket;
    use websnap_core::peer::{PeerBucket, serve};
    let t = TempDir::new("bucket-peer-burst");
    let src = t.join("src");
    sample_app(&src, 1);
    for i in 0..16 {
        write(&src, &format!("assets/{i}.bin"), &noise(4096, 100 + i));
    }
    let publisher = store_at(&t.join("publisher"));
    let (m, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let origin = t.join("bucket");
    bucket::publish(&publisher, &DirBucket::new(&origin), &m.snapshot_id(), Some("main"), &Default::default()).unwrap();
    let keys: Vec<String> = m
        .unique_blobs()
        .iter()
        .map(|(id, _)| {
            let hex = id.to_hex();
            format!("objects/{}/{hex}", &hex[..2])
        })
        .collect();
    assert!(keys.len() >= 16);

    // A transfer's workers all find the peer refusing at once, as they do on
    // Windows when its queue of new connections is full.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let b = PeerBucket::new(Box::new(DirBucket::new(&origin)), &[format!("http://{addr}")], false).unwrap();
    std::thread::scope(|s| {
        for k in &keys[..16] {
            let b = &b;
            s.spawn(move || assert!(b.get(k, 1 << 20).unwrap().is_some()));
        }
    });
    assert_eq!(b.peer_bytes(), 0);

    // A moment later it answers: the burst made it wait, not drop out.
    let Ok(listener) = TcpListener::bind(addr) else {
        eprintln!("{addr} was taken in the meantime; skipping");
        return;
    };
    let control = websnap_core::control::Control::new();
    let stop = control.clone();
    let server = std::thread::spawn(move || {
        let open = || {
            websnap_core::Store::open_with(t.join("publisher"), websnap_core::store::Access::Shared, Default::default())
        };
        serve(&open, listener, &control)
    });
    // Within the busy pause (at most 2 s) the origin serves; after it, the
    // peer again.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
    while b.peer_bytes() == 0 && std::time::Instant::now() < deadline {
        for k in &keys {
            assert!(b.get(k, 1 << 20).unwrap().is_some());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(b.peer_bytes() > 0, "a burst of refusals dropped the peer for the rest of the transfer");
    stop.cancel();
    let _ = server.join();
}

fn ureq_get(url: &str) -> String {
    let addr = url.trim_start_matches("http://").split('/').next().unwrap();
    let path = &url[url.find(addr).unwrap() + addr.len()..];
    let mut c = std::net::TcpStream::connect(addr).unwrap();
    write!(c, "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    std::io::Read::read_to_string(&mut c, &mut out).unwrap();
    out
}

/// Against a real registry (`docker run -p 5000:5000 registry:2`), named by
/// `WEBSNAP_TEST_OCI_REGISTRY` (`localhost:5000`).
#[test]
fn oci_registry_round_trip() {
    let Ok(registry) = std::env::var("WEBSNAP_TEST_OCI_REGISTRY") else {
        eprintln!("WEBSNAP_TEST_OCI_REGISTRY is not set; skipping");
        return;
    };
    let t = TempDir::new("bucket-oci");
    let src = t.join("src");
    sample_app(&src, 1);
    write(&src, "assets/big.bin", &noise(1 << 20, 3));
    write(&src, "assets/tricky.bin", &[&[0x28, 0xB5, 0x2F, 0xFD][..], b"looks like zstd"].concat());
    let publisher = store_at(&t.join("publisher"));
    let (m1, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let repo = format!("oci://{registry}/websnap-test/app-{}", std::process::id());
    let http = HttpOptions { allow_insecure: true, authorization: None };
    let b = bucket::open(&repo, &http).unwrap();
    let key: std::sync::Arc<SecretKey> = SecretKey::generate().unwrap().into();
    let release = websnap_core::release::ReleaseOptions { keys: vec![key.clone()], ..Default::default() };
    let r1 = bucket::publish(&publisher, b.as_ref(), &m1.snapshot_id(), Some("stable"), &release).unwrap();
    assert_eq!(r1.objects_sent as usize, m1.unique_blobs().len());
    assert!(bucket::publish(&publisher, b.as_ref(), &m1.snapshot_id(), Some("stable"), &release).unwrap().up_to_date);

    let policy = TrustPolicy { trusted: vec![key.public()], require_release: true, ..Default::default() };
    let reader = store_at(&t.join("reader"));
    bucket::fetch(&reader, b.as_ref(), "refs/stable.snap.json", None, None, &policy).unwrap();
    restore(&reader, &m1, &t.join("out"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out")), m1.snapshot_id());

    write(&src, "index.html", b"<h1>v2</h1>");
    let (m2, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    assert_eq!(
        bucket::publish(&publisher, b.as_ref(), &m2.snapshot_id(), Some("stable"), &release).unwrap().objects_sent,
        1
    );
    let f2 = bucket::fetch(&reader, b.as_ref(), "refs/stable.snap.json", None, None, &policy).unwrap();
    assert_eq!((f2.snapshot, f2.objects_sent), (m2.snapshot_id(), 1));
    assert!(b.get("refs/missing.snap.json", 1 << 20).unwrap().is_none());
}

#[test]
fn oci_bearer_token_exchange() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for c in listener.incoming() {
            let mut c = c.unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let mut auth = String::new();
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap() <= 2 {
                    break;
                }
                if h.to_ascii_lowercase().starts_with("authorization:") {
                    auth = h[14..].trim().to_string();
                }
            }
            let path = first.split_whitespace().nth(1).unwrap().to_string();
            log.lock().unwrap().push(format!("{path} {auth}"));
            let reply = if path.starts_with("/token") {
                (200, r#"{"token":"T0K"}"#.to_string(), String::new())
            } else if auth == "Bearer T0K" {
                (404, "{}".into(), String::new())
            } else {
                let realm = format!("http://{addr}/token");
                (
                    401,
                    "{}".into(),
                    format!(
                        "WWW-Authenticate: Bearer realm=\"{realm}\",service=\"reg\",scope=\"repository:team/app:pull\"\r\n"
                    ),
                )
            };
            let _ = write!(
                c,
                "HTTP/1.1 {} X\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.0,
                reply.2,
                reply.1.len(),
                reply.1
            );
        }
    });
    let b = bucket::open(&format!("oci://{addr}/team/app"), &HttpOptions { allow_insecure: true, authorization: None })
        .unwrap();
    assert!(b.get("refs/main.snap.json", 1 << 20).unwrap().is_none());
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3, "{seen:?}");
    assert!(seen[1].starts_with("/token?service=reg&scope=repository%3Ateam%2Fapp%3Apull"), "{seen:?}");
    assert_eq!(seen[2], "/v2/team/app/manifests/r-main Bearer T0K");
}

/// A directory bucket whose first upload of each object fails as a dropped
/// connection would.
struct Flaky {
    inner: DirBucket,
    seen: std::sync::Mutex<std::collections::HashMap<String, u32>>,
}

impl bucket::Bucket for Flaky {
    fn get(&self, key: &str, limit: u64) -> websnap_core::Result<Option<Vec<u8>>> {
        self.inner.get(key, limit)
    }
    fn put(&self, key: &str, body: &[u8], ct: &str, m: bucket::Mutability) -> websnap_core::Result<()> {
        let n = {
            let mut seen = self.seen.lock().unwrap();
            let n = seen.entry(key.to_string()).or_default();
            *n += 1;
            *n
        };
        if key.starts_with("objects/") && n == 1 {
            return Err(websnap_core::Error::Transport("connection reset".into()));
        }
        self.inner.put(key, body, ct, m)
    }
    fn describe(&self) -> String {
        self.inner.describe()
    }
}

#[test]
fn a_failed_object_upload_is_retried_on_its_own() {
    let t = TempDir::new("bucket-flaky");
    sample_app(&t.join("src"), 1);
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &t.join("src"), &PackOptions::default()).unwrap();
    let b = Flaky { inner: DirBucket::new(t.join("bucket")), seen: Default::default() };
    let r = bucket::publish(&store, &b, &m.snapshot_id(), Some("main"), &Default::default()).unwrap();
    let seen = b.seen.lock().unwrap();
    let objects: Vec<u32> = seen.iter().filter(|(k, _)| k.starts_with("objects/")).map(|(_, &n)| n).collect();
    assert_eq!(objects.len() as u64, r.objects_sent);
    assert!(objects.iter().all(|&n| n == 2), "each object sent twice, no more: {objects:?}");
}
