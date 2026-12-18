//! The mesh server: read-only, mutually authenticated, scoped to one group.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::{ServerConnection, StreamOwned};
use serde::Serialize;

use super::tls::Credentials;
use super::{BATCH_BYTES, FOUND, MAX_BATCH, MAX_HAVE, MISSING, NOT_SENT, admitted, decode_ids, validate_group, wire};
use crate::codec::{self, Codec};
use crate::control::Control;
use crate::{Descriptor, Error, ObjectId, Result, Store};

/// How long a handshake may take.
const HANDSHAKE: Duration = Duration::from_secs(10);
/// An idle connection is closed after this long, so that clients keeping
/// connections for later do not hold slots others are waiting for.
const IDLE: Duration = Duration::from_secs(5);
/// A request in progress may stall this long.
const STALL: Duration = Duration::from_secs(30);
/// Leases on served content: renewed every LEASE_RENEW for LEASE_TTL.
pub(crate) const LEASE_TTL: Duration = Duration::from_secs(600);
const LEASE_RENEW: Duration = Duration::from_secs(60);
/// How long the list of admitted snapshots is cached.
const SCOPE_TTL: Duration = Duration::from_millis(500);
const SCOPE_MISS_TTL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct ServeOptions {
    /// The group served; only snapshots admitted to it are served.
    pub group: String,
    /// This node's name, reported to peers.
    pub node: String,
    /// Connections served at once; further connections are closed.
    pub max_connections: usize,
    /// Upload limit in bytes per second, shared by all connections.
    pub max_upload_rate: Option<u64>,
}

impl ServeOptions {
    pub fn new(group: &str, node: &str) -> ServeOptions {
        ServeOptions { group: group.into(), node: node.into(), max_connections: 64, max_upload_rate: None }
    }
}

