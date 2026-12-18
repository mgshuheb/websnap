//! A connection to one mesh node.

use std::io::BufReader;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde::Deserialize;

use super::tls::Credentials;
use super::{FOUND, MAX_BATCH, MAX_HAVE, MISSING, NOT_SENT, encode_ids, wire};
use crate::{Error, ObjectId, Result};

const CONNECT: Duration = Duration::from_secs(5);
const READ: Duration = Duration::from_secs(30);
/// Idle connections kept per peer.
const POOL: usize = 8;
/// A pooled connection unused this long is closed rather than reused: the
/// server closes idle connections after five seconds to free its slots.
const POOL_IDLE: Duration = Duration::from_secs(4);

type Conn = BufReader<StreamOwned<ClientConnection, TcpStream>>;

/// A mesh node, reached at an address and authenticated by its name.
pub struct Peer {
    name: String,
    addr: String,
    server_name: ServerName<'static>,
    creds: Arc<Credentials>,
    /// Idle connections, when each was last used and under which client
    /// configuration it was made.
    pool: Mutex<Vec<(Instant, Arc<ClientConfig>, Conn)>>,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer").field("name", &self.name).field("addr", &self.addr).finish_non_exhaustive()
    }
}

/// What a node says about itself.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct PeerInfo {
    pub node: String,
    pub group: String,
    pub version: String,
    pub snapshots: Vec<AdmittedSnapshot>,
    pub stats: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct AdmittedSnapshot {
    pub snapshot: ObjectId,
    /// Whether its manifest has arrived, so its objects can be served.
    pub servable: bool,
}

fn transport(peer: &str, e: impl std::fmt::Display) -> Error {
    Error::Transport(format!("mesh peer {peer}: {e}"))
}

