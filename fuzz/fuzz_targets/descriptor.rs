#![no_main]
use libfuzzer_sys::fuzz_target;
use websnap_core::Descriptor;

fuzz_target!(|data: &[u8]| {
    if let Ok(d) = Descriptor::from_json(data) {
        let again = Descriptor::from_json(d.to_json().as_bytes()).expect("round trip");
        assert_eq!(again.snapshot, d.snapshot);
    }
});