/// What a server has done, for reports.
#[derive(Debug, Default)]
pub struct ServerStats {
    /// Payload bytes sent: objects, manifests and descriptors.
    pub sent_bytes: AtomicU64,
    /// Bytes sent besides payload: response heads, object framing,
    /// availability answers and node information.
    pub overhead_bytes: AtomicU64,
    pub objects_sent: AtomicU64,
    pub requests: AtomicU64,
    /// Connections whose TLS handshake failed: no certificate, a
    /// certificate from another CA, expired or revoked.
    pub rejected: AtomicU64,
    /// Connections closed because the server was at its limit.
    pub turned_away: AtomicU64,
    pub active: AtomicUsize,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatsSnapshot {
    pub sent_bytes: u64,
    pub overhead_bytes: u64,
    pub objects_sent: u64,
    pub requests: u64,
    pub rejected: u64,
    pub turned_away: u64,
    pub active: usize,
}

impl ServerStats {
    pub fn snapshot(&self) -> StatsSnapshot {
        StatsSnapshot {
            sent_bytes: self.sent_bytes.load(Ordering::Relaxed),
            overhead_bytes: self.overhead_bytes.load(Ordering::Relaxed),
            objects_sent: self.objects_sent.load(Ordering::Relaxed),
            requests: self.requests.load(Ordering::Relaxed),
            rejected: self.rejected.load(Ordering::Relaxed),
            turned_away: self.turned_away.load(Ordering::Relaxed),
            active: self.active.load(Ordering::Relaxed),
        }
    }
}

/// A snapshot admitted to the group, as far as it can be served now.
struct Authorized {
    descriptor: Vec<u8>,
    manifest: ObjectId,
    /// The manifest's objects, once the manifest is stored.
    objects: Option<HashSet<ObjectId>>,
}

/// Admitted snapshots, and when the list was read.
type ScopeCache = (Option<Instant>, HashMap<ObjectId, Arc<Authorized>>);

struct Scope {
    root: PathBuf,
    group: String,
    cache: Mutex<ScopeCache>,
}

impl Scope {
    /// The admitted snapshots. The list is cached briefly; asking about a
    /// snapshot not in it (`wanted`) reads it again sooner, so a snapshot
    /// admitted a moment ago is served at once.
    /// With `exact`, the list is read again whatever its age.
    fn current(&self, store: &Store, wanted: Option<&ObjectId>, exact: bool) -> HashMap<ObjectId, Arc<Authorized>> {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let fresh_for = match wanted {
            _ if exact => Duration::ZERO,
            Some(w) if c.1.get(w).is_none_or(|a| a.objects.is_none()) => SCOPE_MISS_TTL,
            _ => SCOPE_TTL,
        };
        if c.0.is_some_and(|t| t.elapsed() < fresh_for) {
            return c.1.clone();
        }
        let mut next = HashMap::new();
        for (id, path) in admitted(&self.root, &self.group).unwrap_or_default() {
            if let Some(a) = c.1.get(&id).filter(|a| a.objects.is_some()) {
                next.insert(id, a.clone());
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else { continue };
            let Ok(desc) = Descriptor::from_json(&bytes) else { continue };
            if desc.snapshot != id {
                continue;
            }
            let objects = store
                .get_manifest(&desc.manifest)
                .ok()
                .filter(|m| m.snapshot_id() == id)
                .map(|m| m.unique_blobs().into_iter().map(|(b, _)| b).collect());
            next.insert(id, Arc::new(Authorized { descriptor: bytes, manifest: desc.manifest, objects }));
        }
        *c = (Some(Instant::now()), next.clone());
        next
    }

    /// Whether `snapshot` is still admitted. The cached list can be a moment
    /// old; this is checked before serving, so a withdrawal is immediate.
    fn still_admitted(&self, snapshot: &ObjectId) -> bool {
        super::group_dir(&self.root, &self.group).join(format!("{}.snap.json", snapshot.to_hex())).is_file()
    }
}

/// Paces uploads to a rate shared by all connections.
struct Pace {
    rate: f64,
    next: Mutex<Instant>,
}

impl Pace {
    /// Reserves `bytes` and waits for them, in short sleeps that notice a
    /// stop.
    fn take(&self, bytes: usize, control: &Control) -> std::io::Result<()> {
        let until = {
            let mut n = self.next.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            *n = (*n).max(now) + Duration::from_secs_f64(bytes as f64 / self.rate);
            // A short burst is allowed; beyond it, wait.
            n.checked_sub(Duration::from_millis(50)).unwrap_or(now)
        };
        while Instant::now() < until {
            if control.is_cancelled() {
                return Err(std::io::Error::other("stopping"));
            }
            std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(100)));
        }
        Ok(())
    }

    /// Bytes reserved at a time: about a tenth of a second's worth, so a
    /// paced answer keeps arriving well within the client's read timeout.
    fn slice(&self) -> usize {
        ((self.rate / 10.0) as usize).clamp(1 << 10, 64 << 10)
    }
}

/// Writes an answer through the pace, a slice at a time, and gives up when
/// the client has spent longer reading it than [`wire::allowance`].
struct Paced<'a, W> {
    inner: &'a mut W,
    pace: Option<&'a Pace>,
    control: &'a Control,
    blocked: Duration,
    allowed: Duration,
}

impl<W: Write> Write for Paced<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = match self.pace {
            Some(p) => {
                let n = buf.len().min(p.slice());
                p.take(n, self.control)?;
                n
            }
            None => buf.len().min(256 << 10),
        };
        let start = Instant::now();
        let r = self.inner.write(&buf[..n]);
        self.blocked += start.elapsed();
        if self.blocked > self.allowed {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the client reads too slowly"));
        }
        r
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct Ctx<'a> {
    open: &'a (dyn Fn() -> Result<Store> + Sync),
    opts: &'a ServeOptions,
    scope: Scope,
    stats: &'a ServerStats,
    pace: Option<Pace>,
    control: &'a Control,
}

