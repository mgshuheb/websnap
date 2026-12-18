#![cfg(feature = "http")]
//! Mesh: authenticated, group-scoped peer distribution between real servers
//! on loopback.

mod common;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::*;
use websnap_core::bucket::{self, Bucket, DirBucket};
use websnap_core::control::Control;
use websnap_core::mesh::issue::{self, Issued};
use websnap_core::mesh::tls::Credentials;
use websnap_core::mesh::{self, MeshBucket, MeshOptions, Neighbour, Origin, Peer, Role, ServeOptions, ServerStats};
use websnap_core::sign::TrustPolicy;
use websnap_core::{ErrorKind, Manifest, ObjectId, PackOptions, RestoreOptions, Store, create_snapshot, restore};

const GROUP: &str = "production";

struct Ca {
    cert: Issued,
}

impl Ca {
    fn new(group: &str) -> Ca {
        Ca { cert: issue::new_ca(group, 30).unwrap() }
    }

    /// A credentials directory for node `name`.
    fn node(&self, dir: &Path, name: &str, valid: Duration) -> (PathBuf, Issued) {
        let n = issue::issue_node(&self.cert.cert_pem, &self.cert.key_pem, name, valid).unwrap();
        let d = dir.join(format!("creds-{name}"));
        issue::write_node_dir(&d, &self.cert.cert_pem, &n).unwrap();
        (d, n)
    }

    fn creds(&self, dir: &Path, name: &str) -> Arc<Credentials> {
        Arc::new(Credentials::load(self.node(dir, name, Duration::from_secs(3600)).0).unwrap())
    }
}

/// A mesh server running on loopback until dropped.
struct Server {
    addr: String,
    control: Control,
    stats: Arc<ServerStats>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.control.cancel();
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

fn start(store_root: &Path, creds: Arc<Credentials>, group: &str, name: &str) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let control = Control::new();
    let stats = Arc::new(ServerStats::default());
    let (c, s, root, opts) = (control.clone(), stats.clone(), store_root.to_path_buf(), ServeOptions::new(group, name));
    let thread = std::thread::spawn(move || {
        let open = || Store::open(&root);
        let r = mesh::serve(&open, &creds, listener, &opts, &s, &c);
        assert!(r.is_ok() || r.as_ref().unwrap_err().kind() == ErrorKind::Cancelled, "{r:?}");
    });
    Server { addr, control, stats, thread: Some(thread) }
}

struct Fixture {
    t: TempDir,
    ca: Ca,
    manifest: Manifest,
    bucket: PathBuf,
}

