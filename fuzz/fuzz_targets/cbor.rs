#![no_main]
use libfuzzer_sys::fuzz_target;
use websnap_core::cbor;

// Strict decoding accepts only canonical input, so whatever decodes must
// re-encode to the same bytes.
fuzz_target!(|data: &[u8]| {
    if let Ok(v) = cbor::decode(data) {
        assert_eq!(cbor::encode(&v), data);
    }
});
