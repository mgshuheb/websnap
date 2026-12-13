//! Userspace link emulator: a TCP proxy that adds one-way latency and paces
//! each direction to a bandwidth, counting the bytes it carries. Used where
//! kernel traffic control is unavailable; it applies identically to every
//! tool measured.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub struct Link {
    pub one_way: Duration,
    /// Bytes per second.
    pub rate: f64,
    /// Whether all connections share the rate (one uplink), rather than
    /// each getting it in full.
    pub shared: bool,
}

/// When each direction of the link is next free.
type Clock = Arc<Mutex<Instant>>;

pub struct Proxy {
    pub port: u16,
    pub bytes: Arc<AtomicU64>,
}

pub fn start(target: String, link: Link) -> Proxy {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bytes = Arc::new(AtomicU64::new(0));
    let counter = bytes.clone();
    let shared: [Clock; 2] = [Arc::new(Mutex::new(Instant::now())), Arc::new(Mutex::new(Instant::now()))];
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let (target, counter, shared) = (target.clone(), counter.clone(), shared.clone());
            // Connect off the accept loop: one slow upstream handshake must not
            // hold up every other client.
            std::thread::spawn(move || {
                let Ok(server) = TcpStream::connect(&target) else { return };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let pairs = [(client.try_clone().unwrap(), server.try_clone().unwrap()), (server, client)];
                for (i, (a, b)) in pairs.into_iter().enumerate() {
                    let c = counter.clone();
                    let clock = if link.shared { shared[i].clone() } else { Arc::new(Mutex::new(Instant::now())) };
                    std::thread::spawn(move || pipe(a, b, link, c, clock));
                }
            });
        }
    });
    Proxy { port, bytes }
}

type Queue = Arc<(Mutex<(VecDeque<(Instant, Vec<u8>)>, bool)>, Condvar)>;

fn pipe(mut from: TcpStream, mut to: TcpStream, link: Link, counter: Arc<AtomicU64>, clock: Clock) {
    let queue: Queue = Arc::default();
    let q2 = queue.clone();
    let writer = std::thread::spawn(move || {
        loop {
            let (due, data) = {
                let (lock, cv) = &*q2;
                let mut g = lock.lock().unwrap();
                loop {
                    if let Some(item) = g.0.pop_front() {
                        break item;
                    }
                    if g.1 {
                        let _ = to.shutdown(Shutdown::Write);
                        return;
                    }
                    g = cv.wait(g).unwrap();
                }
            };
            let now = Instant::now();
            if due > now {
                std::thread::sleep(due - now);
            }
            if to.write_all(&data).is_err() {
                return;
            }
        }
    });
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        counter.fetch_add(n as u64, Ordering::Relaxed);
        let free_at = {
            let mut f = clock.lock().unwrap();
            *f = (*f).max(Instant::now()) + Duration::from_secs_f64(n as f64 / link.rate);
            *f
        };
        let due = free_at + link.one_way;
        let (lock, cv) = &*queue;
        lock.lock().unwrap().0.push_back((due, buf[..n].to_vec()));
        cv.notify_one();
        // Backpressure: do not read far ahead of what the link can carry.
        let ahead = free_at.saturating_duration_since(Instant::now());
        if ahead > Duration::from_millis(200) {
            std::thread::sleep(ahead - Duration::from_millis(100));
        }
    }
    let (lock, cv) = &*queue;
    lock.lock().unwrap().1 = true;
    cv.notify_one();
    let _ = writer.join();
}
