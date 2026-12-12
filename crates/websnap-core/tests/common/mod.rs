#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};

use websnap_core::store::{Access, StoreOptions};
use websnap_core::{PackOptions, Store};

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(name: &str) -> TempDir {
        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let p = std::env::temp_dir().join(format!(
            "websnap-test-{name}-{}",
            rnd.iter().map(|b| format!("{b:02x}")).collect::<String>()
        ));
        fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn store_at(p: &Path) -> Store {
    Store::open_with(
        p,
        Access::Shared,
        StoreOptions {
            durable: false,
            ..Default::default()
        },
    )
    .unwrap()
}

pub fn exclusive_store_at(p: &Path) -> Store {
    Store::open_with(
        p,
        Access::Exclusive,
        StoreOptions {
            durable: false,
            wait: false,
            ..Default::default()
        },
    )
    .unwrap()
}

pub fn write(root: &Path, rel: &str, data: &[u8]) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

/// Deterministic pseudo-random bytes.
pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// A small artifact resembling a web build.
pub fn sample_app(root: &Path, version: u32) {
    write(
        root,
        "index.html",
        format!("<!doctype html><title>v{version}</title><script src=assets/app.js></script>").as_bytes(),
    );
    let mut js = String::new();
    for i in 0..40_000 {
        js.push_str(&format!(
            "function f{i}(a){{return a*{i}+{}}}\n",
            if i == 20_000 { version } else { 1 }
        ));
    }
    write(root, "assets/app.js", js.as_bytes());
    write(
        root,
        "assets/vendor.js",
        &"export const vendor=1;\n".repeat(20_000).into_bytes(),
    );
    write(root, "assets/logo.png", &noise(300_000, 42));
    write(root, "assets/empty.txt", b"");
    fs::create_dir_all(root.join("assets/emptydir")).unwrap();
}

pub fn scan_id(dir: &Path) -> websnap_core::ObjectId {
    websnap_core::pack::scan(
        dir,
        &PackOptions {
            default_excludes: false,
            ..Default::default()
        },
    )
    .unwrap()
    .0
    .snapshot_id()
}
