//! Physical encodings of blobs. Encodings never affect identities: a blob's
//! identity is always computed over its raw bytes.

use crate::{Error, ObjectId, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    Raw = 0,
    Zstd = 1,
    Lz4 = 2,
}

impl Codec {
    pub fn from_u8(v: u8) -> Option<Codec> {
        match v {
            0 => Some(Codec::Raw),
            1 => Some(Codec::Zstd),
            2 => Some(Codec::Lz4),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Raw => "raw",
            Codec::Zstd => "zstd",
            Codec::Lz4 => "lz4",
        }
    }
}

/// Zstandard level used for stored and transferred blobs. Level 3 is the
/// library default and the measured best time/size trade-off for typical web
/// assets on links up to ~1 Gbit/s (see `benchmarks/README.md`).
pub const ZSTD_LEVEL: i32 = 3;

const SAMPLE: usize = 4096;

/// Shannon entropy of a byte distribution, in bits per byte.
pub fn entropy(data: &[u8]) -> f64 {
    if data.is_empty() {
        return 0.0;
    }
    let mut counts = [0u32; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let n = data.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Cheap compressibility estimate from up to three 4 KiB samples. Returns
/// false for data that is unlikely to shrink by at least ~8%, such as images,
/// archives and other already-compressed content.
pub fn worth_compressing(data: &[u8]) -> bool {
    if data.len() < 128 {
        return false;
    }
    let sample: Vec<u8> = if data.len() <= 3 * SAMPLE {
        data.to_vec()
    } else {
        let mid = data.len() / 2 - SAMPLE / 2;
        [&data[..SAMPLE], &data[mid..mid + SAMPLE], &data[data.len() - SAMPLE..]].concat()
    };
    if entropy(&sample) > 7.5 {
        return false;
    }
    match zstd::bulk::compress(&sample, 1) {
        Ok(c) => (c.len() as f64) < sample.len() as f64 * 0.92,
        Err(_) => false,
    }
}

pub fn encode(codec: Codec, data: &[u8]) -> Vec<u8> {
    match codec {
        Codec::Raw => data.to_vec(),
        Codec::Zstd => zstd::bulk::compress(data, ZSTD_LEVEL).expect("zstd compression of an in-memory buffer"),
        Codec::Lz4 => lz4_flex::block::compress(data),
    }
}

/// Decodes `payload` into exactly `raw_len` bytes. `raw_len` must already be
/// bounded by the caller; decoding never allocates more than that.
pub fn decode(codec: Codec, payload: &[u8], raw_len: usize, id: ObjectId) -> Result<Vec<u8>> {
    let corrupt = |reason: String| Error::CorruptObject { id, reason };
    let out = match codec {
        Codec::Raw => payload.to_vec(),
        Codec::Zstd => zstd::bulk::decompress(payload, raw_len).map_err(|e| corrupt(format!("zstd: {e}")))?,
        Codec::Lz4 => lz4_flex::block::decompress(payload, raw_len).map_err(|e| corrupt(format!("lz4: {e}")))?,
    };
    if out.len() != raw_len {
        return Err(corrupt(format!("decoded {} bytes, expected {raw_len}", out.len())));
    }
    Ok(out)
}

/// Reads the decompressed size declared by a zstd frame.
pub fn zstd_content_size(payload: &[u8]) -> Option<u64> {
    zstd::zstd_safe::get_frame_content_size(payload).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_all_codecs() {
        let data = b"function f(){return 1}\n".repeat(500);
        let id = ObjectId::blob(&data);
        for c in [Codec::Raw, Codec::Zstd, Codec::Lz4] {
            let enc = encode(c, &data);
            assert_eq!(decode(c, &enc, data.len(), id).unwrap(), data);
        }
    }

    #[test]
    fn decode_is_bounded() {
        let data = vec![0u8; 1 << 20];
        let id = ObjectId::blob(&data);
        let enc = encode(Codec::Zstd, &data);
        assert!(decode(Codec::Zstd, &enc, 1024, id).is_err());
        let enc = encode(Codec::Lz4, &data);
        assert!(decode(Codec::Lz4, &enc, 1024, id).is_err());
        assert!(decode(Codec::Zstd, b"garbage", 10, id).is_err());
    }

    #[test]
    fn compressibility_estimate() {
        assert!(worth_compressing(&b"<div class=\"x\">hello</div>\n".repeat(1000)));
        let mut x = 1u64;
        let noise: Vec<u8> = (0..50_000)
            .map(|_| {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                (x >> 56) as u8
            })
            .collect();
        assert!(!worth_compressing(&noise));
        assert!(entropy(&noise) > 7.9);
    }
}
