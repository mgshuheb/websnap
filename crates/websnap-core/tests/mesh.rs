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
    start_on(TcpListener::bind("127.0.0.1:0").unwrap(), store_root, creds, group, name)
}

fn start_on(listener: TcpListener, store_root: &Path, creds: Arc<Credentials>, group: &str, name: &str) -> Server {
    start_with(listener, store_root, creds, ServeOptions::new(group, name))
}

fn start_with(listener: TcpListener, store_root: &Path, creds: Arc<Credentials>, opts: ServeOptions) -> Server {
    let addr = listener.local_addr().unwrap().to_string();
    let control = Control::new();
    let stats = Arc::new(ServerStats::default());
    let (c, s, root) = (control.clone(), stats.clone(), store_root.to_path_buf());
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
    let a_creds = Arc::new(Credentials::load(&a_dir).unwrap());
    let server = start(&a_root, a_creds.clone(), GROUP, "node-a");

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
    // A connection kept open across the revocation is not used for further
    // requests: the client is checked again on a new one.
    let start = std::time::Instant::now();
    while gone_peer.info().is_ok() {
        assert!(start.elapsed() < Duration::from_secs(15), "the revoked peer was still served");
        std::thread::sleep(Duration::from_millis(500));
    }
    let gone_again = Peer::new("node-a", &server.addr, Arc::new(Credentials::load(&gone_dir).unwrap())).unwrap();
    assert!(gone_again.info().is_err());
    // Others are unaffected.
    let fine = Peer::new("node-a", &server.addr, f.ca.creds(f.t.path(), "fine")).unwrap();
    assert!(fine.info().is_ok());

    // Deleting the revocation list does not lift the revocations.
    std::fs::remove_file(a_dir.join("crl.pem")).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    assert!(gone_again.info().is_err());
    // The server says why it kept the previous files.
    let why = a_creds.reload_error().expect("a reload error is reported");
    assert!(why.contains("crl.pem"), "{why}");

    // An expired revocation list is refused, and with it every peer, until a
    // current one is installed.
    let expired_crl = {
        let key = rcgen::KeyPair::from_pem(&f.ca.cert.key_pem).unwrap();
        let issuer = rcgen::Issuer::from_ca_cert_pem(&f.ca.cert.cert_pem, key).unwrap();
        let now = time::OffsetDateTime::now_utc();
        rcgen::CertificateRevocationListParams {
            this_update: now - time::Duration::days(2),
            next_update: now - time::Duration::days(1),
            crl_number: rcgen::SerialNumber::from(2u64),
            issuing_distribution_point: None,
            revoked_certs: vec![],
            key_identifier_method: rcgen::KeyIdMethod::Sha256,
        }
        .signed_by(&issuer)
        .unwrap()
        .pem()
        .unwrap()
    };
    std::fs::write(a_dir.join("crl.pem"), expired_crl).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    let fine2 = Peer::new("node-a", &server.addr, f.ca.creds(f.t.path(), "fine2")).unwrap();
    assert!(fine2.info().is_err());
    let current =
        issue::revocation_list(&f.ca.cert.cert_pem, &f.ca.cert.key_pem, std::slice::from_ref(&gone.serial), 3, 7)
            .unwrap();
    std::fs::write(a_dir.join("crl.pem"), current).unwrap();
    std::thread::sleep(Duration::from_secs(6));
    assert!(fine2.info().is_ok());
    assert!(gone_again.info().is_err());
    assert_eq!(a_creds.reload_error(), None);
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

    // Withdrawing takes effect at once, without waiting for the cached list.
    mesh::withdraw(&a, GROUP, &m.snapshot_id()).unwrap();
    assert!(client.descriptor(&m.snapshot_id()).unwrap().is_none());
    assert!(client.manifest(&m.id(), 1 << 20).unwrap().is_none());
    assert!(client.have(&m.snapshot_id(), &ids).unwrap().is_none());
    let got = client.objects(&m.snapshot_id(), &ids[..1], 1 << 20).unwrap();
    assert!(got.iter().all(|o| matches!(o, mesh::Fetched::Missing)));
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
    // No request after the ban: the descriptor, and at most the batches
    // already in flight when the first bad one arrived.
    let a = s.sources.iter().find(|x| x.name == "node-a").unwrap();
    assert!(a.requests <= 1 + MeshOptions::default().concurrency as u64, "{a:?}");
    assert!(a.bytes > 0, "rejected bytes are counted: {a:?}");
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

/// A group member that claims to hold every object and answers every
/// request for objects with `status` (1: missing, 2: not sent).
fn withholding_node(n: &Issued, status: u8, requests: Arc<std::sync::atomic::AtomicU64>) -> String {
    fake_node(n, move |path, ids| match path {
        "/v1/have" => (200, vec![0xff; ids.div_ceil(8)]),
        "/v1/objects" => {
            requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut o = Vec::new();
            for _ in 0..ids {
                o.push(status);
                o.extend_from_slice(&0u64.to_le_bytes());
            }
            (200, o)
        }
        _ => (404, vec![]),
    })
}

/// A group member answering each request with `answer(path, number of
/// identities in the body)`.
fn fake_node(n: &Issued, answer: impl Fn(&str, usize) -> (u16, Vec<u8>) + Send + Sync + 'static) -> String {
    let answer = Arc::new(answer);
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject};
    use std::io::{BufRead, BufReader, Read, Write};
    let chain: Vec<CertificateDer> =
        CertificateDer::pem_slice_iter(n.cert_pem.as_bytes()).map(|c| c.unwrap()).collect();
    let key = PrivateKeyDer::from_pem_slice(n.key_pem.as_bytes()).unwrap();
    // The provider the library uses (see mesh::tls).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = Arc::new(
        rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { continue };
            let (cfg, answer) = (cfg.clone(), answer.clone());
            std::thread::spawn(move || {
                let conn = rustls::ServerConnection::new(cfg).unwrap();
                let mut r = BufReader::new(rustls::StreamOwned::new(conn, sock));
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut len = 0usize;
                    loop {
                        let mut h = String::new();
                        if r.read_line(&mut h).unwrap_or(0) == 0 {
                            return;
                        }
                        if h == "\r\n" {
                            break;
                        }
                        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; len];
                    if r.read_exact(&mut body).is_err() {
                        return;
                    }
                    // The body is the snapshot identity, then object identities.
                    let ids = (len / 32).saturating_sub(1);
                    let (code, out) = answer(&path, ids);
                    let w = r.get_mut();
                    let _ = write!(w, "HTTP/1.1 {code} X\r\nContent-Length: {}\r\n\r\n", out.len());
                    let _ = w.write_all(&out);
                    let _ = w.flush();
                }
            });
        }
    });
    addr
}