/// Serves the group's admitted snapshots on `listener` until `control` is
/// cancelled. Every connection must present a certificate from the group's
/// CA (see [`super::tls`]). `open` opens the node's store for each request,
/// so garbage collection is only held off while a request is answered; the
/// content of admitted snapshots is protected by leases meanwhile.
pub fn serve(
    open: &(dyn Fn() -> Result<Store> + Sync),
    creds: &Credentials,
    listener: TcpListener,
    opts: &ServeOptions,
    stats: &ServerStats,
    control: &Control,
) -> Result<()> {
    validate_group(&opts.group)?;
    listener.set_nonblocking(true).map_err(|e| Error::Transport(format!("listener: {e}")))?;
    let root = open()?.root().to_path_buf();
    let ctx = Ctx {
        open,
        opts,
        scope: Scope { root, group: opts.group.clone(), cache: Mutex::new((None, HashMap::new())) },
        stats,
        pace: opts
            .max_upload_rate
            .filter(|&r| r > 0)
            .map(|r| Pace { rate: r as f64, next: Mutex::new(Instant::now()) }),
        control,
    };
    // This server's own leases: another server on the same store keeps its
    // own, and neither ends the other's.
    let holder = {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).map_err(|e| Error::Unsupported(format!("operating system RNG: {e}")))?;
        format!("mesh-{}", b.iter().map(|x| format!("{x:02x}")).collect::<String>())
    };
    let mut leased: HashSet<ObjectId> = HashSet::new();
    let mut renewed: Option<Instant> = None;
    let result = std::thread::scope(|s| {
        loop {
            if control.check().is_err() {
                return Ok(());
            }
            if renewed.is_none_or(|t| t.elapsed() >= LEASE_RENEW) {
                renewed = Some(Instant::now());
                renew_leases(&ctx, &holder, &mut leased);
            }
            match listener.accept() {
                Ok((conn, _)) => {
                    if stats.active.fetch_add(1, Ordering::SeqCst) >= opts.max_connections {
                        stats.active.fetch_sub(1, Ordering::SeqCst);
                        stats.turned_away.fetch_add(1, Ordering::Relaxed);
                        drop(conn);
                        continue;
                    }
                    let ctx = &ctx;
                    s.spawn(move || {
                        let _ = connection(ctx, conn, creds);
                        ctx.stats.active.fetch_sub(1, Ordering::SeqCst);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Error::Transport(format!("accept: {e}"))),
            }
        }
    });
    if let Ok(store) = open() {
        for m in &leased {
            let _ = store.release_lease(m, &holder);
        }
    }
    result
}

/// Leases the content of the admitted snapshots, so garbage collection on
/// this node does not remove what peers are fetching, and drops leases on
/// snapshots no longer admitted.
fn renew_leases(ctx: &Ctx, holder: &str, leased: &mut HashSet<ObjectId>) {
    let Ok(store) = (ctx.open)() else { return };
    let now: HashSet<ObjectId> = ctx.scope.current(&store, None, false).values().map(|a| a.manifest).collect();
    for m in &now {
        let _ = store.lease(m, holder, LEASE_TTL);
    }
    for m in leased.difference(&now) {
        let _ = store.release_lease(m, holder);
    }
    *leased = now;
}

fn timed_out(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
}

/// Completes the TLS handshake within [`HANDSHAKE`] in total. Each read is
/// one step, so a client that sends a byte at a time cannot keep the
/// handshake, and its connection slot, alive past the deadline.
fn handshake(ctx: &Ctx, stream: &mut StreamOwned<ServerConnection, TcpStream>) -> std::io::Result<()> {
    let start = Instant::now();
    while stream.conn.is_handshaking() {
        if start.elapsed() >= HANDSHAKE || ctx.control.is_cancelled() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "TLS handshake not completed in time"));
        }
        if stream.conn.wants_write() {
            stream.conn.write_tls(&mut stream.sock)?;
            continue;
        }
        match stream.conn.read_tls(&mut stream.sock) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(_) => {
                if let Err(e) = stream.conn.process_new_packets() {
                    // Send the alert explaining the refusal, if the peer listens.
                    let _ = stream.conn.write_tls(&mut stream.sock);
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, e));
                }
            }
            Err(e) if timed_out(&e) || e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    while stream.conn.wants_write() {
        stream.conn.write_tls(&mut stream.sock)?;
    }
    Ok(())
}

