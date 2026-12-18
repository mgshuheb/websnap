//! HTTP/1.1 framing for mesh connections: just enough for keep-alive
//! requests with bounded heads and bodies, on any stream (TLS in practice).
//!
//! Requests: `GET` or `POST`, a `Content-Length` body for `POST`.
//! Responses: always a `Content-Length` body. Chunked encoding, trailers and
//! pipelining are not used by either side.

use std::io::{BufRead, Read, Write};

/// Longest request or status line and header line.
const LINE: u64 = 8 << 10;
/// Total header bytes.
const HEAD: usize = 32 << 10;

pub(crate) struct Head {
    pub method: String,
    pub path: String,
    pub content_length: u64,
    pub close: bool,
}

/// Reads one line, which must end in `\n` within [`LINE`] bytes.
fn read_line(r: &mut impl BufRead) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    if r.take(LINE).read_line(&mut line)? == 0 {
        return Ok(None);
    }
    if !line.ends_with('\n') {
        return Err(invalid("line too long or cut off"));
    }
    Ok(Some(line))
}

fn invalid(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string())
}

/// Reads header lines up to the blank line: (content length, connection close).
fn headers(r: &mut impl BufRead) -> std::io::Result<(u64, bool)> {
    let (mut len, mut close, mut total) = (None, false, 0usize);
    loop {
        let h = read_line(r)?.ok_or_else(|| invalid("connection closed in header"))?;
        total += h.len();
        if total > HEAD {
            return Err(invalid("header too long"));
        }
        if h == "\r\n" || h == "\n" {
            return Ok((len.unwrap_or(0), close));
        }
        let Some((name, value)) = h.split_once(':') else { return Err(invalid("malformed header")) };
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if len.is_some() {
                return Err(invalid("more than one content-length"));
            }
            if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid("bad content-length"));
            }
            len = Some(value.parse().map_err(|_| invalid("bad content-length"))?);
        } else if name.eq_ignore_ascii_case("connection") {
            close = value.eq_ignore_ascii_case("close");
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(invalid("transfer-encoding is not supported"));
        }
    }
}

/// Reads a request head, or `None` at a clean end of the connection.
pub(crate) fn read_request(r: &mut impl BufRead) -> std::io::Result<Option<Head>> {
    let Some(line) = read_line(r)? else { return Ok(None) };
    let mut parts = line.split_ascii_whitespace();
    let (Some(method), Some(path), Some("HTTP/1.1"), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(invalid("malformed request line"));
    };
    let (content_length, close) = headers(r)?;
    Ok(Some(Head { method: method.to_string(), path: path.to_string(), content_length, close }))
}

/// Reads a body of `len` bytes, refusing bodies over `limit` with
/// [`std::io::ErrorKind::FileTooLarge`].
pub(crate) fn read_body(r: &mut impl Read, len: u64, limit: u64) -> std::io::Result<Vec<u8>> {
    if len > limit {
        return Err(std::io::Error::new(std::io::ErrorKind::FileTooLarge, "body too large"));
    }
    let mut body = vec![0; len as usize];
    r.read_exact(&mut body)?;
    Ok(body)
}

/// Writes a response; returns the size of its head.
pub(crate) fn write_response(w: &mut impl Write, status: u16, body: &[u8], close: bool) -> std::io::Result<usize> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let conn = if close { "close" } else { "keep-alive" };
    // One write for head and small bodies keeps TLS records few.
    let mut out = Vec::with_capacity(128 + body.len().min(64 << 10));
    write!(out, "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: {conn}\r\n\r\n", body.len())?;
    let head = out.len();
    if body.len() <= 64 << 10 {
        out.extend_from_slice(body);
        w.write_all(&out)?;
    } else {
        w.write_all(&out)?;
        w.write_all(body)?;
    }
    w.flush()?;
    Ok(head)
}

pub(crate) fn write_request(
    w: &mut impl Write,
    method: &str,
    host: &str,
    path: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let mut out = Vec::with_capacity(160 + body.len());
    write!(out, "{method} {path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\n\r\n", body.len())?;
    out.extend_from_slice(body);
    w.write_all(&out)?;
    w.flush()
}

/// Reads a response: (status, body, whether the server will close).
/// The slowest average a whole answer may arrive or leave at, on top of a
/// minute's grace, before the peer is treated as stalled.
pub(crate) const MIN_RATE: u64 = 64 << 10;

