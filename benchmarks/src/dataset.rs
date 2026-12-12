//! Deterministic synthetic web artifacts.
//!
//! A release contains minified-looking JavaScript bundles with
//! content-hashed names, source maps, CSS, HTML, JSON, incompressible media
//! and many small files. `mutate` derives the next release the way a
//! one-line source change does in a bundler: a few bytes change inside one
//! bundle, which renames it, and the HTML that references it changes.

use std::fs;
use std::path::Path;

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(len + 8);
        while v.len() < len {
            v.extend_from_slice(&self.next().to_le_bytes());
        }
        v.truncate(len);
        v
    }
}

fn words(rng: &mut Rng) -> Vec<String> {
    (0..4000)
        .map(|_| {
            let n = 2 + rng.below(9) as usize;
            (0..n).map(|_| (b'a' + rng.below(26) as u8) as char).collect()
        })
        .collect()
}

fn code(rng: &mut Rng, w: &[String], len: usize) -> Vec<u8> {
    let mut s = String::with_capacity(len + 128);
    while s.len() < len {
        let pick = |r: &mut Rng| &w[r.below(w.len() as u64) as usize];
        match rng.below(4) {
            0 => s.push_str(&format!(
                "function {}({},{}){{return {}.{}({})}}",
                pick(rng),
                pick(rng),
                pick(rng),
                pick(rng),
                pick(rng),
                rng.below(100000)
            )),
            1 => s.push_str(&format!("const {}=\"{}-{}\";", pick(rng), pick(rng), pick(rng))),
            2 => s.push_str(&format!("{}.{}={}=>{}+{};", pick(rng), pick(rng), pick(rng), pick(rng), rng.below(1000))),
            _ => s.push_str(&format!("if({}){{{}({})}}else{{{}()}}", pick(rng), pick(rng), rng.below(50), pick(rng))),
        }
    }
    s.truncate(len);
    s.into_bytes()
}

fn short_hash(data: &[u8]) -> String {
    // FNV-1a, enough to mimic content-hashed file names.
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data {
        h = (h ^ b as u64).wrapping_mul(0x100000001b3);
    }
    format!("{:08x}", h as u32)
}

/// Generates a release of roughly `size` bytes into `dir`.
pub fn generate(dir: &Path, size: u64, seed: u64) {
    let mut rng = Rng::new(seed);
    let w = words(&mut rng);
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::create_dir_all(dir.join("static")).unwrap();
    let mut written = 0u64;
    let mut scripts = Vec::new();
    // 55% JavaScript bundles and source maps.
    while written < size * 55 / 100 {
        let len = 20_000 + rng.below(3_000_000) as usize;
        let js = code(&mut rng, &w, len);
        let name = format!("chunk-{}.js", short_hash(&js));
        let map = format!(
            "{{\"version\":3,\"file\":\"{name}\",\"mappings\":\"{}\"}}",
            String::from_utf8_lossy(&code(&mut rng, &w, len / 3))
        );
        fs::write(dir.join("assets").join(&name), &js).unwrap();
        fs::write(dir.join("assets").join(format!("{name}.map")), map.as_bytes()).unwrap();
        written += (js.len() + map.len()) as u64;
        scripts.push(name);
    }
    // 35% incompressible media.
    let mut i = 0;
    while written < size * 90 / 100 {
        let len = 5_000 + rng.below(4_000_000) as usize;
        fs::write(dir.join("static").join(format!("img-{i:04}.webp")), rng.bytes(len)).unwrap();
        written += len as u64;
        i += 1;
    }
    // 10% small files.
    let mut i = 0;
    while written < size {
        let sub = dir.join("static").join(format!("d{:02}", i % 64));
        fs::create_dir_all(&sub).unwrap();
        let len = 100 + rng.below(8000) as usize;
        let ext = ["json", "css", "html", "svg", "txt"][i % 5];
        fs::write(sub.join(format!("f{i:05}.{ext}")), code(&mut rng, &w, len)).unwrap();
        written += len as u64;
        i += 1;
    }
    write_index(dir, &scripts);
}

fn write_index(dir: &Path, scripts: &[String]) {
    let mut html = String::from("<!doctype html><html><head><title>bench</title>");
    for s in scripts {
        html.push_str(&format!("<script type=module src=\"/assets/{s}\"></script>"));
    }
    html.push_str("</head><body><div id=app></div></body></html>\n");
    fs::write(dir.join("index.html"), html).unwrap();
}

/// Applies `edits` small source-like edits to the release in `dir`, renaming
/// each modified bundle by its new content hash and updating index.html.
pub fn mutate(dir: &Path, edits: u32, seed: u64) {
    let mut rng = Rng::new(seed ^ 0xABCDEF);
    let assets = dir.join("assets");
    for _ in 0..edits {
        let mut scripts: Vec<String> = fs::read_dir(&assets)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.ends_with(".js"))
            .collect();
        scripts.sort();
        let name = scripts[rng.below(scripts.len() as u64) as usize].clone();
        let mut js = fs::read(assets.join(&name)).unwrap();
        let at = rng.below(js.len() as u64) as usize;
        let insert = format!("console.debug({});", rng.below(1_000_000));
        js.splice(at..at, insert.bytes());
        let new_name = format!("chunk-{}.js", short_hash(&js));
        fs::remove_file(assets.join(&name)).unwrap();
        fs::write(assets.join(&new_name), &js).unwrap();
        let map = fs::read(assets.join(format!("{name}.map"))).unwrap();
        fs::remove_file(assets.join(format!("{name}.map"))).unwrap();
        fs::write(assets.join(format!("{new_name}.map")), map).unwrap();
    }
    let mut scripts: Vec<String> = fs::read_dir(&assets)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".js"))
        .collect();
    scripts.sort();
    write_index(dir, &scripts);
}
