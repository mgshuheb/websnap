#![no_main]
use libfuzzer_sys::fuzz_target;
use websnap_core::protocol::Conn;
use websnap_core::store::{Access, StoreOptions};
use websnap_core::sync::{self, ReceiveOptions};
use websnap_core::Store;

// A receiving store driven by an arbitrary peer must reject bad frames and
// never retain unverified content.
fuzz_target!(|data: &[u8]| {
    let dir = std::env::temp_dir().join(format!("websnap-fuzz-proto-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open_with(&dir, Access::Shared, StoreOptions { durable: false, ..Default::default() }).unwrap();
    let mut conn = Conn::new(data, std::io::sink());
    let _ = sync::serve(&mut conn, &store, &ReceiveOptions::default());
    let report = store.verify_all(false).unwrap();
    assert!(report.corrupt.is_empty());
});