/// A release published to a directory bucket.
fn fixture(name: &str) -> Fixture {
    let t = TempDir::new(name);
    let src = t.join("src");
    sample_app(&src, 1);
    for i in 0..40 {
        write(&src, &format!("assets/chunk{i}.bin"), &noise(40 << 10, 100 + i));
    }
    write(&src, "assets/big.bin", &noise(3 << 20, 7));
    let publisher = store_at(&t.join("publisher"));
    let (manifest, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let bucket = t.join("bucket");
    bucket::publish(&publisher, &DirBucket::new(&bucket), &manifest.snapshot_id(), Some("main"), &Default::default())
        .unwrap();
    Fixture { t, ca: Ca::new(GROUP), manifest, bucket }
}

fn key(m: &Manifest) -> String {
    format!("snapshots/{}.snap.json", m.snapshot_id().to_hex())
}

fn peer(name: &str, s: &Server, creds: &Arc<Credentials>) -> Arc<Peer> {
    Arc::new(Peer::new(name, &s.addr, creds.clone()).unwrap())
}

fn neighbour(name: &str, s: &Server, creds: &Arc<Credentials>, seed: bool) -> Neighbour {
    Neighbour { peer: peer(name, s, creds), region: None, seed }
}

fn opts(role: Role, fallback: bool) -> MeshOptions {
    MeshOptions {
        role,
        origin_fallback: fallback,
        stall: Duration::from_secs(2),
        admit_to: Some(GROUP.into()),
        ..Default::default()
    }
}

fn check_restores(store: &Store, m: &Manifest, out: &Path) {
    restore(store, m, out, &RestoreOptions::default()).unwrap();
    assert_eq!(scan_id(out), m.snapshot_id());
}

#[test]
fn a_seed_fetches_from_the_origin_and_peers_from_the_seed() {
    let f = fixture("mesh-seed");
    let m = &f.manifest;
    let (a_root, b_root) = (f.t.join("a"), f.t.join("b"));
    let (a_creds, b_creds) = (f.ca.creds(f.t.path(), "node-a"), f.ca.creds(f.t.path(), "node-b"));
    let a_server = start(&a_root, a_creds.clone(), GROUP, "node-a");
    let b_server = start(&b_root, b_creds.clone(), GROUP, "node-b");

    // The seed: nothing to get from node-b yet, so everything from the origin.
    let a = store_at(&a_root);
    let mesh_a = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![neighbour("node-b", &b_server, &a_creds, false)],
        opts(Role::Seed, true),
    );
    bucket::fetch(&a, &mesh_a, &key(m), Some(&m.snapshot_id().to_hex()), None, &TrustPolicy::default()).unwrap();
    let sa = mesh_a.stats();
    assert!(sa.origin_bytes > 0);
    assert_eq!(sa.peer_bytes, 0);
    check_restores(&a, m, &f.t.join("out-a"));

    // A peer that may not use the origin gets everything from the seed,
    // descriptor and manifest included.
    let b = store_at(&b_root);
    let mesh_b = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(f.t.join("no-such-bucket")))),
        vec![neighbour("node-a", &a_server, &b_creds, true)],
        opts(Role::Peer, false),
    );
    let r = bucket::fetch(&b, &mesh_b, &key(m), Some(&m.snapshot_id().to_hex()), None, &TrustPolicy::default());
    r.unwrap();
    let sb = mesh_b.stats();
    assert_eq!(sb.origin_bytes, 0, "{sb:?}");
    assert!(sb.peer_bytes > 0);
    assert_eq!(sb.verification_failures, 0);
    check_restores(&b, m, &f.t.join("out-b"));
    // Several small objects went in one request.
    let objects = m.unique_blobs().len() as u64;
    let requests: u64 = sb.sources.iter().map(|s| s.requests).sum();
    assert!(requests < objects, "{requests} requests for {objects} objects");
    assert!(a_server.stats.snapshot().sent_bytes >= sb.peer_bytes);
}

#[test]
fn objects_are_served_while_the_rest_is_still_arriving() {
    let f = fixture("mesh-partial");
    let m = &f.manifest;
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    // Node A holds the manifest and half of the objects, as mid-transfer.
    let publisher = Store::open(f.t.join("publisher")).unwrap();
    a.put_manifest(m).unwrap();
    let blobs = m.unique_blobs();
    for (id, _) in blobs.iter().step_by(2) {
        a.put_blob(id, &publisher.get_blob(id).unwrap(), websnap_core::store::Compression::Auto).unwrap();
    }
    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    assert!(!a.has_snapshot(&m.snapshot_id()));
    let a_server = start(&a_root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");

    let b_creds = f.ca.creds(f.t.path(), "node-b");
    let b = store_at(&f.t.join("b"));
    let mesh_b = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![neighbour("node-a", &a_server, &b_creds, false)],
        MeshOptions { stall: Duration::from_millis(300), ..opts(Role::Peer, true) },
    );
    bucket::fetch(&b, &mesh_b, &key(m), None, None, &TrustPolicy::default()).unwrap();
    let s = mesh_b.stats();
    assert!(s.peer_bytes > 0 && s.origin_bytes > 0, "{s:?}");
    check_restores(&b, m, &f.t.join("out"));
}