fn connection(ctx: &Ctx, conn: TcpStream, creds: &Credentials) -> std::io::Result<()> {
    let cfg = creds.server();
    conn.set_nonblocking(false)?;
    conn.set_nodelay(true)?;
    conn.set_read_timeout(Some(Duration::from_secs(1)))?;
    conn.set_write_timeout(Some(STALL))?;
    let tls = ServerConnection::new(cfg.clone()).map_err(std::io::Error::other)?;
    let mut stream = StreamOwned::new(tls, conn);
    if let Err(e) = handshake(ctx, &mut stream) {
        ctx.stats.rejected.fetch_add(1, Ordering::Relaxed);
        return Err(e);
    }
    let mut reader = BufReader::with_capacity(16 << 10, stream);
    loop {
        // Wait for a request, noticing a stop within a second.
        let mut idle = Duration::ZERO;
        loop {
            if ctx.control.is_cancelled() {
                return Ok(());
            }
            match reader.fill_buf() {
                Ok([]) => return Ok(()),
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if timed_out(&e) => {
                    idle += Duration::from_secs(1);
                    if idle >= IDLE {
                        return Ok(());
                    }
                }
                Err(e) => return Err(e),
            }
        }
        // Credentials changed since the handshake (a revocation, say): the
        // client is checked again on a new connection, which it opens when
        // this one closes.
        if !Arc::ptr_eq(&creds.server(), &cfg) {
            return Ok(());
        }
        reader.get_ref().sock.set_read_timeout(Some(STALL))?;
        let Some(head) = wire::read_request(&mut reader)? else { return Ok(()) };
        ctx.stats.requests.fetch_add(1, Ordering::Relaxed);
        let body = wire::read_body(&mut reader, head.content_length, (32 * (MAX_HAVE + 1)) as u64);
        let (status, answer, objects, payload) = match body {
            Ok(body) => respond(ctx, &head.method, &head.path, &body),
            Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => {
                let _ = wire::write_response(reader.get_mut(), 413, b"", true);
                return Ok(());
            }
            // Cut off or too slow: there is nobody to answer.
            Err(_) => return Ok(()),
        };
        let mut out = Paced {
            inner: reader.get_mut(),
            pace: ctx.pace.as_ref(),
            control: ctx.control,
            blocked: Duration::ZERO,
            allowed: wire::allowance(answer.len() as u64),
        };
        let head_len = wire::write_response(&mut out, status, &answer, head.close)?;
        ctx.stats.sent_bytes.fetch_add(payload, Ordering::Relaxed);
        ctx.stats.overhead_bytes.fetch_add(answer.len() as u64 - payload + head_len as u64, Ordering::Relaxed);
        ctx.stats.objects_sent.fetch_add(objects, Ordering::Relaxed);
        if head.close {
            reader.get_mut().conn.send_close_notify();
            let _ = reader.get_mut().flush();
            return Ok(());
        }
        reader.get_ref().sock.set_read_timeout(Some(Duration::from_secs(1)))?;
    }
}

/// Answers one request: (status, body, objects in the body, payload bytes
/// in the body).
fn respond(ctx: &Ctx, method: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>, u64, u64) {
    let (status, out, objects, payload) = answer(ctx, method, path, body);
    (status, out, objects, if status == 200 { payload } else { 0 })
}

