//! Minimal deterministic CBOR (RFC 8949 §4.2.1 core deterministic encoding).
//!
//! Only the subset used by WebSnap metadata is supported: unsigned integers,
//! byte strings, text strings, arrays, maps with unsigned integer keys in
//! strictly ascending order, and booleans. All lengths are definite and all
//! arguments use their shortest encoding. The decoder rejects anything else,
//! which makes every accepted document canonical.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Uint(u64),
    Bytes(Vec<u8>),
    Text(String),
    Array(Vec<Value>),
    Map(Vec<(u64, Value)>),
    Bool(bool),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeError(pub &'static str);

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

const MAX_DEPTH: usize = 16;

pub fn encode(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    encode_into(value, &mut out);
    out
}

pub fn encode_into(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Uint(n) => head(out, 0, *n),
        Value::Bytes(b) => {
            head(out, 2, b.len() as u64);
            out.extend_from_slice(b);
        }
        Value::Text(s) => {
            head(out, 3, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Array(items) => {
            head(out, 4, items.len() as u64);
            for v in items {
                encode_into(v, out);
            }
        }
        Value::Map(entries) => {
            debug_assert!(entries.windows(2).all(|w| w[0].0 < w[1].0));
            head(out, 5, entries.len() as u64);
            for (k, v) in entries {
                head(out, 0, *k);
                encode_into(v, out);
            }
        }
        Value::Bool(b) => out.push(if *b { 0xf5 } else { 0xf4 }),
    }
}

/// Writes a CBOR initial byte and argument in shortest form.
pub fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | n as u8);
    } else if n <= 0xff {
        out.extend_from_slice(&[m | 24, n as u8]);
    } else if n <= 0xffff {
        out.push(m | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= 0xffff_ffff {
        out.push(m | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

/// Decodes exactly one canonical value spanning all of `input`.
///
/// A decoded [`Value`] is far larger than its encoding (a one-byte integer
/// becomes a 32-byte node), so the number of items is capped at one per four
/// input bytes plus a small allowance. The metadata decoded this way
/// (protocol frames, bundle headers and indexes) carries a 32-byte identity
/// for every handful of items and stays below that ratio; manifests, whose
/// entries can legitimately be denser, are decoded by [`Reader`] instead.
pub fn decode(input: &[u8]) -> Result<Value, DecodeError> {
    decode_with_budget(input, input.len() / 4 + 256)
}

/// [`decode`] with an explicit cap on the number of items.
pub fn decode_with_budget(input: &[u8], max_items: usize) -> Result<Value, DecodeError> {
    let mut d = Decoder { input, pos: 0, budget: max_items };
    let v = d.value(0)?;
    if d.pos != input.len() {
        return Err(DecodeError("trailing bytes after CBOR value"));
    }
    Ok(v)
}

struct Decoder<'a> {
    input: &'a [u8],
    pos: usize,
    /// Items that may still be decoded.
    budget: usize,
}

/// Pull-style access to a canonical CBOR document, for decoders that build
/// typed structures directly and so never hold a generic [`Value`] tree.
pub struct Reader<'a>(Decoder<'a>);

impl<'a> Reader<'a> {
    pub fn new(input: &'a [u8]) -> Self {
        Reader(Decoder { input, pos: 0, budget: usize::MAX })
    }

    fn expect(&mut self, major: u8) -> Result<u64, DecodeError> {
        if self.0.remaining() > 0 && self.0.input[self.0.pos] >> 5 == 7 {
            return Err(DecodeError("unexpected CBOR simple value"));
        }
        let (m, n) = self.0.head()?;
        if m != major {
            return Err(DecodeError("unexpected CBOR major type"));
        }
        Ok(n)
    }

    /// Starts a map; returns its number of entries.
    pub fn map(&mut self) -> Result<usize, DecodeError> {
        let n = self.expect(5)?;
        self.0.len(n, 2)
    }

    /// Reads the next map key, which must be greater than the previous one.
    pub fn key(&mut self, prev: &mut Option<u64>) -> Result<u64, DecodeError> {
        let k = self.expect(0)?;
        if prev.is_some_and(|p| p >= k) {
            return Err(DecodeError("map keys must be strictly ascending"));
        }
        *prev = Some(k);
        Ok(k)
    }

    /// Starts an array; returns its number of items.
    pub fn array(&mut self) -> Result<usize, DecodeError> {
        let n = self.expect(4)?;
        self.0.len(n, 1)
    }

    pub fn uint(&mut self) -> Result<u64, DecodeError> {
        self.expect(0)
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = self.expect(2)?;
        let n = self.0.len(n, 1)?;
        let start = self.0.pos;
        self.0.take(n)?;
        Ok(&self.0.input[start..start + n])
    }

    pub fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.0.take(1)?[0] {
            0xf4 => Ok(false),
            0xf5 => Ok(true),
            _ => Err(DecodeError("expected boolean")),
        }
    }

    /// Fails unless the whole input has been consumed.
    pub fn finish(self) -> Result<(), DecodeError> {
        if self.0.remaining() == 0 { Ok(()) } else { Err(DecodeError("trailing bytes after CBOR value")) }
    }
}

impl Decoder<'_> {
    fn remaining(&self) -> usize {
        self.input.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&[u8], DecodeError> {
        if n > self.remaining() {
            return Err(DecodeError("truncated CBOR value"));
        }
        let s = &self.input[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn head(&mut self) -> Result<(u8, u64), DecodeError> {
        let b = self.take(1)?[0];
        let major = b >> 5;
        let info = b & 31;
        let n = match info {
            0..=23 => info as u64,
            24 => {
                let v = self.take(1)?[0] as u64;
                if v < 24 {
                    return Err(DecodeError("non-canonical integer encoding"));
                }
                v
            }
            25 => {
                let v = u16::from_be_bytes(self.take(2)?.try_into().unwrap()) as u64;
                if v <= 0xff {
                    return Err(DecodeError("non-canonical integer encoding"));
                }
                v
            }
            26 => {
                let v = u32::from_be_bytes(self.take(4)?.try_into().unwrap()) as u64;
                if v <= 0xffff {
                    return Err(DecodeError("non-canonical integer encoding"));
                }
                v
            }
            27 => {
                let v = u64::from_be_bytes(self.take(8)?.try_into().unwrap());
                if v <= 0xffff_ffff {
                    return Err(DecodeError("non-canonical integer encoding"));
                }
                v
            }
            _ => return Err(DecodeError("unsupported CBOR additional information")),
        };
        Ok((major, n))
    }

    fn len(&self, n: u64, min_item_size: usize) -> Result<usize, DecodeError> {
        // Every item occupies at least `min_item_size` bytes, so a length that
        // cannot fit in the remaining input is rejected before allocating.
        let n = usize::try_from(n).map_err(|_| DecodeError("length overflow"))?;
        if n.checked_mul(min_item_size).is_none_or(|t| t > self.remaining()) {
            return Err(DecodeError("CBOR length exceeds input"));
        }
        Ok(n)
    }

    fn value(&mut self, depth: usize) -> Result<Value, DecodeError> {
        if depth > MAX_DEPTH {
            return Err(DecodeError("CBOR nesting too deep"));
        }
        self.budget = self.budget.checked_sub(1).ok_or(DecodeError("CBOR document has too many items for its size"))?;
        if self.remaining() > 0 && self.input[self.pos] >> 5 == 7 {
            return match self.take(1)?[0] {
                0xf4 => Ok(Value::Bool(false)),
                0xf5 => Ok(Value::Bool(true)),
                _ => Err(DecodeError("unsupported CBOR simple value")),
            };
        }
        let (major, n) = self.head()?;
        match major {
            0 => Ok(Value::Uint(n)),
            2 => {
                let n = self.len(n, 1)?;
                Ok(Value::Bytes(self.take(n)?.to_vec()))
            }
            3 => {
                let n = self.len(n, 1)?;
                let s = std::str::from_utf8(self.take(n)?).map_err(|_| DecodeError("invalid UTF-8 in text string"))?;
                Ok(Value::Text(s.to_owned()))
            }
            4 => {
                let n = self.len(n, 1)?;
                let mut items = Vec::with_capacity(n.min(self.budget));
                for _ in 0..n {
                    items.push(self.value(depth + 1)?);
                }
                Ok(Value::Array(items))
            }
            5 => {
                let n = self.len(n, 2)?;
                let mut entries: Vec<(u64, Value)> = Vec::with_capacity(n.min(self.budget));
                for _ in 0..n {
                    let (kmaj, k) = self.head()?;
                    if kmaj != 0 {
                        return Err(DecodeError("map keys must be unsigned integers"));
                    }
                    if entries.last().is_some_and(|(prev, _)| *prev >= k) {
                        return Err(DecodeError("map keys must be strictly ascending"));
                    }
                    entries.push((k, self.value(depth + 1)?));
                }
                Ok(Value::Map(entries))
            }
            _ => Err(DecodeError("unsupported CBOR major type")),
        }
    }
}

/// Typed accessors used by the metadata decoders.
impl Value {
    pub fn into_map(self) -> Result<Vec<(u64, Value)>, DecodeError> {
        match self {
            Value::Map(m) => Ok(m),
            _ => Err(DecodeError("expected map")),
        }
    }
    pub fn into_array(self) -> Result<Vec<Value>, DecodeError> {
        match self {
            Value::Array(a) => Ok(a),
            _ => Err(DecodeError("expected array")),
        }
    }
    pub fn into_bytes(self) -> Result<Vec<u8>, DecodeError> {
        match self {
            Value::Bytes(b) => Ok(b),
            _ => Err(DecodeError("expected byte string")),
        }
    }
    pub fn into_text(self) -> Result<String, DecodeError> {
        match self {
            Value::Text(s) => Ok(s),
            _ => Err(DecodeError("expected text string")),
        }
    }
    pub fn as_uint(&self) -> Result<u64, DecodeError> {
        match self {
            Value::Uint(n) => Ok(*n),
            _ => Err(DecodeError("expected unsigned integer")),
        }
    }
    pub fn as_bool(&self) -> Result<bool, DecodeError> {
        match self {
            Value::Bool(b) => Ok(*b),
            _ => Err(DecodeError("expected boolean")),
        }
    }
}

/// Consumes map entries in key order, rejecting unknown keys.
pub struct MapReader {
    entries: std::iter::Peekable<std::vec::IntoIter<(u64, Value)>>,
}

impl MapReader {
    pub fn new(value: Value) -> Result<Self, DecodeError> {
        Ok(MapReader { entries: value.into_map()?.into_iter().peekable() })
    }

    pub fn optional(&mut self, key: u64) -> Option<Value> {
        if self.entries.peek().is_some_and(|(k, _)| *k == key) { self.entries.next().map(|(_, v)| v) } else { None }
    }

    pub fn required(&mut self, key: u64) -> Result<Value, DecodeError> {
        self.optional(key).ok_or(DecodeError("missing required map key"))
    }

    pub fn finish(mut self) -> Result<(), DecodeError> {
        match self.entries.next() {
            None => Ok(()),
            Some(_) => Err(DecodeError("unknown map key")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips() {
        let v = Value::Map(vec![
            (0, Value::Uint(1)),
            (1, Value::Bytes(vec![1, 2, 3])),
            (2, Value::Array(vec![Value::Text("é".into()), Value::Bool(true)])),
            (300, Value::Uint(u64::MAX)),
        ]);
        let bytes = encode(&v);
        assert_eq!(decode(&bytes).unwrap(), v);
    }

    #[test]
    fn known_encodings() {
        assert_eq!(encode(&Value::Uint(23)), [0x17]);
        assert_eq!(encode(&Value::Uint(24)), [0x18, 24]);
        assert_eq!(encode(&Value::Uint(256)), [0x19, 1, 0]);
        assert_eq!(encode(&Value::Bytes(vec![])), [0x40]);
        assert_eq!(encode(&Value::Bool(false)), [0xf4]);
    }

    #[test]
    fn rejects_non_canonical_input() {
        assert!(decode(&[0x18, 5]).is_err()); // short value in long form
        assert!(decode(&[0x19, 0, 5]).is_err());
        assert!(decode(&[0x5f]).is_err()); // indefinite length
        assert!(decode(&[0xa2, 1, 0, 0, 0]).is_err()); // descending keys
        assert!(decode(&[0xa2, 1, 0, 1, 0]).is_err()); // duplicate keys
        assert!(decode(&[0x01, 0x01]).is_err()); // trailing bytes
        assert!(decode(&[0x20]).is_err()); // negative integers unsupported
        assert!(decode(&[0xf6]).is_err()); // null unsupported
    }

    #[test]
    fn rejects_oversized_lengths_without_allocating() {
        assert!(decode(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(decode(&[0x5a, 0x7f, 0xff, 0xff, 0xff]).is_err());
    }

    #[test]
    fn caps_items_relative_to_input_size() {
        // An array of 100,000 one-byte integers would need 3.2 MB of nodes.
        let mut bytes = Vec::new();
        head(&mut bytes, 4, 100_000);
        bytes.resize(bytes.len() + 100_000, 0);
        assert_eq!(decode(&bytes).unwrap_err().0, "CBOR document has too many items for its size");
        // Identity-sized items are far inside the budget.
        let ids = Value::Array(vec![Value::Bytes(vec![7; 32]); 10_000]);
        assert_eq!(decode(&encode(&ids)).unwrap(), ids);
    }

    #[test]
    fn reader_walks_typed_documents() {
        let doc = encode(&Value::Map(vec![(0, Value::Uint(5)), (3, Value::Array(vec![Value::Bytes(vec![1, 2])]))]));
        let mut r = Reader::new(&doc);
        let mut prev = None;
        assert_eq!(r.map().unwrap(), 2);
        assert_eq!(r.key(&mut prev).unwrap(), 0);
        assert_eq!(r.uint().unwrap(), 5);
        assert_eq!(r.key(&mut prev).unwrap(), 3);
        assert_eq!(r.array().unwrap(), 1);
        assert_eq!(r.bytes().unwrap(), &[1, 2]);
        r.finish().unwrap();
        let mut r = Reader::new(&[0xa2, 1, 0, 1, 0]);
        let mut prev = None;
        r.map().unwrap();
        r.key(&mut prev).unwrap();
        r.uint().unwrap();
        assert!(r.key(&mut prev).is_err());
    }

    #[test]
    fn rejects_deep_nesting() {
        let mut bytes = vec![0x81; 64];
        bytes.push(0);
        assert!(decode(&bytes).is_err());
    }
}
