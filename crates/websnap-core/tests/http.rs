#![cfg(feature = "http")]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use common::*;
use websnap_core::bundle::{self, BundleReader};
use websnap_core::http::{HttpOptions, HttpSource};
use websnap_core::{PackOptions, create_snapshot};

/// Minimal static file server that honours single-range requests and counts
/// requests and body bytes.
fn serve(file: PathBuf, stats: Arc<(AtomicU64, AtomicU64)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let data = std::fs::read(&file).unwrap();
            let stats = stats.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut range = None;
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    loop {
                        let mut h = String::new();
                        reader.read_line(&mut h).unwrap();
                        if h == "\r\n" || h.is_empty() {
                            break;
                        }
                        if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                            let (a, b) = v.trim().split_once('-').unwrap();
                            range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                        }
                    }
                    stats.0.fetch_add(1, Ordering::Relaxed);
                    let (a, b) = range.unwrap_or((0, data.len() - 1));
                    let b = b.min(data.len() - 1);
                    let body = &data[a..=b];
                    stats.1.fetch_add(body.len() as u64, Ordering::Relaxed);
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {a}-{b}/{}\r\n\r\n",
                        body.len(),
                        data.len()
                    );
                    if stream
                        .write_all(head.as_bytes())
                        .and_then(|_| stream.write_all(body))
                        .is_err()
                    {
                        return;
                    }
                }
            });
        }
    });
    format!("http://{addr}/app.snap")
}

#[test]
fn pulls_only_missing_ranges_over_http() {
    let t = TempDir::new("http");
    let src = store_at(&t.join("src"));
    sample_app(&t.join("v1"), 1);
    sample_app(&t.join("v2"), 2);
    let (m1, _) = create_snapshot(&src, &t.join("v1"), &PackOptions::default()).unwrap();
    let (m2, _) = create_snapshot(&src, &t.join("v2"), &PackOptions::default()).unwrap();
    let file = t.join("app.snap");
    let full = bundle::export(&src, &m2.snapshot_id(), &[], &file).unwrap();

    // The destination already has v1 from elsewhere.
    let dst = store_at(&t.join("dst"));
    websnap_core::sync::push_local(&src, &dst, &m1.snapshot_id(), &Default::default(), false).unwrap();

    let stats = Arc::new((AtomicU64::new(0), AtomicU64::new(0)));
    let url = serve(file, stats.clone());
    let opts = HttpOptions {
        allow_insecure: true,
        authorization: None,
    };
    let reader = BundleReader::new(HttpSource::new(&url, &opts).unwrap(), dst.limits()).unwrap();
    let report = reader.import(&dst).unwrap();
    let body = stats.1.load(Ordering::Relaxed);
    assert!(body * 10 < full.bytes, "fetched {body} of {}", full.bytes);
    assert!(report.objects <= 3);
    let out = t.join("out");
    let m = dst
        .get_manifest(&dst.get_descriptor(&m2.snapshot_id()).unwrap().manifest)
        .unwrap();
    websnap_core::restore(&dst, &m, &out, &Default::default()).unwrap();
    assert_eq!(scan_id(&out), m2.snapshot_id());

    // A second pull fetches no object payload.
    let before = stats.1.load(Ordering::Relaxed);
    let reader = BundleReader::new(HttpSource::new(&url, &opts).unwrap(), dst.limits()).unwrap();
    assert_eq!(reader.import(&dst).unwrap().objects, 0);
    let index_only = stats.1.load(Ordering::Relaxed) - before;
    assert!(index_only < 64 * 1024, "{index_only}");
}