fn answer(ctx: &Ctx, method: &str, path: &str, body: &[u8]) -> (u16, Vec<u8>, u64, u64) {
    let Ok(store) = (ctx.open)() else { return (503, Vec::new(), 0, 0) };
    let asked = match path.rsplit_once('/') {
        Some((_, hex)) if hex.len() == 64 => ObjectId::from_hex(hex),
        _ => decode_ids(body, MAX_HAVE).map(|(s, _)| s),
    };
    // What a node reports serving is exact; requests may use a list a
    // moment old.
    let mut scope = ctx.scope.current(&store, asked.as_ref(), path == "/v1/info");
    if let Some(a) = &asked
        && scope.contains_key(a)
        && !ctx.scope.still_admitted(a)
    {
        scope.remove(a);
    }
    let hex_id = |p: &str| ObjectId::from_hex(p).filter(|_| p.len() == 64);
    match (method, path) {
        ("GET", "/v1/info") => {
            let snapshots: Vec<_> = scope
                .iter()
                .map(|(id, a)| serde_json::json!({"snapshot": id, "servable": a.objects.is_some()}))
                .collect();
            let info = serde_json::json!({
                "node": ctx.opts.node,
                "group": ctx.opts.group,
                "version": env!("CARGO_PKG_VERSION"),
                "snapshots": snapshots,
                "stats": ctx.stats.snapshot(),
            });
            (200, serde_json::to_vec(&info).expect("serializes"), 0, 0)
        }
        ("GET", p) if p.starts_with("/v1/snapshots/") => {
            match hex_id(&p["/v1/snapshots/".len()..]).and_then(|id| scope.get(&id)) {
                Some(a) => (200, a.descriptor.clone(), 0, a.descriptor.len() as u64),
                None => (404, Vec::new(), 0, 0),
            }
        }
        ("GET", p) if p.starts_with("/v1/manifests/") => {
            let id = hex_id(&p["/v1/manifests/".len()..]);
            let admitted = |m: &ObjectId| {
                scope.iter().any(|(s, a)| a.manifest == *m && a.objects.is_some() && ctx.scope.still_admitted(s))
            };
            match id.filter(admitted) {
                Some(m) => match store.get_manifest_bytes(&m) {
                    Ok(b) => {
                        let z = codec::encode(Codec::Zstd, &b);
                        let n = z.len() as u64;
                        (200, z, 0, n)
                    }
                    Err(_) => (404, Vec::new(), 0, 0),
                },
                None => (404, Vec::new(), 0, 0),
            }
        }
        ("POST", "/v1/have") => {
            let Some((snap, ids)) = decode_ids(body, MAX_HAVE) else { return (400, Vec::new(), 0, 0) };
            let Some(objects) = scope.get(&snap).and_then(|a| a.objects.as_ref()) else {
                return (404, Vec::new(), 0, 0);
            };
            let mut bits = vec![0u8; ids.len().div_ceil(8)];
            for (i, id) in ids.iter().enumerate() {
                if objects.contains(id) && store.has_blob(id) {
                    bits[i / 8] |= 1 << (i % 8);
                }
            }
            (200, bits, 0, 0)
        }
        ("POST", "/v1/objects") => {
            let Some((snap, ids)) = decode_ids(body, MAX_BATCH) else { return (400, Vec::new(), 0, 0) };
            let Some(objects) = scope.get(&snap).and_then(|a| a.objects.as_ref()) else {
                return (404, Vec::new(), 0, 0);
            };
            let mut out = Vec::new();
            let (mut sent, mut payload) = (0u64, 0u64);
            for id in &ids {
                // None: not sent; Some(None): missing; Some(Some(b)): found.
                let found = if out.len() as u64 >= BATCH_BYTES {
                    None
                } else if objects.contains(id) {
                    Some(crate::peer::object(&store, id).ok().flatten())
                } else {
                    Some(None)
                };
                match found {
                    Some(Some(b)) => {
                        out.push(FOUND);
                        out.extend_from_slice(&(b.len() as u64).to_le_bytes());
                        out.extend_from_slice(&b);
                        sent += 1;
                        payload += b.len() as u64;
                    }
                    Some(None) => {
                        out.push(MISSING);
                        out.extend_from_slice(&0u64.to_le_bytes());
                    }
                    None => {
                        out.push(NOT_SENT);
                        out.extend_from_slice(&0u64.to_le_bytes());
                    }
                }
            }
            (200, out, sent, payload)
        }
        ("GET" | "POST", _) => (404, Vec::new(), 0, 0),
        _ => (405, Vec::new(), 0, 0),
    }
}