#[test]
fn a_neighbour_withholding_what_it_claims_is_given_up_on() {
    for (status, name) in [(1, "mesh-withhold-missing"), (2, "mesh-withhold-not-sent")] {
        let f = fixture(name);
        let m = &f.manifest;
        let requests = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let (_, issued) = f.ca.node(f.t.path(), "node-a", Duration::from_secs(3600));
        let addr = withholding_node(&issued, status, requests.clone());
        let creds = f.ca.creds(f.t.path(), "node-b");
        let b = store_at(&f.t.join("b"));
        let mesh_b = MeshBucket::new(
            Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
            vec![Neighbour { peer: Arc::new(Peer::new("node-a", &addr, creds).unwrap()), region: None, seed: false }],
            MeshOptions { stall: Duration::from_millis(300), ..opts(Role::Peer, true) },
        );
        // Without the fix this ran until cancelled.
        let control = b.control().clone();
        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(30));
            control.cancel();
        });
        let start = std::time::Instant::now();
        bucket::fetch(&b, &mesh_b, &key(m), None, None, &TrustPolicy::default()).unwrap();
        assert!(start.elapsed() < Duration::from_secs(15), "{name}: took {:?}", start.elapsed());
        check_restores(&b, m, &f.t.join("out"));
        let stats = mesh_b.stats();
        assert_eq!(stats.peer_bytes, 0);
        assert!(requests.load(std::sync::atomic::Ordering::Relaxed) < 20, "{name}: {requests:?}");
        // Its unanswered requests are counted, not left out.
        let a = stats.sources.iter().find(|s| s.name == "node-a");
        assert!(a.is_some_and(|a| a.requests > 0 && a.failures > 0), "{name}: {stats:?}");
        drop(watchdog);
    }
}

