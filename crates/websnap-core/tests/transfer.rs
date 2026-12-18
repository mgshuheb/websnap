mod common;

use std::io::Write;

use common::*;
use websnap_core::deploy::ReleaseRoot;
use websnap_core::protocol::{Conn, Hello, Message, WireObject};
use websnap_core::sync::{self, ReceiveOptions};
use websnap_core::{Error, ObjectId, PackOptions, Store, create_snapshot};

fn retained_manifest(store: &Store, snapshot: &ObjectId) -> websnap_core::Manifest {
    store.get_manifest(&store.get_descriptor(snapshot).unwrap().manifest).unwrap()
}

#[test]
fn incremental_and_identical_transfers() {
    let t = TempDir::new("sync");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (m1, _) = create_snapshot(&src, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&src, &t.join("v2"), &PackOptions::default()).unwrap();

    let cold = sync::push_local(&src, &dst, &m1.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    assert_eq!(cold.reused_bytes, 0);
    assert!(dst.has_snapshot(&m1.snapshot_id()));

    let warm = sync::push_local(&src, &dst, &m2.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    assert!(warm.payload_bytes * 20 < cold.payload_bytes, "{warm:?} vs {cold:?}");
    assert!(warm.reused_bytes > warm.artifact_bytes * 8 / 10);

    let same = sync::push_local(&src, &dst, &m2.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    assert!(same.up_to_date);
    assert_eq!(same.payload_bytes, 0);
    assert_eq!(same.objects_sent, 0);
    assert!(same.protocol_bytes > 0 && same.protocol_bytes < 4096, "{same:?}");

    let out = t.join("out");
    websnap_core::restore(&dst, &retained_manifest(&dst, &m2.snapshot_id()), &out, &Default::default()).unwrap();
    assert_eq!(scan_id(&out), m2.snapshot_id());
}

#[test]
fn transfer_reuses_content_from_any_retained_version() {
    let t = TempDir::new("sync-multi");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    for v in 1..=4 {
        sample_app(&t.join(&format!("v{v}")), v);
    }
    let ids: Vec<_> =
        (1..=4).map(|v| create_snapshot(&src, &t.join(&format!("v{v}")), &PackOptions::default()).unwrap().0).collect();
    // Destination only ever received v1; v4 must still be incremental.
    sync::push_local(&src, &dst, &ids[0].snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    let r = sync::push_local(&src, &dst, &ids[3].snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    assert!(r.objects_sent <= 3, "{r:?}");
}

/// Fails every write after a byte budget is used up, like a dropped link.
struct Cut<W> {
    inner: W,
    budget: usize,
}

impl<W: Write> Write for Cut<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.budget == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "link cut"));
        }
        let n = buf.len().min(self.budget);
        self.budget -= n;
        self.inner.write(&buf[..n])
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[test]
fn interrupted_transfer_resumes_without_resending() {
    let t = TempDir::new("sync-resume");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    let dir = t.join("app");
    for i in 0..40 {
        write(&dir, &format!("asset{i}.bin"), &noise(200_000, i));
    }
    let (m, _) = create_snapshot(&src, &dir, &PackOptions::default()).unwrap();
    let total = m.stats().bytes as usize;

    let (r1, w1) = std::io::pipe().unwrap();
    let (r2, w2) = std::io::pipe().unwrap();
    let first = std::thread::scope(|s| {
        let server = s.spawn(|| {
            let mut c = Conn::new(r1, w2);
            sync::serve(&mut c, &dst, &ReceiveOptions::default())
        });
        let mut c = Conn::new(r2, Cut { inner: w1, budget: total * 3 / 4 });
        let r = sync::push(&mut c, &src, &m.snapshot_id(), false);
        drop(c);
        (r, server.join().unwrap())
    });
    assert!(first.0.is_err() && first.1.is_err());
    assert!(!dst.has_snapshot(&m.snapshot_id()), "incomplete snapshots are never published");
    let stored_after_cut = m.unique_blobs().iter().filter(|(id, _)| dst.has_blob(id)).count();
    assert!(stored_after_cut > 0);

    let second = sync::push_local(&src, &dst, &m.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    assert_eq!(second.objects_sent as usize, m.unique_blobs().len() - stored_after_cut);
    assert!(second.reused_bytes > 0);
    assert!(dst.has_snapshot(&m.snapshot_id()));
}

#[test]
fn receiver_rejects_malicious_sender() {
    let t = TempDir::new("sync-evil");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    write(&t.join("app"), "a.txt", b"real content");
    let (m, _) = create_snapshot(&src, &t.join("app"), &PackOptions::default()).unwrap();
    let desc = src.get_descriptor(&m.snapshot_id()).unwrap();
    let manifest_bytes = src.get_manifest_bytes(&desc.manifest).unwrap();
    let (real_id, _) = m.unique_blobs()[0];

    for attack in ["wrong-bytes", "unrequested"] {
        let (r1, w1) = std::io::pipe().unwrap();
        let (r2, w2) = std::io::pipe().unwrap();
        let result = std::thread::scope(|s| {
            let server = s.spawn(|| sync::serve(&mut Conn::new(r1, w2), &dst, &ReceiveOptions::default()));
            let mut c = Conn::new(r2, w1);
            c.send(&Message::Hello(Hello {
                version: 1,
                max_frame: 1 << 20,
                codecs: vec![websnap_core::codec::Codec::Raw, websnap_core::codec::Codec::Zstd],
                agent: "evil".into(),
                features: vec![],
            }))
            .unwrap();
            let _ = c.recv();
            c.send(&Message::Offer { descriptor: desc.to_json(), activate: false, name: None }).unwrap();
            let _ = c.recv(); // status
            c.send(&Message::Manifest {
                codec: websnap_core::codec::Codec::Raw,
                raw_len: manifest_bytes.len() as u64,
                payload: manifest_bytes.clone(),
                base: None,
            })
            .unwrap();
            let _ = c.recv(); // want
            let obj = match attack {
                "wrong-bytes" => WireObject {
                    id: real_id,
                    codec: websnap_core::codec::Codec::Raw,
                    raw_len: 12,
                    payload: b"evil content".to_vec(),
                },
                _ => WireObject {
                    id: ObjectId::blob(b"x"),
                    codec: websnap_core::codec::Codec::Raw,
                    raw_len: 1,
                    payload: b"x".to_vec(),
                },
            };
            let _ = c.send(&Message::Objects(vec![obj]));
            let _ = c.send(&Message::Done);
            drop(c);
            server.join().unwrap()
        });
        assert!(result.is_err(), "{attack}");
        assert!(!dst.has_snapshot(&m.snapshot_id()));
        assert!(!dst.has_blob(&ObjectId::blob(b"x")));
        assert!(!dst.has_blob(&real_id) || dst.get_blob(&real_id).unwrap() == b"real content");
    }
}

#[test]
fn signature_policy_is_enforced_by_receiver() {
    let t = TempDir::new("sync-sign");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    write(&t.join("app"), "a.txt", b"x");
    let (m, _) = create_snapshot(&src, &t.join("app"), &PackOptions::default()).unwrap();
    let key = websnap_core::sign::SecretKey::generate().unwrap();
    let opts = ReceiveOptions { trusted_keys: vec![key.public()], ..Default::default() };
    let err = sync::push_local(&src, &dst, &m.snapshot_id(), &opts, false).unwrap_err();
    assert_eq!(err.kind(), websnap_core::ErrorKind::Authentication, "{err}");
    assert!(err.to_string().contains("not signed by a trusted key"), "{err}");
    let mut d = src.get_descriptor(&m.snapshot_id()).unwrap();
    d.signatures.push(key.sign(&m.snapshot_id()));
    src.put_descriptor(&d).unwrap();
    sync::push_local(&src, &dst, &m.snapshot_id(), &opts, false).unwrap();
}

#[test]
fn activation_and_rollback() {
    let t = TempDir::new("deploy");
    let src = store_at(&t.join("src"));
    let root = ReleaseRoot::new(t.join("site"));
    std::fs::create_dir_all(root.root()).unwrap();
    let dst = root
        .open_store(
            websnap_core::store::Access::Shared,
            websnap_core::StoreOptions { durable: false, ..Default::default() },
        )
        .unwrap();
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (m1, _) = create_snapshot(&src, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&src, &t.join("v2"), &PackOptions::default()).unwrap();
    let opts = ReceiveOptions { release_root: Some(root.root().to_path_buf()), ..Default::default() };
    let r = sync::push_local(&src, &dst, &m1.snapshot_id(), &opts, true).unwrap();
    assert!(r.activated);
    assert_eq!(root.current().unwrap(), Some(m1.snapshot_id()));
    sync::push_local(&src, &dst, &m2.snapshot_id(), &opts, true).unwrap();
    assert_eq!(scan_id(&root.current_dir().unwrap().unwrap()), m2.snapshot_id());

    // Rolling back reuses the materialized release; nothing is transferred.
    let prev = root.previous(&dst).unwrap().unwrap();
    assert_eq!(prev, m1.snapshot_id());
    let a = root.activate(&dst, &prev, false).unwrap();
    assert!(!a.materialized);
    assert_eq!(scan_id(&root.current_dir().unwrap().unwrap()), m1.snapshot_id());
    // A tampered release is not activated silently.
    std::fs::write(root.release_dir(&m2.snapshot_id()).join("index.html"), b"defaced").unwrap();
    assert!(root.activate(&dst, &m2.snapshot_id(), false).is_err());
    assert_eq!(root.current().unwrap(), Some(m1.snapshot_id()));
    // Nor by pushing it again: the receiver checks it as a bucket sync would.
    let e = sync::push_local(&src, &dst, &m2.snapshot_id(), &opts, true).unwrap_err();
    assert!(e.to_string().contains("was modified"), "{e}");
    assert_eq!(root.current().unwrap(), Some(m1.snapshot_id()));
}

#[test]
fn manifest_is_sent_as_delta_against_a_held_release() {
    let t = TempDir::new("sync-mdelta");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    let dir = t.join("app");
    for i in 0..3000 {
        write(&dir, &format!("pages/p{i:04}.html"), format!("<p>{i}</p>").as_bytes());
    }
    let (m1, _) = create_snapshot(&src, &dir, &PackOptions::default()).unwrap();
    write(&dir, "pages/p0042.html", b"<p>changed</p>");
    let (m2, _) = create_snapshot(&src, &dir, &PackOptions::default()).unwrap();
    let first = sync::push_local(&src, &dst, &m1.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    let second = sync::push_local(&src, &dst, &m2.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
    assert!(second.manifest_bytes * 20 < first.manifest_bytes, "{} vs {}", second.manifest_bytes, first.manifest_bytes);
    assert_eq!(dst.get_manifest(&dst.get_descriptor(&m2.snapshot_id()).unwrap().manifest).unwrap(), m2);
}

#[test]
fn references_follow_transfers() {
    let t = TempDir::new("sync-refs");
    let src = store_at(&t.join("src"));
    let dst = store_at(&t.join("dst"));
    sample_app(&t.join("v1"), 1);
    let (m, _) = create_snapshot(&src, &t.join("v1"), &PackOptions::default()).unwrap();
    src.set_ref("web", &m.snapshot_id()).unwrap();
    let send = websnap_core::remote::send_options(&src, "web", &m.snapshot_id(), false);
    assert_eq!(send.name.as_deref(), Some("web"));
    sync::push_local(&src, &dst, &m.snapshot_id(), &ReceiveOptions::default(), send).unwrap();
    assert_eq!(dst.get_ref("web").unwrap(), Some(m.snapshot_id()));

    // Pulling by reference names the snapshot locally as well.
    let back = store_at(&t.join("back"));
    let (r1, w1) = std::io::pipe().unwrap();
    let (r2, w2) = std::io::pipe().unwrap();
    std::thread::scope(|s| {
        s.spawn(|| sync::serve(&mut Conn::new(r1, w2), &dst, &ReceiveOptions::default()));
        sync::pull(&mut Conn::new(r2, w1), &back, "web", &ReceiveOptions::default()).unwrap();
    });
    assert_eq!(back.get_ref("web").unwrap(), Some(m.snapshot_id()));

    // An invalid name is rejected before any content is accepted.
    let bad = sync::SendOptions { name: Some("../x".into()), ..Default::default() };
    let other = store_at(&t.join("other"));
    assert!(sync::push_local(&src, &other, &m.snapshot_id(), &ReceiveOptions::default(), bad).is_err());
    assert!(!other.has_snapshot(&m.snapshot_id()));
}

#[test]
fn packed_batches_reconstruct_identically() {
    use websnap_core::sync::{Packing, SendOptions};
    let t = TempDir::new("packed");
    let src = store_at(&t.join("src"));
    sample_app(&t.join("v1"), 1);
    let (m, _) = create_snapshot(&src, &t.join("v1"), &PackOptions::default()).unwrap();
    let id = m.snapshot_id();

    let plain = store_at(&t.join("plain"));
    let send = SendOptions { packing: Packing::Never, ..Default::default() };
    let unpacked = sync::push_local(&src, &plain, &id, &ReceiveOptions::default(), send).unwrap();

    let dst = store_at(&t.join("dst"));
    let send = SendOptions { packing: Packing::Always, ..Default::default() };
    let packed = sync::push_local(&src, &dst, &id, &ReceiveOptions::default(), send).unwrap();
    assert_eq!(packed.objects_sent, unpacked.objects_sent);
    assert!(packed.payload_bytes < unpacked.payload_bytes, "{packed:?} vs {unpacked:?}");
    assert!(dst.verify_all(false).unwrap().corrupt.is_empty());
    let out = t.join("out");
    websnap_core::restore(&dst, &retained_manifest(&dst, &id), &out, &Default::default()).unwrap();
    assert_eq!(scan_id(&out), id);
}

#[test]
fn packed_frames_are_bounded() {
    use websnap_core::codec::Codec;
    // A small payload that claims to expand past the frame limit.
    let bomb = Message::Packed { codec: Codec::Zstd, raw_len: 1 << 40, payload: vec![0; 16] };
    let mut wire = Vec::new();
    Conn::new(std::io::empty(), &mut wire).send(&bomb).unwrap();
    let err = Conn::new(&wire[..], std::io::sink()).recv().unwrap_err();
    assert!(matches!(err, Error::Protocol(_)), "{err}");
}

#[cfg(unix)]
#[test]
fn activation_recycles_the_oldest_release_and_distrusts_its_contents() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let t = TempDir::new("recycle");
    let src = store_at(&t.join("src"));
    let root = ReleaseRoot::new(t.join("site")).with_keep_releases(3);
    std::fs::create_dir_all(root.root()).unwrap();
    let dst = root
        .open_store(
            websnap_core::store::Access::Shared,
            websnap_core::StoreOptions { durable: false, ..Default::default() },
        )
        .unwrap();
    let mut ids = Vec::new();
    for v in 1..=5 {
        sample_app(&t.join(&format!("v{v}")), v);
        let (m, _) = create_snapshot(&src, &t.join(&format!("v{v}")), &PackOptions::default()).unwrap();
        sync::push_local(&src, &dst, &m.snapshot_id(), &ReceiveOptions::default(), false).unwrap();
        ids.push(m.snapshot_id());
    }
    let releases = || {
        let mut v: Vec<String> = std::fs::read_dir(t.join("site/releases"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.retain(|n| !n.starts_with('.'));
        v.sort();
        v
    };
    for id in &ids[..3] {
        let r = root.activate(&dst, id, false).unwrap();
        assert!(r.materialized && r.recycled.is_none());
    }
    assert_eq!(releases().len(), 3);

    // Tamper with the oldest release, which the next activation recycles:
    // modified content, an extra file, a hard link, a directory replaced by a
    // symlink to the outside, and a changed mode.
    let old = root.release_dir(&ids[0]);
    let outside = t.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("secret"), b"keep me").unwrap();
    std::fs::write(old.join("index.html"), b"defaced").unwrap();
    std::fs::write(old.join("extra.txt"), b"left behind").unwrap();
    std::fs::remove_dir(old.join("assets/emptydir")).unwrap();
    symlink(&outside, old.join("assets/emptydir")).unwrap();
    let file = old.join("assets/vendor.js");
    std::fs::hard_link(&file, outside.join("linked")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o777)).unwrap();
    // An intact file that others may write to is not reused: whoever can
    // write to it could change the live release later.
    use std::os::unix::fs::MetadataExt;
    let logo = old.join("assets/empty.txt");
    std::fs::set_permissions(&logo, std::fs::Permissions::from_mode(0o666)).unwrap();
    let logo_ino = std::fs::metadata(&logo).unwrap().ino();
    // Held open so the filesystem cannot hand its inode number to a new file.
    let _held = std::fs::File::open(&logo).unwrap();

    let r = root.activate(&dst, &ids[3], false).unwrap();
    let new_logo = std::fs::metadata(root.release_dir(&ids[3]).join("assets/empty.txt")).unwrap();
    assert_ne!(new_logo.ino(), logo_ino, "a group-writable file was reused");
    assert_eq!(new_logo.mode() & 0o777, 0o644);
    for d in ["", "assets", "assets/emptydir"] {
        let m = std::fs::metadata(root.release_dir(&ids[3]).join(d)).unwrap();
        assert_eq!(m.mode() & 0o777, 0o755, "directory {d:?}");
    }
    assert_eq!(r.recycled, Some(ids[0]));
    assert!(r.written_bytes < dst.get_manifest(&dst.get_descriptor(&ids[3]).unwrap().manifest).unwrap().stats().bytes);
    assert_eq!(scan_id(&root.current_dir().unwrap().unwrap()), ids[3]);
    assert_eq!(std::fs::read(outside.join("secret")).unwrap(), b"keep me");
    assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 2, "nothing written through the planted symlink");
    assert_eq!(releases().len(), 3);
    assert!(!old.exists());

    // A link planted where a release directory would go is never activated.
    symlink(&outside, root.release_dir(&ids[4])).unwrap();
    let err = root.activate(&dst, &ids[4], false).unwrap_err().to_string();
    assert!(err.contains("not a release directory"), "{err}");
    std::fs::remove_file(root.release_dir(&ids[4])).unwrap();

    // Rollback to the previous release is instant; lowering the limit prunes.
    let prev = root.previous(&dst).unwrap().unwrap();
    assert_eq!(prev, ids[2]);
    let root = root.with_keep_releases(1);
    let r = root.activate(&dst, &prev, false).unwrap();
    assert!(!r.materialized);
    assert_eq!(r.removed.len(), 2);
    assert_eq!(releases(), vec![ids[2].to_hex()]);
    // With one directory kept, the next activation recycles nothing.
    let r = root.activate(&dst, &ids[4], false).unwrap();
    assert!(r.recycled.is_none());
    assert_eq!(releases(), vec![ids[4].to_hex()]);
    assert_eq!(scan_id(&root.current_dir().unwrap().unwrap()), ids[4]);
}

#[test]
fn activation_builds_the_release_while_objects_arrive() {
    let t = TempDir::new("streamed");
    let src = store_at(&t.join("src"));
    let root = ReleaseRoot::new(t.join("site")).with_keep_releases(2);
    std::fs::create_dir_all(root.root()).unwrap();
    let dst = root
        .open_store(
            websnap_core::store::Access::Shared,
            websnap_core::StoreOptions { durable: false, ..Default::default() },
        )
        .unwrap();
    let opts =
        ReceiveOptions { release_root: Some(root.root().to_path_buf()), keep_releases: Some(2), ..Default::default() };
    let staging_left = || {
        std::fs::read_dir(t.join("site/releases"))
            .map(|d| d.filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("staging")).count())
            .unwrap_or(0)
    };

    // An interrupted cold transfer with activation leaves no staging
    // directory and changes nothing that is published.
    let dir = t.join("big");
    for i in 0..40 {
        write(&dir, &format!("asset{i}.bin"), &noise(200_000, i));
    }
    write(&dir, "chunked/large.bin", &noise(3_000_000, 99));
    let (big, _) = create_snapshot(&src, &dir, &PackOptions::default()).unwrap();
    let (r1, w1) = std::io::pipe().unwrap();
    let (r2, w2) = std::io::pipe().unwrap();
    let total = big.stats().bytes as usize;
    std::thread::scope(|s| {
        let server = s.spawn(|| sync::serve(&mut Conn::new(r1, w2), &dst, &opts));
        let mut c = Conn::new(r2, Cut { inner: w1, budget: total / 2 });
        assert!(sync::push(&mut c, &src, &big.snapshot_id(), true).is_err());
        drop(c);
        assert!(server.join().unwrap().is_err());
    });
    assert_eq!(staging_left(), 0);
    assert_eq!(root.current().unwrap(), None);
    let r = sync::push_local(&src, &dst, &big.snapshot_id(), &opts, true).unwrap();
    assert!(r.activated && r.reused_bytes > 0);
    assert_eq!(scan_id(&root.current_dir().unwrap().unwrap()), big.snapshot_id());

    // With two releases kept, later activations recycle the older one while
    // the transfer runs.
    for v in 1..=3 {
        sample_app(&t.join(&format!("v{v}")), v);
        let (m, _) = create_snapshot(&src, &t.join(&format!("v{v}")), &PackOptions::default()).unwrap();
        sync::push_local(&src, &dst, &m.snapshot_id(), &opts, true).unwrap();
        assert_eq!(scan_id(&root.current_dir().unwrap().unwrap()), m.snapshot_id());
        let n = std::fs::read_dir(t.join("site/releases"))
            .unwrap()
            .filter(|e| !e.as_ref().unwrap().file_name().to_string_lossy().starts_with('.'))
            .count();
        assert_eq!(n, 2);
    }
    assert_eq!(staging_left(), 0);
    assert!(dst.verify_all(false).unwrap().corrupt.is_empty());
}

#[test]
fn previous_link_names_the_replaced_release_and_is_never_recycled() {
    let t = TempDir::new("previous");
    let src = store_at(&t.join("src"));
    let mut ids = Vec::new();
    for v in 1..=5 {
        sample_app(&t.join(&format!("v{v}")), v);
        let (m, _) = create_snapshot(&src, &t.join(&format!("v{v}")), &PackOptions::default()).unwrap();
        ids.push(m.snapshot_id());
    }
    let open = |name: &str, keep: usize| {
        let root = ReleaseRoot::new(t.join(name)).with_keep_releases(keep);
        std::fs::create_dir_all(root.root()).unwrap();
        let opts = websnap_core::StoreOptions { durable: false, ..Default::default() };
        let dst = root.open_store(websnap_core::store::Access::Shared, opts).unwrap();
        for id in &ids {
            sync::push_local(&src, &dst, id, &ReceiveOptions::default(), false).unwrap();
        }
        (root, dst)
    };
    let dirs = |root: &ReleaseRoot| {
        let mut v: Vec<ObjectId> = std::fs::read_dir(root.root().join("releases"))
            .unwrap()
            .filter_map(|e| ObjectId::from_hex(e.unwrap().file_name().to_str()?))
            .collect();
        v.sort();
        v
    };
    let sorted = |mut v: Vec<ObjectId>| {
        v.sort();
        v
    };

    // Three kept: previous follows each switch and resolves to a release.
    let (root, dst) = open("keep3", 3);
    root.activate(&dst, &ids[0], false).unwrap();
    assert_eq!(root.previous_release().unwrap(), None);
    for i in 1..4 {
        root.activate(&dst, &ids[i], false).unwrap();
        assert_eq!(root.current().unwrap(), Some(ids[i]));
        assert_eq!(root.previous_release().unwrap(), Some(ids[i - 1]));
        assert!(root.release_dir(&ids[i - 1]).join("index.html").is_file());
        #[cfg(unix)]
        assert!(root.root().join("previous/index.html").is_file());
    }
    // The fourth activation recycled the oldest release, not previous.
    assert_eq!(dirs(&root), sorted(vec![ids[1], ids[2], ids[3]]));
    // Rollback: the release it replaces becomes previous.
    root.activate(&dst, &ids[2], false).unwrap();
    assert_eq!((root.current().unwrap(), root.previous_release().unwrap()), (Some(ids[2]), Some(ids[3])));
    // Re-activating the current release leaves previous alone.
    root.activate(&dst, &ids[2], false).unwrap();
    assert_eq!(root.previous_release().unwrap(), Some(ids[3]));
    // Next release: ids[1] is now the oldest and not previous, so it is recycled.
    let r = root.activate(&dst, &ids[4], false).unwrap();
    assert_eq!(r.recycled, Some(ids[1]));
    assert_eq!(root.previous_release().unwrap(), Some(ids[2]));
    assert_eq!(dirs(&root), sorted(vec![ids[2], ids[3], ids[4]]));

    // Two kept: previous is the only other release, so nothing is recycled.
    let (root, dst) = open("keep2", 2);
    for id in &ids[..3] {
        let r = root.activate(&dst, id, false).unwrap();
        assert_eq!(r.recycled, None);
    }
    assert_eq!(root.previous_release().unwrap(), Some(ids[1]));
    assert_eq!(dirs(&root), sorted(vec![ids[1], ids[2]]));

    // One kept: no previous link.
    let (root, dst) = open("keep1", 1);
    for id in &ids[..2] {
        root.activate(&dst, id, false).unwrap();
    }
    assert!(root.root().join("previous").symlink_metadata().is_err());
    assert_eq!(dirs(&root), vec![ids[1]]);
}
