#![no_main]
use libfuzzer_sys::fuzz_target;
use websnap_core::codec;
use websnap_core::ObjectId;

// Decoding hostile compressed or delta payloads is bounded by the declared
// length and never panics.
fuzz_target!(|data: &[u8]| {
    if data.len() < 4 {
        return;
    }
    let split = (data[0] as usize * 256 + data[1] as usize) % data.len();
    let raw_len = (data[2] as usize) << 12 | data[3] as usize;
    let (base, payload) = data[4..].split_at(split.min(data.len() - 4));
    if let Ok(out) = codec::delta_decode(base, payload, raw_len, ObjectId::default()) {
        assert_eq!(out.len(), raw_len);
    }
    for c in [codec::Codec::Zstd, codec::Codec::Lz4, codec::Codec::Raw] {
        let _ = codec::decode(c, payload, raw_len, ObjectId::default());
    }
});
