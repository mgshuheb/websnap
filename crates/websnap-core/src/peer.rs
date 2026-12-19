//! Fetching from nearby stores: a machine that already holds a release
//! serves its content to others on the same network, so a fleet downloads
//! each object from the origin bucket once rather than once per machine.
//!
//! [`serve`] exposes a store read-only over HTTP, in the bucket layout's
//! content-addressed keys only: `objects/<xx>/<hex>` and `manifests/<hex>`
//! (`spec/bucket.md`). It never serves references, descriptors or trust
//! roots, which say what to install and must come from the origin.
//!
//! [`PeerBucket`] wraps the origin bucket. Content-addressed reads try each
//! peer first and check what a peer returns against the identity in its key
//! before using it; a missing, failing or wrong answer falls through to the
//! next peer and then to the origin. A peer at its connection limit
//! (answering 503) is asked again after a short random wait, a few times;
//! still busy, it is skipped for a pause that grows while it stays busy. A
//! refused connection counts as busy too (Windows refuses connections when
//! a server's queue is full, and a transfer's concurrent requests then meet
//! refusals together), until requests have been refused for several seconds
//! with no answer in between; then, as when a peer cannot be reached at all,
//! it is skipped for the rest of the transfer.
//! Everything else is read from the
//! origin, and the fetch then verifies every object again as usual. A peer
//! can therefore withhold content (making the fetch use the origin) but not
//! change it. Peers see which objects a receiver asks for.
//!
//! Peers are plain `http://` on private, loopback and link-local addresses
//! (and `.local` names): content is verified by identity, and LAN machines
//! rarely have certificates. Other peers need `https://` unless insecure
//! HTTP is allowed. Credentials for the origin are never sent to peers.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::bucket::{Bucket, HttpBucket, Mutability, PeerReply};
use crate::codec::{self, Codec};
use crate::control::Control;
use crate::http::HttpOptions;
use crate::id::domain;
use crate::{Error, ObjectId, Result, Store};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Connections served at once; more are answered 503.
const MAX_CONNECTIONS: usize = 64;
const IDLE: Duration = Duration::from_secs(10);

/// What a content-addressed key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Content {
    Object(ObjectId),
    Manifest(ObjectId),
}

fn parse_key(key: &str) -> Option<Content> {
    let hex = |h: &str| {
        (h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
            .then(|| ObjectId::from_hex(h))
            .flatten()
    };
    if let Some(rest) = key.strip_prefix("objects/") {
        let (shard, h) = rest.split_once('/')?;
        let id = hex(h)?;
        return (shard.len() == 2 && h.starts_with(shard)).then_some(Content::Object(id));
    }
    key.strip_prefix("manifests/").and_then(hex).map(Content::Manifest)
}

/// Whether a peer's answer is the content its key names. `limit` bounds
/// the decoded size.
pub(crate) fn verify(content: Content, body: &[u8], limit: u64) -> bool {
    let decoded = if body.starts_with(&ZSTD_MAGIC) {
        let Some(size) = codec::zstd_content_size(body).filter(|&s| s <= limit) else { return false };
        match codec::decode(Codec::Zstd, body, size as usize, ObjectId([0; 32])) {
            Ok(d) => d,
            Err(_) => return false,
        }
    } else {
        body.to_vec()
    };
    match content {
        Content::Object(id) => ObjectId::blob(&decoded) == id,
        Content::Manifest(id) => ObjectId::hash(domain::MANIFEST, &decoded) == id,
    }
}

/// Whether `url` names a host on the local network.
pub fn is_lan(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    match u.host() {
        Some(url::Host::Ipv4(ip)) => lan_ip(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => lan_ip(IpAddr::V6(ip)),
        Some(url::Host::Domain(d)) => d == "localhost" || d.ends_with(".local"),
        None => false,
    }
}

fn lan_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => {
            v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00 || (v.segments()[0] & 0xffc0) == 0xfe80
        }
    }
}

struct Peer {
    bucket: HttpBucket,
    url: String,
    down: AtomicBool,
    busy: Mutex<Busy>,
}

/// A peer that answered busy is skipped until `until`; each busy answer in
/// a row doubles the pause, up to [`BUSY_MAX`], and an answer resets it.
#[derive(Default)]
struct Busy {
    until: Option<Instant>,
    strikes: u32,
    /// Requests in a row that ended refused, with no answer in between.
    refused: u32,
    /// When the first of them ended.
    refused_since: Option<Instant>,
}

/// How a request to a peer ended.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Answer {
    Answered,
    Busy,
    Refused,
}