impl Peer {
    /// A node called `name` (the DNS name in its certificate) listening at
    /// `addr` (`host:port`).
    pub fn new(name: &str, addr: &str, creds: Arc<Credentials>) -> Result<Peer> {
        let server_name = ServerName::try_from(name.to_string())
            .map_err(|_| Error::InvalidArgument(format!("mesh node name {name:?} is not a valid DNS name")))?;
        if !addr.contains(':') {
            return Err(Error::InvalidArgument(format!("mesh node {name}: address {addr:?} needs a port")));
        }
        Ok(Peer { name: name.into(), addr: addr.into(), server_name, creds, pool: Mutex::new(Vec::new()) })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn addr(&self) -> &str {
        &self.addr
    }

    fn connect(&self) -> Result<(Arc<ClientConfig>, Conn)> {
        let cfg = self.creds.client();
        let addrs: Vec<SocketAddr> =
            self.addr.to_socket_addrs().map_err(|e| transport(&self.name, format!("{}: {e}", self.addr)))?.collect();
        let mut last = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, CONNECT) {
                Ok(sock) => {
                    sock.set_nodelay(true).ok();
                    sock.set_read_timeout(Some(READ)).map_err(|e| transport(&self.name, e))?;
                    sock.set_write_timeout(Some(READ)).map_err(|e| transport(&self.name, e))?;
                    let conn = ClientConnection::new(cfg.clone(), self.server_name.clone())
                        .map_err(|e| transport(&self.name, e))?;
                    let mut s = StreamOwned::new(conn, sock);
                    while s.conn.is_handshaking() {
                        s.conn
                            .complete_io(&mut s.sock)
                            .map_err(|e| transport(&self.name, format!("TLS handshake failed: {e}")))?;
                    }
                    return Ok((cfg, BufReader::with_capacity(64 << 10, s)));
                }
                Err(e) => last = Some(e),
            }
        }
        Err(match last {
            Some(e) => transport(&self.name, format!("{}: {e}", self.addr)),
            None => transport(&self.name, format!("{} does not resolve", self.addr)),
        })
    }

    /// Sends a request on a pooled connection, or a new one. A pooled
    /// connection the server has since closed is retried once on a new one.
    fn request(&self, method: &str, path: &str, body: &[u8], limit: u64) -> Result<(u16, Vec<u8>)> {
        let pooled = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            // Connections made under earlier credentials (before a
            // revocation, say) are not reused: the server is checked again.
            let cfg = self.creds.client();
            pool.retain(|(t, c, _)| t.elapsed() < POOL_IDLE && Arc::ptr_eq(c, &cfg));
            pool.pop().map(|(_, c, conn)| (c, conn))
        };
        let fresh = pooled.is_none();
        let (mut cfg, mut conn) = match pooled {
            Some(c) => c,
            None => self.connect()?,
        };
        let attempt = |conn: &mut Conn| -> std::io::Result<(u16, Vec<u8>, bool)> {
            wire::write_request(conn.get_mut(), method, &self.name, path, body)?;
            let until = Instant::now() + wire::allowance(limit);
            wire::read_response(&mut wire::Deadline { inner: conn, until }, limit)
        };
        let (status, body, close) = match attempt(&mut conn) {
            Ok(r) => r,
            Err(_) if !fresh => {
                (cfg, conn) = self.connect()?;
                attempt(&mut conn).map_err(|e| transport(&self.name, e))?
            }
            Err(e) => return Err(transport(&self.name, e)),
        };
        if !close {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if pool.len() < POOL {
                pool.push((Instant::now(), cfg, conn));
            }
        }
        Ok((status, body))
    }

    fn get(&self, path: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        match self.request("GET", path, b"", limit)? {
            (200, b) => Ok(Some(b)),
            (404, _) => Ok(None),
            (503, _) => Err(transport(&self.name, "busy")),
            (s, _) => Err(transport(&self.name, format!("answered {s} to {path}"))),
        }
    }

    pub fn info(&self) -> Result<PeerInfo> {
        let b = self.get("/v1/info", 1 << 20)?.ok_or_else(|| transport(&self.name, "no info"))?;
        serde_json::from_slice(&b).map_err(|e| transport(&self.name, format!("bad info: {e}")))
    }

    /// The descriptor of an admitted snapshot, as the node has it. Its
    /// content is untrusted until checked against the snapshot identity.
    pub fn descriptor(&self, snapshot: &ObjectId) -> Result<Option<Vec<u8>>> {
        self.get(&format!("/v1/snapshots/{}", snapshot.to_hex()), 1 << 20)
    }

    pub fn manifest(&self, id: &ObjectId, limit: u64) -> Result<Option<Vec<u8>>> {
        self.get(&format!("/v1/manifests/{}", id.to_hex()), limit)
    }

    /// Which of `ids` the node holds for `snapshot`; `None` if the snapshot
    /// is not servable there.
    pub fn have(&self, snapshot: &ObjectId, ids: &[ObjectId]) -> Result<Option<Vec<bool>>> {
        let mut out = Vec::with_capacity(ids.len());
        for chunk in ids.chunks(MAX_HAVE) {
            let (status, bits) = self.request("POST", "/v1/have", &encode_ids(snapshot, chunk), MAX_HAVE as u64)?;
            match status {
                200 if bits.len() == chunk.len().div_ceil(8) => {
                    out.extend((0..chunk.len()).map(|i| bits[i / 8] & (1 << (i % 8)) != 0));
                }
                404 => return Ok(None),
                s => return Err(transport(&self.name, format!("answered {s} to have"))),
            }
        }
        Ok(Some(out))
    }

    /// Fetches up to [`MAX_BATCH`] objects of `snapshot`. Each answer is
    /// `Found(body)` (unverified), `Missing`, or `NotSent` (over the batch
    /// budget: ask again). `limit` bounds the whole answer.
    pub fn objects(&self, snapshot: &ObjectId, ids: &[ObjectId], limit: u64) -> Result<Vec<Fetched>> {
        assert!(ids.len() <= MAX_BATCH, "batch too large");
        let (status, body) = self.request("POST", "/v1/objects", &encode_ids(snapshot, ids), limit)?;
        match status {
            200 => {}
            404 => return Ok(ids.iter().map(|_| Fetched::Missing).collect()),
            s => return Err(transport(&self.name, format!("answered {s} to objects"))),
        }
        let mut out = Vec::with_capacity(ids.len());
        let mut rest = &body[..];
        for _ in ids {
            if rest.len() < 9 {
                return Err(transport(&self.name, "truncated objects answer"));
            }
            let len = u64::from_le_bytes(rest[1..9].try_into().expect("8 bytes"));
            let (status, after) = (rest[0], &rest[9..]);
            if len > after.len() as u64 {
                return Err(transport(&self.name, "truncated objects answer"));
            }
            let (data, after) = after.split_at(len as usize);
            out.push(match status {
                FOUND => Fetched::Found(data.to_vec()),
                MISSING => Fetched::Missing,
                NOT_SENT => Fetched::NotSent,
                _ => return Err(transport(&self.name, "bad object status")),
            });
            rest = after;
        }
        Ok(out)
    }
}

/// One object of an `objects` answer.
#[derive(Debug)]
pub enum Fetched {
    Found(Vec<u8>),
    Missing,
    NotSent,
}
