mod common;

use std::fs;

use common::*;
use websnap_core::bundle::{self, BundleReader};
use websnap_core::store::GcOptions;
use websnap_core::{Error, ErrorKind, PackOptions, RestoreOptions, create_snapshot, restore};

#[test]
fn restore_of_pack_is_identity() {
    let t = TempDir::new("roundtrip");
    let src = t.join("src");
    sample_app(&src, 1);
    write(&src, "bin/run", b"#!/bin/sh\necho hi\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(src.join("bin/run"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("../index.html", src.join("assets/index-link")).unwrap();
    }
    // Non-UTF-8 file name (APFS only accepts UTF-8 names).
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::ffi::OsStrExt;
        fs::write(src.join(std::ffi::OsStr::from_bytes(b"latin1-\xe9.txt")), b"x").unwrap();
    }
    write(&src, "unicode/日本語 ファイル.txt", "ü".as_bytes());
    let big = noise(5 << 20, 3);
    write(&src, "big.bin", &big);

    let store = store_at(&t.join("store"));
    let (m, report) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    assert_eq!(report.reused_bytes, 0);
    let out = t.join("out");
    restore(&store, &m, &out, &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&out), m.snapshot_id());
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), big);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(out.join("bin/run")).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(fs::read_link(out.join("assets/index-link")).unwrap().to_str(), Some("../index.html"));
    }
    assert!(out.join("assets/emptydir").is_dir());
    assert_eq!(fs::read(out.join("assets/empty.txt")).unwrap(), b"");
}

#[test]
fn identity_is_deterministic_and_independent_of_mtime_and_store() {
    let t = TempDir::new("determinism");
    let (a, b) = (t.join("a"), t.join("b"));
    sample_app(&a, 1);
    std::thread::sleep(std::time::Duration::from_millis(20));
    sample_app(&b, 1);
    let s1 = store_at(&t.join("s1"));
    let s2 = store_at(&t.join("s2"));
    let (m1, _) = create_snapshot(&s1, &a, &PackOptions::default()).unwrap();
    let (m2, r2) = create_snapshot(&s2, &b, &PackOptions::default()).unwrap();
    assert_eq!(m1.snapshot_id(), m2.snapshot_id());
    assert_eq!(m1.id(), m2.id());
    assert_eq!(m1.encode(), m2.encode());
    // Repacking into a warm store stores nothing new.
    let (_, r3) = create_snapshot(&s2, &a, &PackOptions::default()).unwrap();
    assert_eq!(r3.new_blobs, 0);
    assert_eq!(r3.reused_bytes, r2.bytes);
}

#[test]
fn repacking_keeps_signatures() {
    let t = TempDir::new("repack-signed");
    let a = t.join("a");
    sample_app(&a, 1);
    let s = store_at(&t.join("s"));
    let (m, _) = create_snapshot(&s, &a, &PackOptions::default()).unwrap();
    let key = websnap_core::sign::SecretKey::generate().unwrap();
    let mut d = s.get_descriptor(&m.snapshot_id()).unwrap();
    d.signatures.push(key.sign(&m.snapshot_id()));
    s.put_descriptor(&d).unwrap();
    create_snapshot(&s, &a, &PackOptions::default()).unwrap();
    assert_eq!(s.get_descriptor(&m.snapshot_id()).unwrap().signatures.len(), 1);
}

#[test]
fn small_change_reuses_most_content() {
    let t = TempDir::new("reuse");
    let store = store_at(&t.join("store"));
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (_, r1) = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap();
    let (_, r2) = create_snapshot(&store, &t.join("v2"), &PackOptions::default()).unwrap();
    assert!(r2.reused_bytes as f64 > r1.bytes as f64 * 0.8, "{r2:?}");
    assert!(r2.new_blobs <= 3, "{r2:?}");
}

