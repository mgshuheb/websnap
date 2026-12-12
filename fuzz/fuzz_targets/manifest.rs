#![no_main]
use libfuzzer_sys::fuzz_target;
use websnap_core::{Limits, Manifest};

// A decoded manifest has passed validation (paths, ordering, sizes) and is
// canonical: it re-encodes to the input and keeps its identity.
fuzz_target!(|data: &[u8]| {
    if let Ok(m) = Manifest::decode(data, &Limits::default()) {
        assert_eq!(m.encode(), data);
        m.validate(&Limits::default()).expect("decoded manifests are valid");
    }
});
