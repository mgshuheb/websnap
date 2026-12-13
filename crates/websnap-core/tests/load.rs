//! Load on the peer server (`websnap share`): many receivers pulling one
//! release from it at once. Its own test binary, so the process's open file
//! count belongs to this test alone.
//!
//! The server takes at most 64 connections and answers the rest 503; a
//! receiver turned away fetches the rest of its transfer from the origin. Every receiver must
//! end with the verified release, slots must come back when connections
//! close, and repeated rounds must not leak file descriptors.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use common::*;
use websnap_core::bucket::{self, DirBucket};
use websnap_core::peer::{PeerBucket, serve};
use websnap_core::sign::TrustPolicy;
use websnap_core::{ErrorKind, PackOptions, RestoreOptions, create_snapshot, restore};

const CAP: usize = 64;
const RECEIVERS: usize = 96;
const ROUNDS: usize = 3;

/// Sends one keep-alive request on `c` and returns the status line,
/// reading the body so the connection can take another request.
fn request(c: &mut TcpStream, path: &str) -> String {
    write!(c, "GET {path} HTTP/1.1\r\nHost: peer\r\n\r\n").unwrap();
    let mut r = BufReader::new(c.try_clone().unwrap());
    let mut status = String::new();
    r.read_line(&mut status).unwrap();
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        if h == "\r\n" || h.is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body).unwrap();
    status.trim_end().to_string()
}

#[cfg(target_os = "linux")]
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd").unwrap().count()
}

#[cfg(not(target_os = "linux"))]
fn open_fds() -> usize {
    0
}

/// Waits up to 15 s (longer than the server's 10 s idle limit) for `f`.
fn eventually(what: &str, f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !f() {
        assert!(Instant::now() < deadline, "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn share_server_under_load() {
    let t = TempDir::new("load-share");
    let src = t.join("src");
    sample_app(&src, 1);
    write(&src, "assets/big.bin", &noise(1 << 20, 4));
    let publisher = store_at(&t.join("publisher"));
    let (m, _) = create_snapshot(&publisher, &src, &PackOptions::default()).unwrap();
    let origin = t.join("bucket");
    bucket::publish(&publisher, &DirBucket::new(&origin), &m.snapshot_id(), Some("main"), &Default::default()).unwrap();
    let neighbour = t.join("neighbour");
    bucket::fetch(
        &store_at(&neighbour),
        &DirBucket::new(&origin),
        "refs/main.snap.json",
        None,
        None,
        &TrustPolicy::default(),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let share = format!("http://{addr}");
    let control = websnap_core::control::Control::new();
    let stop = control.clone();
    let server = {
        let neighbour = neighbour.clone();
        std::thread::spawn(move || {
            let open =
                || websnap_core::Store::open_with(&neighbour, websnap_core::store::Access::Shared, Default::default());
            serve(&open, listener, &control)
        })
    };
    let key = {
        let (id, _) = m.unique_blobs()[0];
        let hex = id.to_hex();
        format!("/objects/{}/{hex}", &hex[..2])
    };
    let fresh_ok = || {
        TcpStream::connect(addr).ok().is_some_and(|mut c| {
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            request(&mut c, &key) == "HTTP/1.1 200 OK"
        })
    };
    eventually("the server does not answer", fresh_ok);

    // The cap: 64 kept-alive connections each hold a slot; the next ones
    // are answered 503 at once; closing the 64 frees their slots.
    let mut held = Vec::new();
    for _ in 0..CAP {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(request(&mut c, &key), "HTTP/1.1 200 OK");
        held.push(c);
    }
    for _ in 0..16 {
        let mut c = TcpStream::connect(addr).unwrap();
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reply = String::new();
        c.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 503"), "over the cap: {reply:?}");
    }
    drop(held);
    eventually("slots are not given back when connections close", fresh_ok);

    // Rounds of receivers pulling at once, from the server first.
    let mut fds = Vec::new();
    for round in 0..ROUNDS {
        let barrier = Arc::new(Barrier::new(RECEIVERS));
        let start = Instant::now();
        let results: Vec<(u64, u64)> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..RECEIVERS)
                .map(|i| {
                    let (barrier, share, origin, t, m) = (barrier.clone(), share.clone(), &origin, &t, &m);
                    s.spawn(move || {
                        let b = PeerBucket::new(Box::new(DirBucket::new(origin)), &[share], false).unwrap();
                        let store = store_at(&t.join(&format!("r{round}-{i}/store")));
                        barrier.wait();
                        let f = bucket::fetch(&store, &b, "refs/main.snap.json", None, None, &TrustPolicy::default())
                            .unwrap();
                        assert_eq!(f.snapshot, m.snapshot_id());
                        let out = t.join(&format!("r{round}-{i}/out"));
                        restore(&store, m, &out, &RestoreOptions::default()).unwrap();
                        assert_eq!(scan_id(&out), m.snapshot_id(), "receiver {i} of round {round}");
                        (b.peer_bytes(), b.origin_bytes())
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let from_peer = results.iter().filter(|r| r.0 > 0).count();
        let (peer, orig): (u64, u64) = results.iter().fold((0, 0), |a, r| (a.0 + r.0, a.1 + r.1));
        eprintln!(
            "round {round}: {RECEIVERS} receivers verified in {:.2} s; {from_peer} used the peer; \
             {peer} bytes from the peer, {orig} from the origin",
            start.elapsed().as_secs_f64()
        );
        // A receiver turned away (503) takes the rest of its transfer from
        // the origin, so how many the peer serves depends on timing.
        assert!(from_peer > 0 && peer > 0, "no receiver was served by the peer");
        for i in 0..RECEIVERS {
            let _ = std::fs::remove_dir_all(t.join(&format!("r{round}-{i}")));
        }
        // Connections close as receivers drop their buckets; the server's
        // threads and descriptors go with them.
        eventually("the server does not answer after a round", fresh_ok);
        let target = fds.first().copied();
        if let Some(first) = target {
            eventually(&format!("open descriptors grew from {first} to {}", open_fds()), || open_fds() <= first + 4);
        }
        fds.push(open_fds());
    }
    eprintln!("open descriptors after each round: {fds:?}");

    stop.cancel();
    assert_eq!(server.join().unwrap().unwrap_err().kind(), ErrorKind::Cancelled);
}