#[test]
fn corruption_is_detected_and_repairable() {
    let t = TempDir::new("corrupt");
    let src = t.join("src");
    sample_app(&src, 1);
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let portable = t.join("app.snap");
    bundle::export(&store, &m.snapshot_id(), &[], &portable).unwrap();

    // Damage one stored object in place.
    let (victim, _) = m.unique_blobs()[1];
    let loc = store.locate_blob(&victim).unwrap();
    let mut bytes = fs::read(&loc.path).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    fs::write(&loc.path, &bytes).unwrap();

    let err = restore(&store, &m, &t.join("out"), &RestoreOptions::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Integrity, "{err}");
    assert!(!t.join("out").exists(), "no partial output may be published");
    let staging_left =
        fs::read_dir(t.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().contains("staging"));
    assert!(!staging_left);

    let report = store.verify_all(true).unwrap();
    assert_eq!(report.corrupt, vec![victim]);
    assert!(!store.has_blob(&victim));
    // Recover from an authorized source.
    BundleReader::open(&portable, store.limits()).unwrap().import(&store).unwrap();
    restore(&store, &m, &t.join("out"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out")), m.snapshot_id());
}

#[test]
fn failed_replace_keeps_previous_artifact() {
    let t = TempDir::new("atomic");
    let store = store_at(&t.join("store"));
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (m1, _) = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&store, &t.join("v2"), &PackOptions::default()).unwrap();
    let out = t.join("site");
    restore(&store, &m1, &out, &RestoreOptions::default()).unwrap();

    // Make v2 unreconstructable by removing a blob only it needs.
    let v1_blobs: std::collections::HashSet<_> = m1.unique_blobs().into_iter().collect();
    let (only_v2, _) = m2.unique_blobs().into_iter().find(|b| !v1_blobs.contains(b)).unwrap();
    store.remove_blob(&only_v2).unwrap();
    let err = restore(&store, &m2, &out, &RestoreOptions { replace: true, reuse: None }).unwrap_err();
    assert!(matches!(err, Error::MissingObject(id) if id == only_v2));
    assert_eq!(scan_id(&out), m1.snapshot_id());
    // Without replace, an existing output is never touched.
    assert!(restore(&store, &m1, &out, &RestoreOptions::default()).is_err());
}

#[test]
fn replace_publishes_new_version() {
    let t = TempDir::new("replace");
    let store = store_at(&t.join("store"));
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (m1, _) = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&store, &t.join("v2"), &PackOptions::default()).unwrap();
    let out = t.join("site");
    restore(&store, &m1, &out, &RestoreOptions::default()).unwrap();
    restore(&store, &m2, &out, &RestoreOptions { replace: true, reuse: None }).unwrap();
    assert_eq!(scan_id(&out), m2.snapshot_id());
    let leftovers: Vec<_> = fs::read_dir(t.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| n.to_string_lossy().starts_with(".site"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn portable_bundle_restores_offline_into_empty_store() {
    let t = TempDir::new("portable");
    let src = t.join("src");
    sample_app(&src, 1);
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let file = t.join("app.snap");
    let r = bundle::export(&store, &m.snapshot_id(), &[], &file).unwrap();
    assert!(r.complete);

    let other = store_at(&t.join("other"));
    let reader = BundleReader::open(&file, other.limits()).unwrap();
    assert_eq!(reader.index.descriptor.snapshot, m.snapshot_id());
    reader.import(&other).unwrap();
    let dm = other.get_manifest(&other.get_descriptor(&m.snapshot_id()).unwrap().manifest).unwrap();
    restore(&other, &dm, &t.join("out"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out")), m.snapshot_id());
}

#[test]
fn incremental_bundle_uses_content_from_several_releases() {
    let t = TempDir::new("delta");
    let src = store_at(&t.join("src-store"));
    // v3 shares app.js with v1 (same version marker) and vendor.js with v2.
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    sample_app(&t.join("v3"), 1);
    write(&t.join("v2"), "assets/vendor.js", b"export const vendor=2;\n");
    write(&t.join("v3"), "assets/vendor.js", b"export const vendor=2;\n");
    write(&t.join("v3"), "index.html", b"<!doctype html><title>v3</title>");
    let (m1, _) = create_snapshot(&src, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&src, &t.join("v2"), &PackOptions::default()).unwrap();
    let (m3, _) = create_snapshot(&src, &t.join("v3"), &PackOptions::default()).unwrap();

    // Destination holds v1 and v2 (from portable bundles), not any patch chain.
    let dst = store_at(&t.join("dst-store"));
    for (m, name) in [(&m1, "v1.snap"), (&m2, "v2.snap")] {
        bundle::export(&src, &m.snapshot_id(), &[], &t.join(name)).unwrap();
        BundleReader::open(&t.join(name), dst.limits()).unwrap().import(&dst).unwrap();
    }
    let delta = t.join("v3.snap.delta");
    let full = t.join("v3.snap");
    let rd = bundle::export(&src, &m3.snapshot_id(), &[m1.snapshot_id(), m2.snapshot_id()], &delta).unwrap();
    let rf = bundle::export(&src, &m3.snapshot_id(), &[], &full).unwrap();
    assert!(!rd.complete);
    assert_eq!(rd.objects, 1, "only index.html is new");
    assert!(rd.bytes * 10 < rf.bytes);
    BundleReader::open(&delta, dst.limits()).unwrap().import(&dst).unwrap();
    let dm = dst.get_manifest(&dst.get_descriptor(&m3.snapshot_id()).unwrap().manifest).unwrap();
    restore(&dst, &dm, &t.join("out"), &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(&t.join("out")), m3.snapshot_id());

    // A destination lacking the bases cannot complete the import.
    let empty = store_at(&t.join("empty-store"));
    let err = BundleReader::open(&delta, empty.limits()).unwrap().import(&empty).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(!empty.has_snapshot(&m3.snapshot_id()));
}

#[test]
fn incremental_bundles_carry_a_manifest_delta() {
    let t = TempDir::new("bundle-mdelta");
    let src = store_at(&t.join("src"));
    let dir = t.join("app");
    for i in 0..3000 {
        write(&dir, &format!("pages/p{i:04}.html"), format!("<p>{i}</p>").as_bytes());
    }
    let (m1, _) = create_snapshot(&src, &dir, &PackOptions::default()).unwrap();
    write(&dir, "pages/p0042.html", b"<p>changed</p>");
    let (m2, _) = create_snapshot(&src, &dir, &PackOptions::default()).unwrap();
    let full = bundle::export(&src, &m2.snapshot_id(), &[], &t.join("v2.snap")).unwrap();
    let delta = bundle::export(&src, &m2.snapshot_id(), &[m1.snapshot_id()], &t.join("v2.snap.delta")).unwrap();
    assert!(delta.manifest_delta && !full.manifest_delta);
    assert!(delta.manifest_bytes * 20 < full.manifest_bytes, "{} vs {}", delta.manifest_bytes, full.manifest_bytes);
    assert!(delta.bytes * 10 < full.bytes);

    let dst = store_at(&t.join("dst"));
    bundle::export(&src, &m1.snapshot_id(), &[], &t.join("v1.snap")).unwrap();
    BundleReader::open(&t.join("v1.snap"), dst.limits()).unwrap().import(&dst).unwrap();
    let r = BundleReader::open(&t.join("v2.snap.delta"), dst.limits()).unwrap();
    assert_eq!(r.manifest(&dst).unwrap(), m2);
    r.import(&dst).unwrap();
    assert_eq!(dst.get_manifest(&dst.get_descriptor(&m2.snapshot_id()).unwrap().manifest).unwrap(), m2);

    // Without the base manifest the delta cannot be read, and nothing is kept.
    let empty = store_at(&t.join("empty"));
    let err = BundleReader::open(&t.join("v2.snap.delta"), empty.limits()).unwrap().import(&empty).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::NotFound);
    assert!(!empty.has_manifest(&m2.id()));
}

#[test]
fn truncated_or_tampered_bundles_are_rejected() {
    let t = TempDir::new("tamper");
    sample_app(&t.join("src"), 1);
    let store = store_at(&t.join("store"));
    let (m, _) = create_snapshot(&store, &t.join("src"), &PackOptions::default()).unwrap();
    let file = t.join("app.snap");
    bundle::export(&store, &m.snapshot_id(), &[], &file).unwrap();
    let bytes = fs::read(&file).unwrap();

    let truncated = t.join("trunc.snap");
    fs::write(&truncated, &bytes[..bytes.len() - 100]).unwrap();
    assert!(BundleReader::open(&truncated, store.limits()).is_err());

    // Flip a byte inside an object payload: the index is intact, so the error
    // surfaces when the object is verified during import.
    let mut tampered = bytes.clone();
    tampered[bytes.len() / 3] ^= 1;
    let tf = t.join("tampered.snap");
    fs::write(&tf, &tampered).unwrap();
    let fresh = store_at(&t.join("fresh"));
    let res = BundleReader::open(&tf, fresh.limits()).and_then(|r| r.import(&fresh));
    assert!(res.is_err());
    assert!(!fresh.has_snapshot(&m.snapshot_id()));

    for len in [0usize, 10, 71] {
        let f = t.join("short.snap");
        fs::write(&f, &bytes[..len.min(bytes.len())]).unwrap();
        assert!(BundleReader::open(&f, store.limits()).is_err());
    }
}

#[test]
fn gc_keeps_retained_pinned_and_in_progress_content() {
    let t = TempDir::new("gc");
    let root = t.join("store");
    let (m1, m2, m3);
    {
        let store = store_at(&root);
        sample_app(&t.join("v1"), 1);
        sample_app(&t.join("v2"), 2);
        sample_app(&t.join("v3"), 3);
        m1 = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap().0;
        m2 = create_snapshot(&store, &t.join("v2"), &PackOptions::default()).unwrap().0;
        m3 = create_snapshot(&store, &t.join("v3"), &PackOptions::default()).unwrap().0;
        store.pin(&m1.snapshot_id()).unwrap();
        // While a shared handle is open, exclusive access is refused.
        let busy = websnap_core::Store::open_with(
            &root,
            websnap_core::store::Access::Exclusive,
            websnap_core::StoreOptions { wait: false, ..Default::default() },
        );
        assert!(matches!(busy, Err(Error::Conflict(_))));
    }
    let store = exclusive_store_at(&root);
    let dry = store.gc(GcOptions { dry_run: true, keep_last: Some(0) }).unwrap();
    assert_eq!(dry.snapshots_removed, 2);
    assert!(store.has_snapshot(&m2.snapshot_id()));
    store.gc(GcOptions { dry_run: false, keep_last: Some(1) }).unwrap();
    assert!(store.has_snapshot(&m1.snapshot_id()), "pinned");
    assert!(!store.has_snapshot(&m2.snapshot_id()), "oldest unpinned dropped");
    assert!(store.has_snapshot(&m3.snapshot_id()), "most recent kept");
    for m in [&m1, &m3] {
        for (id, _) in m.unique_blobs() {
            assert!(store.has_blob(&id));
        }
        restore(&store, m, &t.join(&format!("out-{}", m.snapshot_id().to_hex())), &RestoreOptions::default()).unwrap();
    }
    let v1v3: std::collections::HashSet<_> =
        m1.unique_blobs().into_iter().chain(m3.unique_blobs()).map(|b| b.0).collect();
    let v2_only: Vec<_> = m2.unique_blobs().into_iter().map(|b| b.0).filter(|b| !v1v3.contains(b)).collect();
    assert!(!v2_only.is_empty());
    assert!(v2_only.iter().all(|b| !store.has_blob(b)));
}

#[test]
fn gc_protects_incomplete_transfers() {
    let t = TempDir::new("gc-transfer");
    let root = t.join("store");
    sample_app(&t.join("v1"), 1);
    let m = {
        let store = store_at(&root);
        let m = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap().0;
        store.begin_transfer(&m.id()).unwrap();
        store.remove_snapshot(&m.snapshot_id()).unwrap();
        m
    };
    let store = exclusive_store_at(&root);
    let r = store.gc(GcOptions { dry_run: false, keep_last: None }).unwrap();
    assert_eq!(r.objects_removed, 0);
    // A marker nobody has refreshed within the resume window is abandoned.
    let marker = root.join("transfers").join(m.id().to_hex());
    let old =
        std::time::SystemTime::now() - websnap_core::store::TRANSFER_RESUME_WINDOW - std::time::Duration::from_secs(60);
    std::fs::File::options().write(true).open(&marker).unwrap().set_modified(old).unwrap();
    let r = store.gc(GcOptions { dry_run: false, keep_last: None }).unwrap();
    assert_eq!(r.objects_retained, 0);
    assert!(!marker.exists());
    store.end_transfer(&m.id()).unwrap();
}

#[test]
fn gc_honours_leases_until_they_expire() {
    let t = TempDir::new("gc-lease");
    let root = t.join("store");
    sample_app(&t.join("v1"), 1);
    let ttl = std::time::Duration::from_secs(600);
    let m = {
        let store = store_at(&root);
        let m = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap().0;
        // Two holders; one ending its lease leaves the other's in force.
        store.lease(&m.id(), "server-a", ttl).unwrap();
        store.lease(&m.id(), "server-b", ttl).unwrap();
        store.release_lease(&m.id(), "server-a").unwrap();
        // A lease on a manifest that has not arrived protects nothing and
        // must not stop collection.
        store.lease(&websnap_core::ObjectId::blob(b"not here"), "server-a", ttl).unwrap();
        assert!(store.lease(&m.id(), "../x", ttl).is_err());
        store.remove_snapshot(&m.snapshot_id()).unwrap();
        m
    };
    let store = exclusive_store_at(&root);
    let r = store.gc(GcOptions { dry_run: false, keep_last: None }).unwrap();
    assert_eq!(r.objects_removed, 0);
    assert_eq!(r.manifests_removed, 0);
    // An expired lease protects nothing and is removed.
    let lease = root.join("leases").join(format!("{}.server-b", m.id().to_hex()));
    std::fs::write(&lease, "1").unwrap();
    let r = store.gc(GcOptions { dry_run: false, keep_last: None }).unwrap();
    assert_eq!(r.objects_retained, 0);
    assert!(!lease.exists());
}

#[test]
fn source_modification_during_pack_is_detected() {
    // Exercise the size check directly: a file that grows between listing
    // and reading must not be packed silently.
    let t = TempDir::new("modify");
    let src = t.join("src");
    write(&src, "a.txt", b"one");
    let store = store_at(&t.join("store"));
    let opts = PackOptions::default();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let s2 = stop.clone();
    let p = src.join("a.txt");
    let writer = std::thread::spawn(move || {
        let mut n = 0u64;
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            let _ = fs::write(&p, vec![b'x'; (n % 5000) as usize]);
        }
    });
    // The writer races the pack, so keep packing until the race is hit, for
    // up to 10 s; a fixed number of attempts can all miss it on a busy host.
    let mut saw_conflict = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        match create_snapshot(&store, &src, &opts) {
            Err(Error::Conflict(_)) => {
                saw_conflict = true;
                break;
            }
            Err(e) => panic!("unexpected error {e}"),
            Ok(_) => {}
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().unwrap();
    assert!(saw_conflict, "concurrent modification was never detected");
}

#[test]
fn interrupted_write_session_is_reverified_on_open() {
    let t = TempDir::new("session");
    let root = t.join("store");
    sample_app(&t.join("src"), 1);
    let m = {
        let s = websnap_core::Store::open_with(&root, websnap_core::store::Access::Shared, Default::default()).unwrap();
        create_snapshot(&s, &t.join("src"), &PackOptions::default()).unwrap().0
    };
    assert_eq!(fs::read_dir(root.join("sessions")).unwrap().count(), 0, "commit removes the marker");

    // Simulate a crash: a marker left behind by a dead process, and an object
    // whose data never reached the disk.
    let (victim, _) = m.unique_blobs()[0];
    let s = store_at(&root);
    let path = s.locate_blob(&victim).unwrap().path;
    drop(s);
    fs::write(root.join("sessions").join("999999-0"), b"").unwrap();
    fs::write(&path, b"").unwrap();

    let s = websnap_core::Store::open_with(&root, websnap_core::store::Access::Shared, Default::default()).unwrap();
    assert!(!s.has_blob(&victim), "damaged object from the interrupted session must not be trusted");
    assert_eq!(fs::read_dir(root.join("sessions")).unwrap().count(), 0);
    // Repacking restores it.
    create_snapshot(&s, &t.join("src"), &PackOptions::default()).unwrap();
    assert!(s.get_blob(&victim).is_ok());
}

#[test]
fn reuse_source_is_verified_not_trusted() {
    let t = TempDir::new("reuse-src");
    let store = store_at(&t.join("store"));
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (m1, _) = create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&store, &t.join("v2"), &PackOptions::default()).unwrap();
    let prev = t.join("prev");
    restore(&store, &m1, &prev, &RestoreOptions::default()).unwrap();
    // Tamper with a file shared by both releases (same size, different bytes)
    // and replace another with a symlink.
    let vendor = fs::read(prev.join("assets/vendor.js")).unwrap();
    let mut bad = vendor.clone();
    bad[10] ^= 1;
    fs::write(prev.join("assets/vendor.js"), bad).unwrap();
    #[cfg(unix)]
    {
        fs::remove_file(prev.join("assets/logo.png")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", prev.join("assets/logo.png")).unwrap();
    }
    let reuse = websnap_core::restore::ReuseSource { dir: prev.clone(), manifest: m1.clone() };
    let out = t.join("out");
    restore(&store, &m2, &out, &RestoreOptions { replace: false, reuse: Some(reuse) }).unwrap();
    assert_eq!(scan_id(&out), m2.snapshot_id());
    assert_eq!(fs::read(out.join("assets/vendor.js")).unwrap(), vendor);
}

#[test]
fn cancelled_operations_leave_no_partial_output() {
    use websnap_core::control::{Control, Phase};
    use websnap_core::store::{Access, StoreOptions};
    let t = TempDir::new("cancel");
    let src = t.join("src");
    sample_app(&src, 1);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = seen.clone();
    let control = Control::with_progress(move |p| sink.lock().unwrap().push(p));
    let opts = StoreOptions { control: control.clone(), ..Default::default() };
    let store = websnap_core::Store::open_with(t.join("s"), Access::Shared, opts).unwrap();
    let (m, r) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    let last = *seen.lock().unwrap().last().unwrap();
    assert_eq!((last.phase, last.done, last.total), (Phase::Pack, r.bytes, r.bytes));

    control.cancel();
    let out = t.join("out");
    let err = restore(&store, &m, &out, &RestoreOptions::default()).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Cancelled);
    assert!(!out.exists());
    let leftovers: Vec<_> = fs::read_dir(&t.0).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(leftovers.len(), 2, "no staging directory remains: {leftovers:?}");
    sample_app(&src, 2);
    assert_eq!(create_snapshot(&store, &src, &PackOptions::default()).unwrap_err().kind(), ErrorKind::Cancelled);
}

#[test]
fn streamed_large_files_chunk_like_small_ones() {
    // Files above 64 MiB are chunked while streaming; the layout must match
    // chunking the whole file in memory.
    let t = TempDir::new("streamed");
    let src = t.join("src");
    let mut big = noise(70 << 20, 9);
    big[69 << 20..(69 << 20) + 31].copy_from_slice(b"-----BEGIN PRIVATE KEY-----\nMII");
    write(&src, "big.bin", &big);
    let store = store_at(&t.join("store"));
    let (m, report) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    assert_eq!(report.suspicious, vec!["big.bin".to_string()]);
    let entry = m.entries.iter().find(|e| e.path == b"big.bin").unwrap();
    let websnap_core::manifest::EntryKind::File { content, chunks, size, .. } = &entry.kind else {
        panic!("not a file")
    };
    assert_eq!(*size, big.len() as u64);
    assert_eq!(*content, websnap_core::ObjectId::blob(&big));
    let expected: Vec<_> = websnap_core::chunk::PROFILE_1
        .cut(&big)
        .into_iter()
        .map(|(off, len)| (websnap_core::ObjectId::blob(&big[off..off + len]), len as u32))
        .collect();
    let got: Vec<_> = chunks.iter().map(|c| (c.id, c.len)).collect();
    assert_eq!(got, expected);
    let out = t.join("out");
    restore(&store, &m, &out, &RestoreOptions::default()).unwrap();
    assert_eq!(fs::read(out.join("big.bin")).unwrap(), big);
}

#[test]
fn gc_skips_a_transfer_marker_whose_manifest_never_arrived() {
    let t = TempDir::new("gc-dangling-transfer");
    let root = t.join("store");
    sample_app(&t.join("v1"), 1);
    {
        let store = store_at(&root);
        create_snapshot(&store, &t.join("v1"), &PackOptions::default()).unwrap();
        // A fetch killed while downloading the manifest leaves this behind.
        store.begin_transfer(&websnap_core::ObjectId::blob(b"never arrived")).unwrap();
    }
    // An expired lease, for the dry run below.
    fs::create_dir_all(root.join("leases")).unwrap();
    fs::write(root.join("leases").join(websnap_core::ObjectId::blob(b"leased").to_hex()), "1").unwrap();
    let store = exclusive_store_at(&root);
    let count = |d: &str| fs::read_dir(root.join(d)).map(|r| r.count()).unwrap_or(0);
    // A dry run changes nothing, stale markers included.
    store.gc(GcOptions { dry_run: true, keep_last: None }).unwrap();
    assert_eq!((count("transfers"), count("leases")), (1, 1));
    store.gc(GcOptions { dry_run: false, keep_last: None }).unwrap();
    assert_eq!(count("leases"), 0);
}

#[test]
fn gc_keeps_the_release_to_roll_back_to_over_one_never_activated() {
    use websnap_core::deploy::ReleaseRoot;
    let t = TempDir::new("gc-rollback");
    let rr = ReleaseRoot::new(t.join("site"));
    fs::create_dir_all(rr.root()).unwrap();
    let opts = websnap_core::StoreOptions { durable: false, ..Default::default() };
    let mut ids = Vec::new();
    {
        let store = rr.open_store(websnap_core::store::Access::Shared, opts.clone()).unwrap();
        for v in 1..=4 {
            sample_app(&t.join(&format!("v{v}")), v);
            let id =
                create_snapshot(&store, &t.join(&format!("v{v}")), &PackOptions::default()).unwrap().0.snapshot_id();
            // v3 arrives but is never activated (a hook quarantined it, say).
            if v != 3 {
                rr.activate(&store, &id, false).unwrap();
            }
            ids.push(id);
        }
    }
    {
        let store = rr.open_store(websnap_core::store::Access::Exclusive, opts.clone()).unwrap();
        store.gc(GcOptions { dry_run: false, keep_last: Some(2) }).unwrap();
        assert!(!store.has_snapshot(&ids[2]), "the never-activated release goes first");
    }
    let store = rr.open_store(websnap_core::store::Access::Shared, opts).unwrap();
    let previous = rr.previous(&store).unwrap().unwrap();
    assert_eq!(previous, ids[1]);
    rr.activate(&store, &previous, false).unwrap();
    assert_eq!(rr.current().unwrap(), Some(ids[1]));
}

#[test]
fn signing_keys_are_left_out_or_flagged() {
    let t = TempDir::new("keys");
    let src = t.join("src");
    let key = websnap_core::sign::SecretKey::generate().unwrap();
    write(&src, "index.html", b"<p>hi</p>");
    write(&src, "release.key", key.to_secret_string().as_bytes());
    write(&src, "notes/signing.txt", key.to_secret_string().as_bytes());
    let store = store_at(&t.join("store"));
    let (m, report) = create_snapshot(&store, &src, &PackOptions::default()).unwrap();
    assert_eq!(report.excluded, vec!["release.key".to_string()]);
    assert_eq!(report.suspicious, vec!["notes/signing.txt".to_string()]);
    assert!(!m.entries.iter().any(|e| e.path == b"release.key"));
}

#[test]
fn commits_wait_for_writes_in_flight() {
    // Writers on one store race a thread committing over and over: every
    // write lands, nothing deadlocks, and the last commit leaves no open
    // session behind.
    let t = TempDir::new("commit-race");
    let store = std::sync::Arc::new(
        websnap_core::Store::open_with(t.join("store"), websnap_core::store::Access::Shared, Default::default())
            .unwrap(),
    );
    assert!(store.durable());
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let committer = {
        let (store, stop) = (store.clone(), stop.clone());
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                store.commit().unwrap();
            }
        })
    };
    let writers: Vec<_> = (0..8u64)
        .map(|w| {
            let store = store.clone();
            std::thread::spawn(move || {
                for i in 0..100u64 {
                    let data = noise(2048, w * 1000 + i);
                    let id = websnap_core::ObjectId::blob(&data);
                    store.put_blob(&id, &data, websnap_core::store::Compression::Auto).unwrap();
                }
            })
        })
        .collect();
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    committer.join().unwrap();
    store.commit().unwrap();
    assert_eq!(fs::read_dir(t.join("store/sessions")).unwrap().count(), 0);
    for w in 0..8u64 {
        for i in 0..100u64 {
            let data = noise(2048, w * 1000 + i);
            assert_eq!(store.get_blob(&websnap_core::ObjectId::blob(&data)).unwrap(), data);
        }
    }
}