#[test]
fn a_stalled_peer_takes_the_rest_from_the_origin_without_waiting_again() {
    let f = fixture("mesh-stall-rate");
    let m = &f.manifest;
    // A live neighbour with the snapshot admitted but none of its objects.
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    a.put_manifest(m).unwrap();
    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    let server = start(&a_root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");
    let creds = f.ca.creds(f.t.path(), "node-b");
    let b = store_at(&f.t.join("b"));
    let stall = Duration::from_secs(1);
    let mesh_b = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![neighbour("node-a", &server, &creds, true)],
        MeshOptions { stall, concurrency: 4, admit_to: None, ..opts(Role::Peer, true) },
    );
    let start = std::time::Instant::now();
    bucket::fetch(&b, &mesh_b, &key(m), None, None, &TrustPolicy::default()).unwrap();
    // One stall for the descriptor and manifest, one for the objects; not
    // one per batch of objects (about a dozen batches here).
    assert!(start.elapsed() < stall * 5, "took {:?}", start.elapsed());
    check_restores(&b, m, &f.t.join("out"));
}

#[test]
fn a_seed_that_was_down_is_used_again_by_the_next_fetch() {
    let f = fixture("mesh-seed-back");
    let m = &f.manifest;
    let creds = f.ca.creds(f.t.path(), "node-b");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let seed_addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    let mesh_b = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![Neighbour { peer: Arc::new(Peer::new("node-a", &seed_addr, creds).unwrap()), region: None, seed: true }],
        MeshOptions { stall: Duration::from_millis(300), ..opts(Role::Peer, true) },
    );
    // The seed is down: the first fetch comes from the origin, and the seed
    // fails many times over.
    let b1 = store_at(&f.t.join("b1"));
    bucket::fetch(&b1, &mesh_b, &key(m), None, None, &TrustPolicy::default()).unwrap();
    assert_eq!(mesh_b.stats().peer_bytes, 0);

    // It comes back holding the snapshot: the next fetch through the same
    // mesh uses it.
    let a_root = f.t.join("a");
    let a = store_at(&a_root);
    bucket::fetch(&a, &DirBucket::new(&f.bucket), &key(m), None, None, &TrustPolicy::default()).unwrap();
    mesh::admit(&a, GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    let _server =
        start_on(TcpListener::bind(&seed_addr).unwrap(), &a_root, f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");
    let b2 = store_at(&f.t.join("b2"));
    bucket::fetch(&b2, &mesh_b, &key(m), None, None, &TrustPolicy::default()).unwrap();
    check_restores(&b2, m, &f.t.join("out"));
    assert!(mesh_b.stats().peer_bytes > 0, "{:?}", mesh_b.stats());
}

#[test]
fn a_neighbour_descriptor_must_match_its_manifest_and_keep_its_signatures() {
    use websnap_core::sign::SecretKey;
    let f = fixture("mesh-descriptor");
    let m = &f.manifest;
    let hex = m.snapshot_id().to_hex();
    // Sign the published snapshot.
    let signer = SecretKey::generate().unwrap();
    let path = f.bucket.join(format!("snapshots/{hex}.snap.json"));
    let mut signed = websnap_core::Descriptor::from_json(&std::fs::read(&path).unwrap()).unwrap();
    signed.signatures.push(signer.sign(&m.snapshot_id()));
    std::fs::write(&path, serde_json::to_vec(&signed).unwrap()).unwrap();
    let manifest_body = std::fs::read(f.bucket.join(format!("manifests/{}", m.id().to_hex()))).unwrap();

    let (_, issued) = f.ca.node(f.t.path(), "node-a", Duration::from_secs(3600));
    let creds = f.ca.creds(f.t.path(), "node-b");
    let fetch = |name: &str, descriptor: websnap_core::Descriptor, policy: TrustPolicy| {
        let (body, manifest_body) = (serde_json::to_vec(&descriptor).unwrap(), manifest_body.clone());
        let (snap_path, manifest_path) = (format!("/v1/snapshots/{hex}"), format!("/v1/manifests/{}", m.id().to_hex()));
        let addr = fake_node(&issued, move |path, _| {
            if path == snap_path {
                (200, body.clone())
            } else if path == manifest_path {
                (200, manifest_body.clone())
            } else {
                (404, vec![])
            }
        });
        let b = store_at(&f.t.join(name));
        let mesh_b = MeshBucket::new(
            Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
            vec![Neighbour {
                peer: Arc::new(Peer::new("node-a", &addr, creds.clone()).unwrap()),
                region: None,
                seed: true,
            }],
            MeshOptions {
                stall: Duration::from_millis(300),
                require_signed: policy.required(),
                admit_to: None,
                ..opts(Role::Peer, true)
            },
        );
        let r = bucket::fetch(&b, &mesh_b, &key(m), None, None, &policy);
        (b, r, mesh_b.stats())
    };

    // A size that the manifest contradicts: the neighbour is not believed.
    let mut wrong = signed.clone();
    wrong.size += 1;
    let (b, r, stats) = fetch("b1", wrong, TrustPolicy::default());
    r.unwrap();
    assert_eq!(b.get_descriptor(&m.snapshot_id()).unwrap().size, signed.size);
    assert_eq!(stats.verification_failures, 1, "{stats:?}");

    // Signatures stripped while the policy requires one: the signed
    // descriptor comes from the origin and the fetch succeeds.
    let mut stripped = signed.clone();
    stripped.signatures.clear();
    let policy = TrustPolicy { trusted: vec![signer.public()], require_signature: true, ..Default::default() };
    let (b, r, _) = fetch("b2", stripped, policy);
    r.unwrap();
    assert_eq!(b.get_descriptor(&m.snapshot_id()).unwrap().signatures.len(), 1);
}

#[test]
fn a_paced_answer_keeps_flowing_and_stops_with_the_server() {
    let f = fixture("mesh-paced");
    let m = &f.manifest;
    let a_root = f.t.join("publisher");
    mesh::admit(&Store::open(&a_root).unwrap(), GROUP, &websnap_core::Descriptor::for_manifest(m)).unwrap();
    // Admission leases the content until a server renews it.
    assert!(a_root.join("leases").join(format!("{}.admitted", m.id().to_hex())).exists());
    let opts = ServeOptions { max_upload_rate: Some(4 << 10), ..ServeOptions::new(GROUP, "node-a") };
    let server = start_with(TcpListener::bind("127.0.0.1:0").unwrap(), &a_root, f.ca.creds(f.t.path(), "node-a"), opts);
    // About a megabyte, stored compressed to some 45 KB: ten seconds or so
    // at this rate.
    let mut ids = Vec::new();
    let mut total = 0;
    for (id, len) in m.unique_blobs() {
        if total < 1 << 20 && ids.len() < 64 {
            ids.push(id);
            total += len;
        }
    }
    let client = peer("node-a", &server, &f.ca.creds(f.t.path(), "node-b"));
    let snapshot = m.snapshot_id();
    let fetch = std::thread::spawn(move || client.objects(&snapshot, &ids, 64 << 20).map(|v| v.len()));
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!fetch.is_finished(), "still sending");
    let start = std::time::Instant::now();
    drop(server);
    assert!(start.elapsed() < Duration::from_secs(3), "the server took {:?} to stop", start.elapsed());
    assert!(fetch.join().unwrap().is_err(), "the answer was cut short");
}

#[test]
fn cancelling_stops_the_wait_for_a_neighbour_s_descriptor() {
    let f = fixture("mesh-cancel-wait");
    let m = &f.manifest;
    // A neighbour that is up but has nothing: a peer waits for it.
    let b_creds = f.ca.creds(f.t.path(), "node-b");
    let a_server = start(&f.t.join("a"), f.ca.creds(f.t.path(), "node-a"), GROUP, "node-a");
    let control = Control::new();
    let mesh_b = MeshBucket::new(
        Origin::Bucket(Box::new(DirBucket::new(&f.bucket))),
        vec![neighbour("node-a", &a_server, &b_creds, false)],
        MeshOptions { stall: Duration::from_secs(30), control: Some(control.clone()), ..opts(Role::Peer, true) },
    );
    let c = control.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        c.cancel();
    });
    let start = std::time::Instant::now();
    let e = mesh_b.get(&key(m), 1 << 20).unwrap_err();
    assert_eq!(e.kind(), websnap_core::ErrorKind::Cancelled, "{e}");
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
}