/// Requests in a row that end refused before a peer counts as down, and
/// for how long at least: a burst of refusals, all of a transfer's workers
/// at once, is a busy peer, not one that is gone.
const REFUSED_LIMIT: u32 = 3;
const REFUSED_FOR: Duration = Duration::from_secs(5);

const BUSY_FIRST: Duration = Duration::from_millis(100);
const BUSY_MAX: Duration = Duration::from_secs(2);
const BUSY_RETRIES: usize = 3;
const BUSY_RETRY_FIRST: Duration = Duration::from_millis(50);

impl Peer {
    fn available(&self) -> bool {
        !self.down.load(Ordering::Relaxed)
            && self.busy.lock().unwrap_or_else(|e| e.into_inner()).until.is_none_or(|t| Instant::now() >= t)
    }

    /// Asks for `key`, waiting a short random time and asking again while
    /// the peer is busy, up to [`BUSY_RETRIES`] times (about 0.7 s at most):
    /// receivers that wait their turn keep fetching from the peer rather
    /// than the origin.
    fn get_waiting(&self, key: &str, limit: u64) -> Result<PeerReply> {
        let mut wait = BUSY_RETRY_FIRST;
        for _ in 0..BUSY_RETRIES {
            match self.bucket.get_from_peer(key, limit)? {
                PeerReply::Busy | PeerReply::Refused => {
                    let mut r = [0u8; 1];
                    let jitter = if getrandom::fill(&mut r).is_ok() { u32::from(r[0]) } else { 128 };
                    std::thread::sleep(wait + wait * jitter / 256);
                    wait *= 2;
                }
                reply => return Ok(reply),
            }
        }
        self.bucket.get_from_peer(key, limit)
    }

    /// Records how a request ended.
    fn answered(&self, answer: Answer) {
        let mut b = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        match answer {
            Answer::Refused => {
                b.refused += 1;
                let since = *b.refused_since.get_or_insert_with(Instant::now);
                if b.refused >= REFUSED_LIMIT && since.elapsed() >= REFUSED_FOR {
                    self.down.store(true, Ordering::Relaxed);
                }
            }
            Answer::Busy => {
                b.refused = 0;
                b.refused_since = None;
            }
            Answer::Answered => {}
        }
        if answer != Answer::Answered {
            let pause = BUSY_FIRST.saturating_mul(1 << b.strikes.min(5)).min(BUSY_MAX);
            b.until = Some(Instant::now() + pause);
            b.strikes += 1;
        } else {
            *b = Busy::default();
        }
    }
}

/// An origin bucket whose content-addressed objects are fetched from peers
/// first. See the module documentation.
pub struct PeerBucket {
    origin: Box<dyn Bucket>,
    peers: Vec<Peer>,
    peer_bytes: AtomicU64,
    origin_bytes: AtomicU64,
}

