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
    let joined;
    let sample: &[u8] = if data.len() <= 3 * SAMPLE {
        data
    } else {
        let mid = data.len() / 2 - SAMPLE / 2;
        joined = [&data[..SAMPLE], &data[mid..mid + SAMPLE], &data[data.len() - SAMPLE..]].concat();
        &joined
    };
    if entropy(sample) > 7.5 {
        return false;
    }
    match with_compressor(1, |c| c.compress(sample)) {
        Ok(c) => (c.len() as f64) < sample.len() as f64 * 0.92,
        Err(_) => false,
    }
}

/// The zstd encoding of `data` when storing it compressed is worthwhile.
/// Small inputs are compressed once and judged by the result; larger ones
/// are sampled first.
pub fn compress_if_worthwhile(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 128 {
        return None;
    }
    if data.len() <= 3 * SAMPLE {
        if entropy(data) > 7.5 {
            return None;
        }
        let enc = encode(Codec::Zstd, data);
        return ((enc.len() as f64) < data.len() as f64 * 0.92).then_some(enc);
    }
    if !worth_compressing(data) {
        return None;
    }
    let enc = encode(Codec::Zstd, data);
    (enc.len() < data.len()).then_some(enc)
}

thread_local! {
    static COMPRESSORS: std::cell::RefCell<Vec<(i32, zstd::bulk::Compressor<'static>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static DECOMPRESSOR: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` with this thread's reusable compression context for `level`.
/// Output is identical to `zstd::bulk::compress`; reusing the context avoids
/// reallocating its tables for every blob.
fn with_compressor<T>(level: i32, f: impl FnOnce(&mut zstd::bulk::Compressor<'static>) -> T) -> T {
    COMPRESSORS.with(|cell| {
        let mut all = cell.borrow_mut();
        let i = match all.iter().position(|(l, _)| *l == level) {
            Some(i) => i,
            None => {
                let c = zstd::bulk::Compressor::new(level).expect("zstd context");
                all.push((level, c));
                all.len() - 1
            }
        };
        f(&mut all[i].1)
    })
}

pub fn encode(codec: Codec, data: &[u8]) -> Vec<u8> {
    match codec {
        Codec::Raw => data.to_vec(),
        Codec::Zstd => {
            with_compressor(ZSTD_LEVEL, |c| c.compress(data)).expect("zstd compression of an in-memory buffer")
        }
        Codec::Lz4 => lz4_flex::block::compress(data),
    }
}

/// Decodes `payload` into exactly `raw_len` bytes. `raw_len` must already be
/// bounded by the caller; decoding never allocates more than that.
pub fn decode(codec: Codec, payload: &[u8], raw_len: usize, id: ObjectId) -> Result<Vec<u8>> {
    let corrupt = |reason: String| Error::CorruptObject { id, reason };
    let out = match codec {
        Codec::Raw => payload.to_vec(),
        Codec::Zstd => DECOMPRESSOR
            .with(|cell| {
                let mut d = cell.borrow_mut();
                if d.is_none() {
                    *d = Some(zstd::bulk::Decompressor::new()?);
                }
                d.as_mut().expect("initialized above").decompress(payload, raw_len)
            })
            .map_err(|e| corrupt(format!("zstd: {e}")))?,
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

/// Whether `payload` is exactly one zstd frame that declares `raw_len` as its
/// content size: the only zstd form the store keeps. Readers size their
/// output from the first frame's header, so anything else (several frames, a
/// missing size, trailing bytes) must be re-encoded rather than stored.
pub fn is_canonical_zstd(payload: &[u8], raw_len: u64) -> bool {
    zstd_content_size(payload) == Some(raw_len)
        && zstd::zstd_safe::find_frame_compressed_size(payload).is_ok_and(|n| n == payload.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_single_sized_zstd_frames_are_canonical() {
        let data = b"function f(){return 1}\n".repeat(500);
        let one = encode(Codec::Zstd, &data);
        assert!(is_canonical_zstd(&one, data.len() as u64));
        assert!(!is_canonical_zstd(&one, data.len() as u64 + 1));
        let (a, b) = data.split_at(100);
        let two = [encode(Codec::Zstd, a), encode(Codec::Zstd, b)].concat();
        assert_eq!(decode(Codec::Zstd, &two, data.len(), ObjectId::blob(&data)).unwrap(), data);
        assert!(!is_canonical_zstd(&two, data.len() as u64));
        let mut unsized_ = zstd::bulk::Compressor::new(3).unwrap();
        unsized_.include_contentsize(false).unwrap();
        let no_size = unsized_.compress(&data).unwrap();
        assert!(!is_canonical_zstd(&no_size, data.len() as u64));
    }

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

/// Largest reference (base) accepted for differential encoding. Bounds the
/// decoder's window memory.
pub const MAX_DELTA_BASE: usize = 64 << 20;

fn window_log(total: usize) -> u32 {
    let bits = usize::BITS - total.max(1 << 10).saturating_sub(1).leading_zeros();
    bits.clamp(10, 27)
}

/// Encodes `target` as a zstd frame that references `base` (zstd
/// `--patch-from`). Decoding requires the same base bytes.
pub fn delta_encode(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    use zstd::zstd_safe::{CCtx, CParameter};
    if base.len() > MAX_DELTA_BASE || target.len() > MAX_DELTA_BASE {
        return None;
    }
    let mut cctx = CCtx::create();
    cctx.set_parameter(CParameter::CompressionLevel(ZSTD_LEVEL)).ok()?;
    cctx.set_parameter(CParameter::WindowLog(window_log(base.len() + target.len()))).ok()?;
    cctx.set_parameter(CParameter::EnableLongDistanceMatching(true)).ok()?;
    cctx.ref_prefix(base).ok()?;
    let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(target.len()));
    cctx.compress2(&mut out, target).ok()?;
    Some(out)
}

/// Decodes a frame produced by [`delta_encode`] into exactly `raw_len`
/// bytes. `raw_len` must already be bounded by the caller.
pub fn delta_decode(base: &[u8], payload: &[u8], raw_len: usize, id: ObjectId) -> Result<Vec<u8>> {
    use zstd::zstd_safe::{DCtx, DParameter};
    let corrupt = |reason: String| Error::CorruptObject { id, reason };
    if base.len() > MAX_DELTA_BASE || raw_len > MAX_DELTA_BASE {
        return Err(corrupt("delta base or target exceeds the size limit".into()));
    }
    let mut dctx = DCtx::create();
    dctx.set_parameter(DParameter::WindowLogMax(window_log(base.len() + raw_len)))
        .map_err(|_| corrupt("zstd window".into()))?;
    dctx.ref_prefix(base).map_err(|_| corrupt("zstd prefix".into()))?;
    let mut out = Vec::with_capacity(raw_len);
    dctx.decompress(&mut out, payload)
        .map_err(|c| corrupt(format!("zstd delta: {}", zstd::zstd_safe::get_error_name(c))))?;
    if out.len() != raw_len {
        return Err(corrupt(format!("delta decoded {} bytes, expected {raw_len}", out.len())));
    }
    Ok(out)
}

#[cfg(test)]
mod delta_tests {
    use super::*;

    #[test]
    fn delta_round_trip_is_small_for_similar_inputs() {
        let base: Vec<u8> = (0..2_000_000u32).flat_map(|i| (i.wrapping_mul(2654435761) >> 8).to_le_bytes()).collect();
        let mut target = base.clone();
        target.splice(1_000_000..1_000_000, *b"inserted");
        target[1_500_000] ^= 1;
        let d = delta_encode(&base, &target).unwrap();
        assert!(d.len() < 16 * 1024, "{}", d.len()); // 8 MB target: well under 1%
        let id = ObjectId::blob(&target);
        assert_eq!(delta_decode(&base, &d, target.len(), id).unwrap(), target);
        assert!(delta_decode(&base[1..], &d, target.len(), id).map(|v| v != target).unwrap_or(true));
        assert!(delta_decode(&base, &d, target.len() - 1, id).is_err());
    }
}
