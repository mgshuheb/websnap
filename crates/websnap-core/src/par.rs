//! The thread pool for websnap's parallel work.
//!
//! A worker that waits for a parallel join runs other queued work on its
//! own stack, so stack depth grows with the number of operations running at
//! once in a process: many restores or transfers in one embedding
//! application, for example. Rayon's global pool uses the platform's
//! default thread stack (2 MiB); this pool reserves 16 MiB per thread, which
//! costs address space rather than memory, and keeps websnap's work apart
//! from the embedding application's own use of the global pool.

use std::sync::OnceLock;

use rayon::{ThreadPool, ThreadPoolBuilder};

const STACK: usize = 16 << 20;

fn pool() -> Option<&'static ThreadPool> {
    static POOL: OnceLock<Option<ThreadPool>> = OnceLock::new();
    POOL.get_or_init(|| ThreadPoolBuilder::new().thread_name(|i| format!("websnap-{i}")).stack_size(STACK).build().ok())
        .as_ref()
}

/// Runs `f`, and the parallel iterators in it, on websnap's pool (on the
/// global pool if a thread pool cannot be created). Called from a thread of
/// the pool, it runs `f` directly.
pub(crate) fn install<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    match pool() {
        Some(p) => p.install(f),
        None => f(),
    }
}

/// The stack size for websnap's other worker pools.
pub(crate) const WORKER_STACK: usize = STACK;