#[test]
fn connections_without_a_certificate_from_the_group_are_refused() {
    let f = fixture("mesh-auth");
    let m = &f.manifest;
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    bucket::fetch(&a, &DirBucket::new(&f.bucket), &key(m), None, None, &TrustPolicy::default()).unwrap();
    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    let server = start(&a_root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");

    // A member of the group can read.
    let member = Peer::new("node-a", &server.addr, f.ca.creds(f.t.path(), "member")).unwrap();
    assert!(member.descriptor(&m.snapshot_id()).unwrap().is_some());

    // Another group's CA, even with the same node names.
    let other = Ca::new("staging");
    let outsider = Peer::new("node-a", &server.addr, other.creds(f.t.path(), "member")).unwrap();
    let e = outsider.descriptor(&m.snapshot_id()).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Transport, "{e}");

    // Plain TCP, no TLS.
    {
        use std::io::{Read, Write};
        let mut s = std::net::TcpStream::connect(&server.addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.write_all(format!("GET /v1/snapshots/{} HTTP/1.1\r\n\r\n", m.snapshot_id().to_hex()).as_bytes()).unwrap();
        let mut buf = Vec::new();
        let _ = s.read_to_end(&mut buf);
        assert!(!String::from_utf8_lossy(&buf).contains("websnap-snapshot"));
    }

    // A server must be the node it is expected to be: a group member's
    // certificate for another name does not pass as node-a.
    let impostor_root = f.t.join("impostor");
    let impostor = start(&impostor_root, f.ca.creds(f.t.path(), "node-z"), GROUP, "node-z");
    let fooled = Peer::new("node-a", &impostor.addr, f.ca.creds(f.t.path(), "member2")).unwrap();
    assert!(fooled.info().is_err());

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while server.stats.snapshot().rejected < 2 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(server.stats.snapshot().rejected >= 2, "{:?}", server.stats.snapshot());
}

#[test]
fn a_handshake_sent_a_byte_at_a_time_is_cut_off() {
    use std::io::{Read, Write};
    let f = fixture("mesh-trickle");
    let root = f.t.join("a");
    store_at(&root);
    let server = start(&root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");

    // The start of a TLS record promising 16 KiB, then one byte every 200 ms:
    // always something new, never a complete message.
    let mut s = std::net::TcpStream::connect(&server.addr).unwrap();
    s.write_all(&[0x16, 0x03, 0x01, 0x40, 0x00]).unwrap();
    s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let start = std::time::Instant::now();
    let closed = loop {
        assert!(start.elapsed() < Duration::from_secs(20), "the server kept the handshake open");
        if s.write_all(&[0]).is_err() {
            break start.elapsed();
        }
        match s.read(&mut [0; 64]) {
            Ok(0) => break start.elapsed(),
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            _ => break start.elapsed(),
        }
    };
    assert!(closed >= Duration::from_secs(9), "closed after {closed:?}");
    assert!(server.stats.snapshot().rejected >= 1);
}

#[test]
fn expired_and_revoked_certificates_are_refused() {
    let f = fixture("mesh-expiry");
    let m = &f.manifest;
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    bucket::fetch(&a, &DirBucket::new(&f.bucket), &key(m), None, None, &TrustPolicy::default()).unwrap();
    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    let (a_dir, _) = f.ca.node(f.t.path(), "node-a", Duration::from_secs(3600));
    let server = start(&a_root, Arc::new(Credentials::load(&a_dir).unwrap()), GROUP, "node-a");

    // Expired: issued with a validity that has passed (not_before is set a
    // few minutes back, so a short validity is already over).
    let (old, _) = f.ca.node(f.t.path(), "old", Duration::from_secs(1));
    std::thread::sleep(Duration::from_secs(2));
    let expired = Peer::new("node-a", &server.addr, Arc::new(Credentials::load(&old).unwrap())).unwrap();
    assert!(expired.info().is_err());

    // Revoked: the server's revocation list names the client's serial. The
    // server notices the new list without a restart.
    let (gone_dir, gone) = f.ca.node(f.t.path(), "gone", Duration::from_secs(3600));
    let gone_peer = Peer::new("node-a", &server.addr, Arc::new(Credentials::load(&gone_dir).unwrap())).unwrap();
    assert!(gone_peer.info().is_ok());
    let crl = issue::revocation_list(&f.ca.cert.cert_pem, &f.ca.cert.key_pem, std::slice::from_ref(&gone.serial), 1, 7)
        .unwrap();
    std::fs::write(a_dir.join("crl.pem"), crl).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    let gone_again = Peer::new("node-a", &server.addr, Arc::new(Credentials::load(&gone_dir).unwrap())).unwrap();
    assert!(gone_again.info().is_err());
    // Others are unaffected.
    let fine = Peer::new("node-a", &server.addr, f.ca.creds(f.t.path(), "fine")).unwrap();
    assert!(fine.info().is_ok());
}

#[test]
fn only_content_admitted_to_the_group_is_served() {
    let f = fixture("mesh-scope");
    let m = &f.manifest;
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    bucket::fetch(&a, &DirBucket::new(&f.bucket), &key(m), None, None, &TrustPolicy::default()).unwrap();
    // A second snapshot in the same store, admitted to another group only.
    let src2 = f.t.join("src2");
    sample_app(&src2, 2);
    write(&src2, "secret.txt", b"another tenant's content");
    let (m2, _) = create_snapshot(&a, &src2, &PackOptions::default()).unwrap();
    mesh::admit(&a, "staging", &websnap_core::Descriptor::for_manifest(&m2)).unwrap();
    let server = start(&a_root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");
    let client = Peer::new("node-a", &server.addr, f.ca.creds(f.t.path(), "member")).unwrap();

    // Nothing is admitted to this group yet: knowing hashes reads nothing.
    let ids: Vec<ObjectId> = m.unique_blobs().into_iter().map(|(id, _)| id).collect();
    assert!(client.descriptor(&m.snapshot_id()).unwrap().is_none());
    assert!(client.manifest(&m.id(), 1 << 20).unwrap().is_none());
    assert!(client.have(&m.snapshot_id(), &ids).unwrap().is_none());
    assert!(
        client
            .objects(&m.snapshot_id(), &ids[..1], 1 << 20)
            .unwrap()
            .iter()
            .all(|o| matches!(o, mesh::Fetched::Missing))
    );
    assert!(client.info().unwrap().snapshots.is_empty());

    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    assert!(client.descriptor(&m.snapshot_id()).unwrap().is_some());
    assert!(client.have(&m.snapshot_id(), &ids).unwrap().unwrap().iter().all(|&h| h));
    // The other group's snapshot stays unreachable, by its own id or by
    // asking for its objects under an admitted snapshot.
    let secret: Vec<ObjectId> =
        m2.unique_blobs().into_iter().map(|(id, _)| id).filter(|id| !ids.contains(id)).collect();
    assert!(!secret.is_empty());
    assert!(client.descriptor(&m2.snapshot_id()).unwrap().is_none());
    assert!(client.manifest(&m2.id(), 1 << 20).unwrap().is_none());
    assert!(client.have(&m.snapshot_id(), &secret).unwrap().unwrap().iter().all(|&h| !h));
    let got = client.objects(&m.snapshot_id(), &secret, 1 << 20).unwrap();
    assert!(got.iter().all(|o| matches!(o, mesh::Fetched::Missing)));
    let info = client.info().unwrap();
    assert_eq!(info.snapshots.len(), 1);
    assert_eq!(info.snapshots[0].snapshot, m.snapshot_id());
}

#[test]
fn a_peer_sending_bad_content_is_dropped_and_others_are_used() {
    let f = fixture("mesh-corrupt");
    let m = &f.manifest;
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    bucket::fetch(&a, &DirBucket::new(&f.bucket), &key(m), None, None, &TrustPolicy::default()).unwrap();
    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    // Damage every object node-a holds: same names, wrong bytes.
    drop(a);
    for shard in std::fs::read_dir(a_root.join("objects")).unwrap() {
        for obj in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            let p = obj.unwrap().path();
            let mut b = std::fs::read(&p).unwrap();
            if b.is_empty() {
                continue;
            }
            let last = b.len() - 1;
            b[last] ^= 0xff;
            std::fs::write(&p, b).unwrap();
        }
    }
    let server = start(&a_root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");
    let b_creds = f.ca.creds(f.t.path(), "node-b");
    let b = store_at(&f.t.join("b"));
    let mesh_b = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![neighbour("node-a", &server, &b_creds, true)],
        MeshOptions { stall: Duration::from_millis(300), ..opts(Role::Peer, true) },
    );
    bucket::fetch(&b, &mesh_b, &key(m), None, None, &TrustPolicy::default()).unwrap();
    check_restores(&b, m, &f.t.join("out"));
    let s = mesh_b.stats();
    assert!(s.origin_bytes > 0);
    // The damaged batch was rejected and node-a dropped after it.
    assert!(s.verification_failures > 0, "{s:?}");
    let a = s.sources.iter().find(|x| x.name == "node-a").unwrap();
    assert!(a.requests <= 4, "{a:?}");
}

#[test]
fn a_dead_seed_is_replaced_by_the_origin_or_the_fetch_fails_cleanly() {
    let f = fixture("mesh-dead-seed");
    let m = &f.manifest;
    let creds = f.ca.creds(f.t.path(), "node-b");
    // A seed that is not running.
    let dead = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_addr = dead.local_addr().unwrap().to_string();
    drop(dead);
    let dead_seed = || Neighbour {
        peer: Arc::new(Peer::new("node-a", &dead_addr, creds.clone()).unwrap()),
        region: None,
        seed: true,
    };

    // Without origin fallback nothing can supply the objects: the fetch
    // fails, says what is missing, and publishes nothing.
    let b1 = store_at(&f.t.join("b1"));
    let strict = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![dead_seed()],
        MeshOptions { stall: Duration::from_millis(300), ..opts(Role::Peer, false) },
    );
    let e = bucket::fetch(&b1, &strict, &key(m), None, None, &TrustPolicy::default()).unwrap_err();
    assert!(e.to_string().contains("no reachable source"), "{e}");
    assert!(!b1.has_snapshot(&m.snapshot_id()));

    // With it, the node falls back to the origin.
    let b2 = store_at(&f.t.join("b2"));
    let lenient = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![dead_seed()],
        MeshOptions { stall: Duration::from_millis(300), ..opts(Role::Peer, true) },
    );
    bucket::fetch(&b2, &lenient, &key(m), None, None, &TrustPolicy::default()).unwrap();
    check_restores(&b2, m, &f.t.join("out"));
    assert_eq!(lenient.stats().peer_bytes, 0);
}

#[test]
fn a_mesh_node_can_be_the_origin() {
    let f = fixture("mesh-origin-node");
    let m = &f.manifest;
    // The distributing machine serves the snapshot itself.
    let o_root = f.t.join("origin");
    let o = store_at(&o_root);
    bucket::fetch(&o, &DirBucket::new(&f.bucket), &key(m), None, None, &TrustPolicy::default()).unwrap();
    mesh::admit(&o, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    let server = start(&o_root, f.ca.creds(f.t.path(), "origin"), GROUP, "origin");
    let creds = f.ca.creds(f.t.path(), "node-a");
    let a = store_at(&f.t.join("a"));
    let mesh_a = MeshBucket::new(Origin::Node(peer("origin", &server, &creds), None), vec![], opts(Role::Seed, true));
    bucket::fetch(&a, &mesh_a, &key(m), Some(&m.snapshot_id().to_hex()), None, &TrustPolicy::default()).unwrap();
    check_restores(&a, m, &f.t.join("out"));
    assert_eq!(server.stats.snapshot().sent_bytes, mesh_a.stats().origin_bytes);
    assert!(mesh_a.describe().starts_with("mesh:"));
}
