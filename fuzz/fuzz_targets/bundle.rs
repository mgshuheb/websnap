#![no_main]
use libfuzzer_sys::fuzz_target;
use websnap_core::bundle::{BundleReader, RangeSource};
use websnap_core::store::{Access, StoreOptions};
use websnap_core::{Error, Limits, Result, Store};

struct Mem(Vec<u8>);

impl RangeSource for Mem {
    fn size(&self) -> Result<u64> {
        Ok(self.0.len() as u64)
    }
    fn read_at(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let end = offset.checked_add(len).filter(|&e| e <= self.0.len() as u64);
        let end = end.ok_or_else(|| Error::InvalidBundle("read past end".into()))?;
        Ok(self.0[offset as usize..end as usize].to_vec())
    }
}

// Opening and importing an arbitrary bundle must fail cleanly or import only
// verified content.
fuzz_target!(|data: &[u8]| {
    let limits = Limits { max_manifest_bytes: 1 << 20, ..Limits::default() };
    let Ok(reader) = BundleReader::new(Mem(data.to_vec()), &limits) else { return };
    let dir = std::env::temp_dir().join(format!("websnap-fuzz-bundle-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = Store::open_with(&dir, Access::Shared, StoreOptions { durable: false, ..Default::default() }).unwrap();
    if let Ok(r) = reader.import(&store) {
        store.verify_all(false).map(|v| assert!(v.corrupt.is_empty())).unwrap();
        assert!(store.has_snapshot(&r.snapshot));
    }
});
