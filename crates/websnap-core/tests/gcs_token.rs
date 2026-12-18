//! Google Cloud Storage with an OAuth access token, against a stand-in for
//! the XML API. Its own test binary: it sets process environment variables.
#![cfg(feature = "http")]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use websnap_core::bucket::{self, Mutability};
use websnap_core::http::HttpOptions;

/// Serves PUT and GET from memory and logs "METHOD path authorization".
fn stand_in() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    std::thread::spawn(move || {
        let mut objects: HashMap<String, Vec<u8>> = HashMap::new();
        for c in listener.incoming() {
            let mut c = c.unwrap();
            let mut r = BufReader::new(c.try_clone().unwrap());
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let (mut auth, mut len) = (String::new(), 0usize);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap() <= 2 {
                    break;
                }
                let lower = h.to_ascii_lowercase();
                if lower.starts_with("authorization:") {
                    auth = h[14..].trim().to_string();
                } else if lower.starts_with("content-length:") {
                    len = h[15..].trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let mut parts = first.split_whitespace();
            let (method, target) = (parts.next().unwrap().to_string(), parts.next().unwrap().to_string());
            let path = target.split('?').next().unwrap().to_string();
            seen.lock().unwrap().push(format!("{method} {target} {auth}"));
            let (status, reply) = match method.as_str() {
                "PUT" => {
                    objects.insert(path, body);
                    (200, Vec::new())
                }
                _ => match objects.get(&path) {
                    Some(b) => (200, b.clone()),
                    None => (404, Vec::new()),
                },
            };
            let _ = write!(c, "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
            let _ = c.write_all(&reply);
        }
    });
    (format!("http://{addr}"), log)
}

#[test]
fn gcs_access_token_is_sent_as_a_bearer_token() {
    let (endpoint, log) = stand_in();
    // SAFETY: this binary's only test; no other thread reads the environment.
    unsafe {
        std::env::remove_var("AWS_ACCESS_KEY_ID");
        std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        std::env::remove_var("AWS_SESSION_TOKEN");
        std::env::set_var("WEBSNAP_GCS_ENDPOINT", &endpoint);
        std::env::set_var("GOOGLE_OAUTH_ACCESS_TOKEN", "ya29.test-token");
    }
    let insecure = HttpOptions { allow_insecure: true, authorization: None };

    // A token is a bearer credential: never sent over plain http by default.
    assert!(bucket::open("gs://bkt/app", &HttpOptions::default()).is_err());

    let b = bucket::open("gs://bkt/app", &insecure).unwrap();
    b.put("refs/main.snap.json", b"{}", "application/json", Mutability::Mutable).unwrap();
    assert_eq!(b.get("refs/main.snap.json", 1 << 20).unwrap().as_deref(), Some(&b"{}"[..]));
    assert!(b.get("objects/missing", 1 << 20).unwrap().is_none());
    {
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 3, "{log:?}");
        assert_eq!(log[0], "PUT /bkt/app/refs/main.snap.json Bearer ya29.test-token");
        assert_eq!(log[1], "GET /bkt/app/refs/main.snap.json Bearer ya29.test-token");
    }

    // HMAC keys take precedence: requests are signed and carry no token.
    unsafe {
        std::env::set_var("AWS_ACCESS_KEY_ID", "GOOG1EXAMPLE");
        std::env::set_var("AWS_SECRET_ACCESS_KEY", "secret");
    }
    let b = bucket::open("gs://bkt/app", &insecure).unwrap();
    assert_eq!(b.get("refs/main.snap.json", 1 << 20).unwrap().as_deref(), Some(&b"{}"[..]));
    {
        let log = log.lock().unwrap();
        let last = log.last().unwrap();
        assert!(last.starts_with("GET /bkt/app/refs/main.snap.json?") && last.contains("X-Amz-Signature="), "{last}");
        assert!(!last.contains("Bearer"), "{last}");
    }

    // s3:// never sends the Google token.
    unsafe {
        std::env::remove_var("AWS_ACCESS_KEY_ID");
        std::env::remove_var("AWS_SECRET_ACCESS_KEY");
        std::env::set_var("AWS_ENDPOINT_URL", &endpoint);
    }
    let s3 = bucket::open("s3://bkt/app", &insecure).unwrap();
    assert_eq!(s3.describe(), "s3://bkt/app");
    // Nor does gs:// follow the AWS endpoint variables, which can name
    // another service: it stays on Google's endpoint, and is told apart.
    unsafe { std::env::remove_var("WEBSNAP_GCS_ENDPOINT") };
    let gs = bucket::open("gs://bkt/app", &HttpOptions::default()).unwrap();
    assert_eq!(gs.describe(), "gs://bkt/app");
    s3.get("refs/main.snap.json", 1 << 20).unwrap();
    let log = log.lock().unwrap();
    assert_eq!(log.last().unwrap(), "GET /bkt/app/refs/main.snap.json ");
}
