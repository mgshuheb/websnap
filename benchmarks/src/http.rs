//! A minimal static file server with byte ranges (single and multipart),
//! for range-fetching clients such as zsync. It counts the bytes it sends.
//! Local benchmarking only: a thread per connection, GET and HEAD only.

use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub struct Server {
    pub port: u16,
    pub sent: Arc<AtomicU64>,
}

pub fn start(root: PathBuf) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().unwrap().port();
    let sent = Arc::new(AtomicU64::new(0));
    let counter = sent.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (root, counter) = (root.clone(), counter.clone());
            std::thread::spawn(move || serve(stream, &root, &counter));
        }
    });
    Server { port, sent }
}

fn ranges(spec: &str, len: u64) -> Option<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    for r in spec.strip_prefix("bytes=")?.split(',') {
        let (a, b) = r.trim().split_once('-')?;
        let (start, end) = match (a.parse::<u64>().ok(), b.parse::<u64>().ok()) {
            (Some(s), Some(e)) => (s, e.min(len.checked_sub(1)?)),
            (Some(s), None) => (s, len.checked_sub(1)?),
            (None, Some(n)) => (len.saturating_sub(n), len.checked_sub(1)?),
            _ => return None,
        };
        if start > end {
            return None;
        }
        out.push((start, end));
    }
    Some(out)
}

fn serve(stream: TcpStream, root: &std::path::Path, sent: &AtomicU64) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut w = std::io::BufWriter::new(stream);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let mut parts = line.split_whitespace();
        let (method, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("/").to_string());
        let mut range = None;
        // HTTP/1.0 clients read to the end of the connection.
        let mut close = parts.next() != Some("HTTP/1.1");
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h)? == 0 || h.trim().is_empty() {
                break;
            }
            let (k, v) = h.split_once(':').unwrap_or(("", ""));
            match k.trim().to_ascii_lowercase().as_str() {
                "range" => range = Some(v.trim().to_string()),
                "connection" if v.trim().eq_ignore_ascii_case("close") => close = true,
                _ => {}
            }
        }
        let rel = path.trim_start_matches('/').split('?').next().unwrap_or("");
        let file = (!rel.contains("..")).then(|| root.join(rel)).and_then(|p| std::fs::File::open(p).ok());
        let Some(mut file) = file.filter(|_| method == "GET" || method == "HEAD") else {
            write!(w, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")?;
            w.flush()?;
            continue;
        };
        let len = file.metadata()?.len();
        let body = method == "GET";
        let mut copy = |w: &mut dyn Write, start: u64, end: u64| -> std::io::Result<()> {
            file.seek(SeekFrom::Start(start))?;
            let n = std::io::copy(&mut (&mut file).take(end - start + 1), w)?;
            sent.fetch_add(n, Ordering::Relaxed);
            Ok(())
        };
        match range.as_deref().and_then(|r| ranges(r, len)) {
            Some(rs) if rs.len() == 1 => {
                let (s, e) = rs[0];
                write!(
                    w,
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {s}-{e}/{len}\r\nContent-Length: {}\r\n\r\n",
                    e - s + 1
                )?;
                if body {
                    copy(&mut w, s, e)?;
                }
            }
            Some(rs) => {
                let boundary = "websnapbenchboundary";
                let heads: Vec<String> = rs
                    .iter()
                    .map(|(s, e)| {
                        format!(
                            "\r\n--{boundary}\r\nContent-Type: application/octet-stream\r\nContent-Range: bytes {s}-{e}/{len}\r\n\r\n"
                        )
                    })
                    .collect();
                let tail = format!("\r\n--{boundary}--\r\n");
                let total: u64 = heads.iter().map(|h| h.len() as u64).sum::<u64>()
                    + rs.iter().map(|(s, e)| e - s + 1).sum::<u64>()
                    + tail.len() as u64;
                write!(
                    w,
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: multipart/byteranges; boundary={boundary}\r\nContent-Length: {total}\r\n\r\n"
                )?;
                if body {
                    for (h, (s, e)) in heads.iter().zip(&rs) {
                        w.write_all(h.as_bytes())?;
                        copy(&mut w, *s, *e)?;
                    }
                    w.write_all(tail.as_bytes())?;
                }
            }
            None => {
                write!(w, "HTTP/1.1 200 OK\r\nAccept-Ranges: bytes\r\nContent-Length: {len}\r\n\r\n")?;
                if body {
                    copy(&mut w, 0, len.saturating_sub(1))?;
                }
            }
        }
        w.flush()?;
        if close {
            return Ok(());
        }
    }
}