impl PeerBucket {
    /// Wraps `origin` with peers given as base URLs (`http://10.0.0.5:8417`).
    /// `allow_insecure` permits plain HTTP to peers outside the local network.
    pub fn new(origin: Box<dyn Bucket>, peers: &[String], allow_insecure: bool) -> Result<PeerBucket> {
        let peers = peers
            .iter()
            .map(|url| {
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(Error::InvalidArgument(format!("peer {url}: use http://HOST:PORT or https://")));
                }
                // No credentials: they are the origin's.
                let http = HttpOptions { allow_insecure: allow_insecure || is_lan(url), authorization: None };
                Ok(Peer {
                    bucket: HttpBucket::new(url, None, &http)?,
                    url: url.clone(),
                    down: AtomicBool::new(false),
                    busy: Mutex::new(Busy::default()),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(PeerBucket { origin, peers, peer_bytes: AtomicU64::new(0), origin_bytes: AtomicU64::new(0) })
    }

    /// Bytes of content-addressed objects received from peers.
    pub fn peer_bytes(&self) -> u64 {
        self.peer_bytes.load(Ordering::Relaxed)
    }

    /// Bytes received from the origin, references and descriptors included.
    pub fn origin_bytes(&self) -> u64 {
        self.origin_bytes.load(Ordering::Relaxed)
    }

    fn get_origin(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let r = self.origin.get(key, limit)?;
        if let Some(b) = &r {
            self.origin_bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
        }
        Ok(r)
    }
}

impl Bucket for PeerBucket {
    fn get(&self, key: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let Some(content) = parse_key(key) else { return self.get_origin(key, limit) };
        for p in self.peers.iter().filter(|p| p.available()) {
            match p.get_waiting(key, limit) {
                Ok(PeerReply::Found(body)) if verify(content, &body, limit) => {
                    p.answered(Answer::Answered);
                    self.peer_bytes.fetch_add(body.len() as u64, Ordering::Relaxed);
                    return Ok(Some(body));
                }
                // Still busy after waiting: skipped for a pause that grows
                // while it stays busy, not for the rest of the transfer.
                Ok(PeerReply::Busy) => p.answered(Answer::Busy),
                Ok(PeerReply::Refused) => p.answered(Answer::Refused),
                // Missing, or not the content its key names.
                Ok(_) => p.answered(Answer::Answered),
                Err(e) if e.kind() == crate::ErrorKind::Cancelled => return Err(e),
                // An unreachable peer is skipped for the rest of the transfer.
                Err(e) if e.kind() == crate::ErrorKind::Transport => p.down.store(true, Ordering::Relaxed),
                Err(_) => {}
            }
        }
        self.get_origin(key, limit)
    }

    fn put(&self, key: &str, body: &[u8], content_type: &str, mutability: Mutability) -> Result<()> {
        self.origin.put(key, body, content_type, mutability)
    }

    fn describe(&self) -> String {
        // Receiver state is kept per origin, whichever peers helped.
        self.origin.describe()
    }
}

/// `origin`, with `peers` in front of it when there are any.
pub fn with_peers(origin: Box<dyn Bucket>, peers: &[String], allow_insecure: bool) -> Result<Box<dyn Bucket>> {
    if peers.is_empty() {
        return Ok(origin);
    }
    Ok(Box::new(PeerBucket::new(origin, peers, allow_insecure)?))
}

impl PeerBucket {
    /// The peers, for reports.
    pub fn peer_urls(&self) -> Vec<String> {
        self.peers.iter().map(|p| crate::http::redact(&p.url)).collect()
    }
}

/// Serves a store read-only to peers on `listener` until `control` is
/// cancelled. Only content-addressed objects and manifests are served.
///
/// `open` opens the store (shared) for each request, so the store is locked
/// only while one is answered and garbage collection by the store's owner
/// is not held off by a busy fleet.
pub fn serve(open: &(dyn Fn() -> Result<Store> + Sync), listener: TcpListener, control: &Control) -> Result<()> {
    listener.set_nonblocking(true).map_err(|e| Error::Transport(format!("listener: {e}")))?;
    let active = AtomicUsize::new(0);
    let refusing = AtomicUsize::new(0);
    std::thread::scope(|s| {
        loop {
            control.check()?;
            match listener.accept() {
                Ok((conn, _)) => {
                    if active.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                        active.fetch_sub(1, Ordering::SeqCst);
                        // Answered off the accept loop, a bounded number at
                        // a time; beyond that the connection is just closed.
                        if refusing.fetch_add(1, Ordering::SeqCst) < MAX_CONNECTIONS {
                            let refusing = &refusing;
                            s.spawn(move || {
                                let _ = busy(conn);
                                refusing.fetch_sub(1, Ordering::SeqCst);
                            });
                        } else {
                            refusing.fetch_sub(1, Ordering::SeqCst);
                        }
                        continue;
                    }
                    let active = &active;
                    s.spawn(move || {
                        let _ = connection(open, conn, control);
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                // Short, so that a burst of connections does not fill the queue.
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Transport(format!("accept: {e}"))),
            }
        }
    })
}

/// Answers 503 and closes gracefully: the request is read and discarded
/// (briefly, within a bound) so that closing does not reset the connection,
/// which can discard the answer before the client reads it.
fn busy(mut conn: TcpStream) -> std::io::Result<()> {
    conn.set_nonblocking(false)?;
    conn.set_write_timeout(Some(Duration::from_secs(5)))?;
    conn.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
    conn.shutdown(std::net::Shutdown::Write)?;
    conn.set_read_timeout(Some(Duration::from_millis(500)))?;
    let _ = std::io::copy(&mut (&conn).take(64 << 10), &mut std::io::sink());
    Ok(())
}

/// Answers requests on one connection (HTTP/1.1 keep-alive) until the peer
/// closes it, it stays idle, or the server stops.
fn connection(open: &(dyn Fn() -> Result<Store> + Sync), conn: TcpStream, control: &Control) -> std::io::Result<()> {
    conn.set_nonblocking(false)?;
    // Short reads, so an idle connection notices a stop within a second.
    conn.set_read_timeout(Some(Duration::from_secs(1)))?;
    conn.set_write_timeout(Some(Duration::from_secs(60)))?;
    let mut out = conn.try_clone()?;
    let mut reader = BufReader::with_capacity(8 << 10, conn);
    loop {
        // Wait for the next request, up to IDLE.
        let mut idle = Duration::ZERO;
        loop {
            if control.check().is_err() {
                return Ok(());
            }
            match reader.fill_buf() {
                Ok([]) => return Ok(()),
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                    idle += Duration::from_secs(1);
                    if idle >= IDLE {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        conn_read_timeout(&reader, IDLE)?;
        let mut line = String::new();
        if (&mut reader).take(8 << 10).read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_ascii_whitespace();
        let (method, target, version) = (parts.next(), parts.next(), parts.next());
        // Headers are read and ignored, within a bound.
        let mut keep_alive = version == Some("HTTP/1.1");
        let mut header_bytes = 0;
        loop {
            let mut h = String::new();
            let n = (&mut reader).take(8 << 10).read_line(&mut h)?;
            header_bytes += n;
            if n == 0 || header_bytes > 32 << 10 {
                return Ok(());
            }
            if h == "\r\n" || h == "\n" {
                break;
            }
            let lower = h.to_ascii_lowercase();
            if lower.starts_with("connection:") {
                keep_alive = !lower.contains("close") && (keep_alive || lower.contains("keep-alive"));
            }
        }
        let head = method == Some("HEAD");
        let (status, body) = match (method, target) {
            (Some("GET" | "HEAD"), Some(t)) => match open() {
                Ok(store) => answer(&store, t),
                Err(_) => ("503 Service Unavailable", None),
            },
            _ => ("405 Method Not Allowed", None),
        };
        let len = body.as_ref().map_or(0, |b| b.len());
        let kind = if body.is_some() { "application/octet-stream" } else { "text/plain" };
        let cache = if body.is_some() { "public, max-age=31536000, immutable" } else { "no-store" };
        write!(
            out,
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {len}\r\nCache-Control: {cache}\r\n\
             Connection: {}\r\n\r\n",
            if keep_alive { "keep-alive" } else { "close" }
        )?;
        if let (Some(b), false) = (&body, head) {
            out.write_all(b)?;
        }
        out.flush()?;
        conn_read_timeout(&reader, Duration::from_secs(1))?;
        if !keep_alive {
            return Ok(());
        }
    }
}

fn conn_read_timeout(reader: &BufReader<TcpStream>, t: Duration) -> std::io::Result<()> {
    reader.get_ref().set_read_timeout(Some(t))
}

fn answer(store: &Store, target: &str) -> (&'static str, Option<Vec<u8>>) {
    let key = target.split(['?', '#']).next().unwrap_or("").trim_start_matches('/');
    let found = match parse_key(key) {
        Some(Content::Object(id)) => object(store, &id),
        Some(Content::Manifest(id)) if store.has_manifest(&id) => {
            store.get_manifest_bytes(&id).map(|b| Some(codec::encode(Codec::Zstd, &b)))
        }
        _ => Ok(None),
    };
    match found {
        Ok(Some(b)) => ("200 OK", Some(b)),
        Ok(None) | Err(Error::MissingObject(_)) => ("404 Not Found", None),
        Err(_) => ("500 Internal Server Error", None),
    }
}

/// An object in the bucket encoding: a canonical zstd frame as stored, or
/// raw content unless it could be mistaken for zstd.
pub(crate) fn object(store: &Store, id: &ObjectId) -> Result<Option<Vec<u8>>> {
    if !store.has_blob(id) {
        return Ok(None);
    }
    let (c, payload) = store.read_stored(id)?;
    Ok(Some(match c {
        Codec::Zstd => payload,
        Codec::Raw if !payload.starts_with(&ZSTD_MAGIC) => payload,
        _ => codec::encode(Codec::Zstd, &store.get_blob(id)?),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_hosts() {
        let id = ObjectId::blob(b"x");
        let h = id.to_hex();
        assert_eq!(parse_key(&format!("objects/{}/{h}", &h[..2])), Some(Content::Object(id)));
        assert_eq!(parse_key(&format!("objects/zz/{h}")), None);
        assert_eq!(parse_key(&format!("manifests/{h}")), Some(Content::Manifest(id)));
        for k in ["refs/main.snap.json", "roots/2.root.json", &format!("snapshots/{h}.snap.json"), "manifests/../x"] {
            assert_eq!(parse_key(k), None, "{k}");
        }
        assert!(verify(Content::Object(id), b"x", 10));
        assert!(!verify(Content::Object(id), b"y", 10));
        assert!(verify(Content::Object(id), &codec::encode(Codec::Zstd, b"x"), 10));
        for u in ["http://10.1.2.3:8417", "http://192.168.0.9", "http://[fe80::1]:1", "http://build-7.local:8417"] {
            assert!(is_lan(u), "{u}");
        }
        for u in ["http://8.8.8.8", "http://example.com", "http://[2001:db8::1]"] {
            assert!(!is_lan(u), "{u}");
        }
    }
}