/// How long an answer of `len` bytes may take.
pub(crate) fn allowance(len: u64) -> std::time::Duration {
    std::time::Duration::from_secs(60 + len / MIN_RATE)
}

/// A reader that fails once `until` has passed, checked before each read,
/// so that a peer sending a byte at a time cannot hold a request forever.
pub(crate) struct Deadline<'a, R> {
    pub inner: &'a mut R,
    pub until: std::time::Instant,
}

impl<R> Deadline<'_, R> {
    fn check(&self) -> std::io::Result<()> {
        if std::time::Instant::now() >= self.until {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the answer took too long"));
        }
        Ok(())
    }
}

impl<R: BufRead> Read for Deadline<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.check()?;
        self.inner.read(buf)
    }
}

impl<R: BufRead> BufRead for Deadline<'_, R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.check()?;
        self.inner.fill_buf()
    }
    fn consume(&mut self, n: usize) {
        self.inner.consume(n)
    }
}

pub(crate) fn read_response(r: &mut impl BufRead, limit: u64) -> std::io::Result<(u16, Vec<u8>, bool)> {
    let line = read_line(r)?.ok_or_else(|| invalid("connection closed before the response"))?;
    let mut parts = line.split_ascii_whitespace();
    let status = match (parts.next(), parts.next()) {
        (Some("HTTP/1.1"), Some(s)) if s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<u16>().map_err(|_| invalid("bad status"))?
        }
        _ => return Err(invalid("malformed status line")),
    };
    let (len, close) = headers(r)?;
    let body = read_body(r, len, limit)?;
    Ok((status, body, close))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_past_its_deadline_is_abandoned() {
        let mut buf = Vec::new();
        write_response(&mut buf, 200, b"abc", false).unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        assert_eq!(read_response(&mut Deadline { inner: &mut r, until }, 10).unwrap().1, b"abc");
        let mut r = std::io::BufReader::new(&buf[..]);
        let until = std::time::Instant::now();
        let err = read_response(&mut Deadline { inner: &mut r, until }, 10).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(allowance(64 << 20), std::time::Duration::from_secs(60 + 1024));
    }

    #[test]
    fn round_trips_and_bounds() {
        let mut buf = Vec::new();
        write_request(&mut buf, "POST", "n1", "/v1/have", b"abc").unwrap();
        let mut r = std::io::BufReader::new(&buf[..]);
        let h = read_request(&mut r).unwrap().unwrap();
        assert_eq!((h.method.as_str(), h.path.as_str(), h.content_length, h.close), ("POST", "/v1/have", 3, false));
        assert_eq!(read_body(&mut r, h.content_length, 10).unwrap(), b"abc");
        assert!(read_request(&mut r).unwrap().is_none());

        let mut buf = Vec::new();
        write_response(&mut buf, 404, b"", true).unwrap();
        let (s, b, close) = read_response(&mut std::io::BufReader::new(&buf[..]), 10).unwrap();
        assert_eq!((s, b.len(), close), (404, 0, true));

        let big = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(40 << 10));
        assert!(read_request(&mut std::io::BufReader::new(big.as_bytes())).is_err());
        let chunked = "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert!(read_request(&mut std::io::BufReader::new(chunked.as_bytes())).is_err());
        assert!(read_body(&mut &b"0123456789"[..], 10, 5).is_err());
        assert!(read_request(&mut std::io::BufReader::new(&b"GET / HTTP/1.0\r\n\r\n"[..])).is_err());
        assert_eq!(read_body(&mut &b"0123456789"[..], 10, 5).unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn loose_requests_are_refused() {
        let long_line = format!("GET /{} HTTP/1.1\r\n\r\n", "a".repeat(9 << 10));
        for bad in [
            long_line.as_str(),
            "GET / HTTP/1.1 extra\r\n\r\n",
            "POST / HTTP/1.1\r\nContent-Length: +5\r\n\r\nabcde",
            "POST / HTTP/1.1\r\nContent-Length: \r\n\r\n",
            "POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 5\r\n\r\nabcde",
            "GET / HTTP/1.1",
        ] {
            assert!(read_request(&mut std::io::BufReader::new(bad.as_bytes())).is_err(), "{bad:?}");
        }
        for bad in ["HTTP/1.1 2000 OK\r\n\r\n", "HTTP/1.1 +20 OK\r\n\r\n"] {
            assert!(read_response(&mut std::io::BufReader::new(bad.as_bytes()), 10).is_err(), "{bad:?}");
        }
    }
}
