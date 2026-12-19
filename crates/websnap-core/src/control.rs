//! Cancellation and progress reporting for long-running operations.
//!
//! A [`Control`] travels with [`StoreOptions`](crate::store::StoreOptions);
//! operations check it between units of work (files, objects, batches) and
//! report logical bytes processed per phase. Cancellation is cooperative:
//! the operation stops at the next check with [`Error::Cancelled`] and leaves
//! stores and outputs in their previous valid state.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{Error, Result};

/// What an operation is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// Reading, hashing and storing source files.
    Pack,
    /// Writing files of a reconstruction.
    Restore,
    /// Sending objects to a peer.
    Send,
    /// Receiving and verifying objects from a peer.
    Receive,
    /// Importing objects from a bundle.
    Import,
    /// Updating the nodes of a fleet: `done` and `total` count nodes, not
    /// bytes. A node counts once it is updated or has failed its last attempt.
    Distribute,
}

/// A progress report. Byte counts are logical (uncompressed) content bytes,
/// except in [`Phase::Distribute`], which counts nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Progress {
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
}

type Sink = Box<dyn Fn(Progress) + Send + Sync>;

#[derive(Default)]
struct Inner {
    cancelled: AtomicBool,
    sink: std::sync::OnceLock<Sink>,
    phase: std::sync::Mutex<Option<Phase>>,
    done: AtomicU64,
    total: AtomicU64,
}

/// Shared cancellation flag and progress sink. Cloning shares the state.
#[derive(Clone, Default)]
pub struct Control(Arc<Inner>);

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control").field("cancelled", &self.is_cancelled()).finish_non_exhaustive()
    }
}

impl Control {
    pub fn new() -> Control {
        Control::default()
    }

    /// A control that reports progress to `sink`. The sink is called from
    /// worker threads, possibly concurrently, and should return quickly.
    pub fn with_progress(sink: impl Fn(Progress) + Send + Sync + 'static) -> Control {
        let c = Control::default();
        c.set_progress(sink);
        c
    }

    /// Like [`set_progress`](Self::set_progress), but reports at most once
    /// per `interval`, plus every phase start and phase completion.
    pub fn set_throttled_progress(
        &self,
        interval: std::time::Duration,
        sink: impl Fn(Progress) + Send + Sync + 'static,
    ) -> bool {
        let last = std::sync::Mutex::new((std::time::Instant::now(), None::<Phase>));
        self.set_progress(move |p| {
            let mut l = last.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            let boundary = l.1 != Some(p.phase) || p.done == 0 || p.done >= p.total;
            if boundary || now.duration_since(l.0) >= interval {
                *l = (now, Some(p.phase));
                drop(l);
                sink(p);
            }
        })
    }

    /// Installs the progress sink. Only the first sink is kept; returns
    /// whether this one was installed.
    pub fn set_progress(&self, sink: impl Fn(Progress) + Send + Sync + 'static) -> bool {
        self.0.sink.set(Box::new(sink)).is_ok()
    }

    /// Requests cancellation. Safe to call from any thread.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Relaxed)
    }

    /// Fails with [`Error::Cancelled`] once cancellation was requested.
    pub fn check(&self) -> Result<()> {
        if self.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }

    /// Runs one idempotent request, trying it up to three times while it
    /// fails transiently, so that one dropped request does not fail (and
    /// make the caller redo) a whole transfer. Waits a quarter, then half a
    /// second, noticing cancellation.
    pub(crate) fn retry_request<T>(&self, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        let mut attempt = 0;
        loop {
            match f() {
                Err(e) if e.is_transient() && attempt < 2 => {
                    let until = std::time::Instant::now() + std::time::Duration::from_millis(250 << attempt);
                    while std::time::Instant::now() < until {
                        self.check()?;
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    attempt += 1;
                }
                r => return r,
            }
        }
    }

    /// Starts a phase of `total` bytes.
    pub fn begin(&self, phase: Phase, total: u64) {
        *self.0.phase.lock().unwrap_or_else(|p| p.into_inner()) = Some(phase);
        self.0.done.store(0, Ordering::Relaxed);
        self.0.total.store(total, Ordering::Relaxed);
        self.emit(phase, 0, total);
    }

    /// Records `bytes` of progress in the current phase, then checks for
    /// cancellation.
    pub fn advance(&self, bytes: u64) -> Result<()> {
        let done = self.0.done.fetch_add(bytes, Ordering::Relaxed) + bytes;
        if self.0.sink.get().is_some() {
            let phase = *self.0.phase.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(phase) = phase {
                self.emit(phase, done, self.0.total.load(Ordering::Relaxed));
            }
        }
        self.check()
    }

    fn emit(&self, phase: Phase, done: u64, total: u64) {
        if let Some(sink) = self.0.sink.get() {
            sink(Progress { phase, done, total });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn reports_and_cancels() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let c = Control::with_progress(move |p| s.lock().unwrap().push(p));
        c.begin(Phase::Pack, 10);
        c.advance(4).unwrap();
        c.clone().cancel();
        assert!(matches!(c.advance(6), Err(Error::Cancelled)));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.last().unwrap(), &Progress { phase: Phase::Pack, done: 10, total: 10 });
        assert_eq!(seen.len(), 3);
    }
}
