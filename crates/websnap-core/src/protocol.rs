//! Framed transfer protocol (see `spec/transfer.md`).
//!
//! Every message is a frame: a one-byte type, a four-byte little-endian
//! payload length and a canonical CBOR payload. Frame sizes are bounded, so
//! a peer can never make the other side allocate more than the negotiated
//! maximum.

use std::io::{Read, Write};

use crate::cbor::{self, MapReader, Value};
use crate::codec::Codec;
use crate::{Error, ObjectId, Result};

pub const PROTOCOL_VERSION: u64 = 1;
/// Largest frame either side accepts before negotiation.
pub const DEFAULT_MAX_FRAME: u32 = 32 << 20;
/// Target size of one object batch.
pub const BATCH_BYTES: usize = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Hello = 1,
    Offer = 2,
    Request = 3,
    Status = 4,
    Manifest = 5,
    Want = 6,
    Objects = 7,
    Done = 8,
    Result = 9,
    Error = 10,
    Packed = 11,
}

impl FrameType {
    fn from_u8(v: u8) -> Option<FrameType> {
        use FrameType::*;
        Some(match v {
            1 => Hello,
            2 => Offer,
            3 => Request,
            4 => Status,
            5 => Manifest,
            6 => Want,
            7 => Objects,
            8 => Done,
            9 => Result,
            10 => Error,
            11 => Packed,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Hello(Hello),
    /// Sender announces the snapshot it will provide. `activate` asks the
    /// receiver to publish it as the current release once complete.
    Offer {
        descriptor: String,
        activate: bool,
        /// Reference name the receiver should point at the snapshot once it
        /// is complete.
        name: Option<String>,
    },
    /// Initiator asks the peer to act as sender for a snapshot.
    Request {
        snapshot: String,
    },
    /// Receiver's answer to an offer, listing manifests it holds that the
    /// sender may use as a delta base for the new manifest.
    Status {
        status: Status,
        bases: Vec<ObjectId>,
    },
    /// The manifest, either encoded with `codec` or, with `base`, as a zstd
    /// frame referencing the raw bytes of that manifest.
    Manifest {
        codec: Codec,
        raw_len: u64,
        payload: Vec<u8>,
        base: Option<ObjectId>,
    },
    /// Blobs the receiver needs. `last` marks the final want frame.
    Want {
        ids: Vec<ObjectId>,
        last: bool,
    },
    Objects(Vec<WireObject>),
    /// An `Objects` frame body compressed as a whole, so that compression
    /// spans object boundaries. Expanded into `Objects` by [`Conn::recv`].
    Packed {
        codec: Codec,
        raw_len: u64,
        payload: Vec<u8>,
    },
    Done,
    Result {
        ok: bool,
        message: String,
        activated: bool,
        /// With activation, the release that was current before it.
        previous: Option<ObjectId>,
    },
    Error {
        kind: String,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hello {
    pub version: u64,
    pub max_frame: u32,
    pub codecs: Vec<Codec>,
    pub agent: String,
    /// Optional protocol features this side accepts, e.g. [`FEATURE_PACKED`].
    pub features: Vec<String>,
}

/// The peer accepts `Packed` frames.
pub const FEATURE_PACKED: &str = "packed";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Snapshot already retained with all content: nothing to send.
    Complete,
    NeedManifest,
    HaveManifest,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WireObject {
    pub id: ObjectId,
    pub codec: Codec,
    pub raw_len: u64,
    pub payload: Vec<u8>,
}

impl Message {
    fn frame_type(&self) -> FrameType {
        match self {
            Message::Hello(_) => FrameType::Hello,
            Message::Offer { .. } => FrameType::Offer,
            Message::Request { .. } => FrameType::Request,
            Message::Status { .. } => FrameType::Status,
            Message::Manifest { .. } => FrameType::Manifest,
            Message::Want { .. } => FrameType::Want,
            Message::Objects(_) => FrameType::Objects,
            Message::Packed { .. } => FrameType::Packed,
            Message::Done => FrameType::Done,
            Message::Result { .. } => FrameType::Result,
            Message::Error { .. } => FrameType::Error,
        }
    }

    fn to_value(&self) -> Value {
        let bytes = |id: &ObjectId| Value::Bytes(id.0.to_vec());
        match self {
            Message::Hello(h) => Value::Map(vec![
                (0, Value::Uint(h.version)),
                (1, Value::Uint(h.max_frame as u64)),
                (2, Value::Array(h.codecs.iter().map(|c| Value::Uint(*c as u64)).collect())),
                (3, Value::Text(h.agent.clone())),
                (4, Value::Array(h.features.iter().map(|f| Value::Text(f.clone())).collect())),
            ]),
            Message::Offer { descriptor, activate, name } => {
                let mut m = vec![(0, Value::Text(descriptor.clone())), (1, Value::Bool(*activate))];
                if let Some(n) = name {
                    m.push((2, Value::Text(n.clone())));
                }
                Value::Map(m)
            }
            Message::Request { snapshot } => Value::Map(vec![(0, Value::Text(snapshot.clone()))]),
            Message::Status { status, bases } => {
                Value::Map(vec![(0, Value::Uint(*status as u64)), (1, Value::Array(bases.iter().map(bytes).collect()))])
            }
            Message::Manifest { codec, raw_len, payload, base } => {
                let mut m = vec![
                    (0, Value::Uint(*codec as u64)),
                    (1, Value::Uint(*raw_len)),
                    (2, Value::Bytes(payload.clone())),
                ];
                if let Some(b) = base {
                    m.push((3, bytes(b)));
                }
                Value::Map(m)
            }
            Message::Want { ids, last } => {
                let mut flat = Vec::with_capacity(ids.len() * 32);
                for id in ids {
                    flat.extend_from_slice(id.as_bytes());
                }
                Value::Map(vec![(0, Value::Bytes(flat)), (1, Value::Bool(*last))])
            }
            Message::Objects(objs) => Value::Map(vec![(
                0,
                Value::Array(
                    objs.iter()
                        .map(|o| {
                            Value::Array(vec![
                                bytes(&o.id),
                                Value::Uint(o.codec as u64),
                                Value::Uint(o.raw_len),
                                Value::Bytes(o.payload.clone()),
                            ])
                        })
                        .collect(),
                ),
            )]),
            Message::Packed { codec, raw_len, payload } => Value::Map(vec![
                (0, Value::Uint(*codec as u64)),
                (1, Value::Uint(*raw_len)),
                (2, Value::Bytes(payload.clone())),
            ]),
            Message::Done => Value::Map(vec![]),
            Message::Result { ok, message, activated, previous } => {
                let mut m =
                    vec![(0, Value::Bool(*ok)), (1, Value::Text(message.clone())), (2, Value::Bool(*activated))];
                if let Some(p) = previous {
                    m.push((3, bytes(p)));
                }
                Value::Map(m)
            }
            Message::Error { kind, message } => {
                Value::Map(vec![(0, Value::Text(kind.clone())), (1, Value::Text(message.clone()))])
            }
        }
    }

    fn from_value(t: FrameType, v: Value) -> std::result::Result<Message, cbor::DecodeError> {
        use cbor::DecodeError as E;
        let mut m = MapReader::new(v)?;
        let id = |v: Value| ObjectId::from_slice(&v.into_bytes()?).ok_or(E("identity must be 32 bytes"));
        let codec = |v: &Value| u8::try_from(v.as_uint()?).ok().and_then(Codec::from_u8).ok_or(E("unknown codec"));
        let msg = match t {
            FrameType::Hello => Message::Hello(Hello {
                version: m.required(0)?.as_uint()?,
                max_frame: u32::try_from(m.required(1)?.as_uint()?).map_err(|_| E("max frame too large"))?,
                codecs: m.required(2)?.into_array()?.iter().filter_map(|c| codec(c).ok()).collect(),
                agent: m.required(3)?.into_text()?,
                features: match m.optional(4) {
                    None => Vec::new(),
                    Some(v) => {
                        let list = v.into_array()?;
                        if list.len() > 64 {
                            return Err(E("too many features"));
                        }
                        list.into_iter().map(|f| f.into_text()).collect::<std::result::Result<_, _>>()?
                    }
                },
            }),
            FrameType::Offer => Message::Offer {
                descriptor: m.required(0)?.into_text()?,
                activate: m.required(1)?.as_bool()?,
                name: m.optional(2).map(|v| v.into_text()).transpose()?,
            },
            FrameType::Request => Message::Request { snapshot: m.required(0)?.into_text()? },
            FrameType::Status => Message::Status {
                status: match m.required(0)?.as_uint()? {
                    0 => Status::Complete,
                    1 => Status::NeedManifest,
                    2 => Status::HaveManifest,
                    _ => return Err(E("unknown status")),
                },
                bases: {
                    let list = m.required(1)?.into_array()?;
                    if list.len() > 16 {
                        return Err(E("too many base manifests"));
                    }
                    list.into_iter().map(id).collect::<std::result::Result<_, _>>()?
                },
            },
            FrameType::Manifest => Message::Manifest {
                codec: codec(&m.required(0)?)?,
                raw_len: m.required(1)?.as_uint()?,
                payload: m.required(2)?.into_bytes()?,
                base: m.optional(3).map(id).transpose()?,
            },
            FrameType::Packed => Message::Packed {
                codec: codec(&m.required(0)?)?,
                raw_len: m.required(1)?.as_uint()?,
                payload: m.required(2)?.into_bytes()?,
            },
            FrameType::Want => {
                let flat = m.required(0)?.into_bytes()?;
                if flat.len() % 32 != 0 {
                    return Err(E("want list is not a whole number of identities"));
                }
                Message::Want {
                    ids: flat.as_chunks::<32>().0.iter().map(|c| ObjectId(*c)).collect(),
                    last: m.required(1)?.as_bool()?,
                }
            }
            FrameType::Objects => Message::Objects(
                m.required(0)?
                    .into_array()?
                    .into_iter()
                    .map(|o| {
                        let f = o.into_array()?;
                        let [i, c, r, p]: [Value; 4] = f.try_into().map_err(|_| E("object must have 4 fields"))?;
                        Ok(WireObject {
                            id: id(i)?,
                            codec: codec(&c)?,
                            raw_len: r.as_uint()?,
                            payload: p.into_bytes()?,
                        })
                    })
                    .collect::<std::result::Result<_, _>>()?,
            ),
            FrameType::Done => Message::Done,
            FrameType::Result => Message::Result {
                ok: m.required(0)?.as_bool()?,
                message: m.required(1)?.into_text()?,
                activated: m.required(2)?.as_bool()?,
                previous: m.optional(3).map(id).transpose()?,
            },
            FrameType::Error => {
                Message::Error { kind: m.required(0)?.into_text()?, message: m.required(1)?.into_text()? }
            }
        };
        m.finish()?;
        Ok(msg)
    }
}

/// Byte counters for protocol accounting.
#[derive(Debug, Default, Clone, Copy, serde::Serialize)]
pub struct WireStats {
    pub frames_sent: u64,
    pub frames_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    /// Object payload bytes (application content), both directions.
    pub payload_bytes: u64,
}

pub struct Conn<R: Read, W: Write> {
    reader: R,
    writer: W,
    pub max_frame: u32,
    pub stats: WireStats,
}

impl<R: Read, W: Write> Conn<R, W> {
    pub fn new(reader: R, writer: W) -> Self {
        Conn { reader, writer, max_frame: DEFAULT_MAX_FRAME, stats: WireStats::default() }
    }

    pub fn send(&mut self, msg: &Message) -> Result<()> {
        let body = cbor::encode(&msg.to_value());
        if body.len() > self.max_frame as usize {
            return Err(Error::Protocol(format!("outgoing frame of {} bytes exceeds the limit", body.len())));
        }
        let mut head = [0u8; 5];
        head[0] = msg.frame_type() as u8;
        head[1..].copy_from_slice(&(body.len() as u32).to_le_bytes());
        let io = |e: std::io::Error| Error::Transport(format!("sending to peer: {e}"));
        self.writer.write_all(&head).map_err(io)?;
        self.writer.write_all(&body).map_err(io)?;
        if !matches!(msg, Message::Objects(_) | Message::Packed { .. }) {
            self.writer.flush().map_err(io)?;
        } else if let Message::Objects(o) = msg {
            self.stats.payload_bytes += o.iter().map(|o| o.payload.len() as u64).sum::<u64>();
        }
        if let Message::Packed { payload, .. } = msg {
            self.stats.payload_bytes += payload.len() as u64;
        }
        self.stats.frames_sent += 1;
        self.stats.bytes_sent += 5 + body.len() as u64;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<()> {
        self.writer.flush().map_err(|e| Error::Transport(format!("sending to peer: {e}")))
    }

    pub fn recv(&mut self) -> Result<Message> {
        let mut head = [0u8; 5];
        self.reader.read_exact(&mut head).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                Error::Transport("connection closed by peer".into())
            } else {
                Error::Transport(format!("receiving from peer: {e}"))
            }
        })?;
        let t =
            FrameType::from_u8(head[0]).ok_or_else(|| Error::Protocol(format!("unknown frame type {}", head[0])))?;
        let len = u32::from_le_bytes(head[1..].try_into().unwrap());
        if len > self.max_frame {
            return Err(Error::Protocol(format!(
                "incoming frame of {len} bytes exceeds the limit of {}",
                self.max_frame
            )));
        }
        let mut body = vec![0u8; len as usize];
        self.reader.read_exact(&mut body).map_err(|e| Error::Transport(format!("receiving from peer: {e}")))?;
        self.stats.frames_received += 1;
        self.stats.bytes_received += 5 + len as u64;
        let v = cbor::decode(&body).map_err(|e| Error::Protocol(format!("malformed {t:?} frame: {}", e.0)))?;
        let mut msg =
            Message::from_value(t, v).map_err(|e| Error::Protocol(format!("malformed {t:?} frame: {}", e.0)))?;
        if let Message::Packed { codec, raw_len, payload } = msg {
            self.stats.payload_bytes += payload.len() as u64;
            msg = unpack(codec, raw_len, &payload, self.max_frame)?;
            return Ok(msg);
        }
        if let Message::Objects(o) = &msg {
            self.stats.payload_bytes += o.iter().map(|o| o.payload.len() as u64).sum::<u64>();
        }
        if let Message::Error { kind, message } = msg {
            return Err(remote_error(&kind, message));
        }
        Ok(msg)
    }

    pub fn into_parts(self) -> (R, W) {
        (self.reader, self.writer)
    }
}

/// Builds a `Packed` frame from objects: their content is sent raw inside one
/// zstd stream.
pub fn pack_objects(objs: &[WireObject]) -> Message {
    let body = cbor::encode(&Message::Objects(objs.to_vec()).to_value());
    let payload = crate::codec::encode(Codec::Zstd, &body);
    Message::Packed { codec: Codec::Zstd, raw_len: body.len() as u64, payload }
}

fn unpack(codec: Codec, raw_len: u64, payload: &[u8], max_frame: u32) -> Result<Message> {
    if raw_len > max_frame as u64 {
        return Err(Error::Protocol(format!("packed frame expands to {raw_len} bytes; the limit is {max_frame}")));
    }
    let malformed = |e: String| Error::Protocol(format!("malformed Packed frame: {e}"));
    let body = crate::codec::decode(codec, payload, raw_len as usize, ObjectId::default())
        .map_err(|e| malformed(e.to_string()))?;
    // A packed body is decompressed, so its size says nothing about what the
    // peer sent. Each object is five items in at least 38 bytes ([id, codec,
    // length, payload]); anything denser is not an Objects body.
    let v = cbor::decode_with_budget(&body, body.len() / 7 + 16).map_err(|e| malformed(e.0.into()))?;
    match Message::from_value(FrameType::Objects, v).map_err(|e| malformed(e.0.into()))? {
        m @ Message::Objects(_) => Ok(m),
        _ => Err(malformed("not an Objects body".into())),
    }
}

/// Maps an error reported by the peer back to a local error class.
fn remote_error(kind: &str, message: String) -> Error {
    let message = format!("peer reported: {message}");
    match kind {
        "not_found" => Error::SnapshotNotFound(message),
        "integrity" => Error::Integrity(message),
        "authentication" => Error::Authentication(message),
        "conflict" => Error::Conflict(message),
        "unsupported" => Error::Unsupported(message),
        "limit" => Error::LimitExceeded(message),
        "hook" => Error::Hook(message),
        // The receiver's own disk or files: out of space, say.
        "io" => Error::Io { op: "error", path: "on the peer".into(), source: std::io::Error::other(message) },
        "invalid_input" => Error::InvalidArgument(message),
        // A peer that stopped or lost a connection of its own.
        "transport" | "cancelled" => Error::Transport(message),
        _ => Error::Protocol(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(m: Message) {
        let mut buf = Vec::new();
        Conn::new(&[][..], &mut buf).send(&m).unwrap();
        let mut c = Conn::new(&buf[..], Vec::new());
        assert_eq!(c.recv().unwrap(), m);
    }

    #[test]
    fn messages_round_trip() {
        round_trip(Message::Hello(Hello {
            version: 1,
            max_frame: 1 << 20,
            codecs: vec![Codec::Raw, Codec::Zstd],
            agent: "t".into(),
            features: vec![FEATURE_PACKED.into()],
        }));
        let objs =
            vec![WireObject { id: ObjectId::blob(b"ab"), codec: Codec::Raw, raw_len: 2, payload: b"ab".to_vec() }];
        let mut wire = Vec::new();
        Conn::new(std::io::empty(), &mut wire).send(&pack_objects(&objs)).unwrap();
        assert_eq!(Conn::new(&wire[..], std::io::sink()).recv().unwrap(), Message::Objects(objs));
        round_trip(Message::Want { ids: vec![ObjectId::blob(b"a"), ObjectId::blob(b"b")], last: true });
        round_trip(Message::Objects(vec![WireObject {
            id: ObjectId::blob(b"a"),
            codec: Codec::Raw,
            raw_len: 1,
            payload: b"a".to_vec(),
        }]));
        round_trip(Message::Status { status: Status::NeedManifest, bases: vec![ObjectId::blob(b"m")] });
        round_trip(Message::Manifest {
            codec: Codec::Zstd,
            raw_len: 3,
            payload: vec![1],
            base: Some(ObjectId::blob(b"b")),
        });
        round_trip(Message::Done);
        round_trip(Message::Result { ok: true, message: String::new(), activated: false, previous: None });
        round_trip(Message::Result {
            ok: true,
            message: String::new(),
            activated: true,
            previous: Some(ObjectId::from_slice(&[7; 32]).unwrap()),
        });
    }

    #[test]
    fn rejects_oversized_and_unknown_frames() {
        let mut c = Conn::new(&[7u8, 0xff, 0xff, 0xff, 0x7f][..], Vec::new());
        assert!(matches!(c.recv(), Err(Error::Protocol(_))));
        let mut c = Conn::new(&[99u8, 0, 0, 0, 0][..], Vec::new());
        assert!(matches!(c.recv(), Err(Error::Protocol(_))));
        let mut c = Conn::new(&[6u8, 3, 0, 0, 0, 0xa1, 0x00, 0x41][..], Vec::new());
        assert!(c.recv().is_err());
        let mut c = Conn::new(&[6u8, 10][..], Vec::new());
        assert!(matches!(c.recv(), Err(Error::Transport(_))));
    }

    #[test]
    fn packed_frames_cannot_expand_into_huge_value_trees() {
        // Many small objects, including empty ones, still unpack.
        let objs: Vec<WireObject> = (0..5000u32)
            .map(|i| {
                let data = if i % 2 == 0 { Vec::new() } else { i.to_le_bytes().to_vec() };
                WireObject { id: ObjectId::blob(&data), codec: Codec::Raw, raw_len: data.len() as u64, payload: data }
            })
            .collect();
        let mut wire = Vec::new();
        Conn::new(std::io::empty(), &mut wire).send(&pack_objects(&objs)).unwrap();
        assert_eq!(Conn::new(&wire[..], std::io::sink()).recv().unwrap(), Message::Objects(objs));
        // A few hundred compressed bytes declaring an array of a million zeros.
        let mut body = Vec::new();
        cbor::head(&mut body, 4, 1_000_000);
        body.resize(body.len() + 1_000_000, 0);
        let packed = Message::Packed {
            codec: Codec::Zstd,
            raw_len: body.len() as u64,
            payload: crate::codec::encode(Codec::Zstd, &body),
        };
        let mut wire = Vec::new();
        Conn::new(std::io::empty(), &mut wire).send(&packed).unwrap();
        assert!(wire.len() < 1000);
        let err = Conn::new(&wire[..], std::io::sink()).recv().unwrap_err().to_string();
        assert!(err.contains("too many items"), "{err}");
    }

    #[test]
    fn remote_errors_surface() {
        let mut buf = Vec::new();
        Conn::new(&[][..], &mut buf).send(&Message::Error { kind: "not_found".into(), message: "x".into() }).unwrap();
        assert!(matches!(Conn::new(&buf[..], Vec::new()).recv(), Err(Error::SnapshotNotFound(_))));
        for (kind, local) in [
            ("integrity", crate::ErrorKind::Integrity),
            ("io", crate::ErrorKind::Io),
            ("invalid_input", crate::ErrorKind::InvalidInput),
            ("transport", crate::ErrorKind::Transport),
            ("cancelled", crate::ErrorKind::Transport),
            ("hook", crate::ErrorKind::Hook),
            ("something new", crate::ErrorKind::Protocol),
        ] {
            let mut buf = Vec::new();
            let m = Message::Error { kind: kind.into(), message: "no space left on device".into() };
            Conn::new(&[][..], &mut buf).send(&m).unwrap();
            let e = Conn::new(&buf[..], Vec::new()).recv().unwrap_err();
            assert_eq!(e.kind(), local, "{kind}: {e}");
            assert!(e.to_string().contains("no space left on device"), "{e}");
        }
    }
}
