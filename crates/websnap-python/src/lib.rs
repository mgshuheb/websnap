//! The native part of the `websnap` Python package. Operations run on a
//! worker thread while the calling thread waits without holding the GIL, so
//! other Python threads keep running and Ctrl-C cancels the operation
//! cleanly. Options arrive and results leave as JSON text; the Python
//! wrapper (python/websnap) gives them their types.

use std::sync::mpsc;
use std::time::Duration;

use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use serde_json::{Value, json};
use websnap_core::Error;
use websnap_core::control::{Control, Progress};
use websnap_ops::Options;

/// Cancels the operations it is passed to, from any thread.
#[pyclass(module = "websnap._native", frozen)]
struct CancelToken {
    control: Control,
}

#[pymethods]
impl CancelToken {
    #[new]
    fn new() -> Self {
        CancelToken { control: Control::new() }
    }

    /// Requests cancellation. Operations stop at their next checkpoint and
    /// raise `websnap.CancelledError`.
    fn cancel(&self) {
        self.control.cancel();
    }

    #[getter]
    fn cancelled(&self) -> bool {
        self.control.is_cancelled()
    }
}

type Job = Box<dyn FnOnce(&Options) -> websnap_core::Result<Value> + Send>;

/// Builds the job for `op` from its positional arguments.
fn job(op: &str, args: Vec<Option<String>>) -> PyResult<Job> {
    let mut args = args.into_iter();
    let mut req = |what: &str| -> PyResult<String> {
        args.next().flatten().ok_or_else(|| PyTypeError::new_err(format!("{op}() needs `{what}`")))
    };
    Ok(match op {
        "pack" => {
            let dir = req("dir")?;
            Box::new(move |o| websnap_ops::pack(&dir, o))
        }
        "inspect" => {
            let s = req("snapshot")?;
            Box::new(move |o| websnap_ops::inspect(&s, o))
        }
        "verify" => {
            let s = req("snapshot")?;
            Box::new(move |o| websnap_ops::verify(&s, o))
        }
        "restore" => {
            let (s, out) = (req("snapshot")?, req("output")?);
            Box::new(move |o| websnap_ops::restore(&s, &out, o))
        }
        "diff" => {
            let (a, b) = (req("old")?, req("new")?);
            Box::new(move |o| websnap_ops::diff(&a, &b, o))
        }
        "export_bundle" => {
            let (s, out) = (req("snapshot")?, req("output")?);
            Box::new(move |o| websnap_ops::export_bundle(&s, &out, o))
        }
        "import_bundle" => {
            let f = req("file")?;
            Box::new(move |o| websnap_ops::import_bundle(&f, o))
        }
        "push" => {
            let (s, d) = (req("snapshot")?, req("destination")?);
            Box::new(move |o| websnap_ops::push(&s, &d, o))
        }
        "deploy" => {
            let (s, d) = (req("snapshot")?, req("destination")?);
            Box::new(move |o| websnap_ops::deploy(&s, &d, o))
        }
        "pull" => {
            let src = req("source")?;
            let s = args.next().flatten();
            Box::new(move |o| websnap_ops::pull(&src, s.as_deref(), o))
        }
        "sync" => {
            let src = req("source")?;
            let s = args.next().flatten();
            let root = args.next().flatten().ok_or_else(|| PyTypeError::new_err("sync() needs `root`"))?;
            Box::new(move |o| websnap_ops::sync(&src, s.as_deref(), &root, o))
        }
        "distribute" => {
            let (s, f) = (req("snapshot")?, req("fleet")?);
            Box::new(move |o| websnap_ops::distribute(&s, &f, o))
        }
        "current" => {
            let root = req("root")?;
            Box::new(move |o| websnap_ops::current(&root, o))
        }
        "rollback" => {
            let root = req("root")?;
            let s = args.next().flatten();
            Box::new(move |o| websnap_ops::rollback(&root, s.as_deref(), o))
        }
        "tag" => {
            let (n, s) = (req("name")?, req("snapshot")?);
            Box::new(move |o| websnap_ops::tag(&n, &s, o))
        }
        "history" => Box::new(websnap_ops::history),
        "gc" => Box::new(websnap_ops::gc),
        "generate_key" => {
            let out = req("output")?;
            Box::new(move |_| websnap_ops::generate_key(&out))
        }
        "public_key" => {
            let k = req("key")?;
            Box::new(move |_| websnap_ops::public_key(&k))
        }
        _ => return Err(PyTypeError::new_err(format!("unknown operation `{op}`"))),
    })
}

fn envelope(r: websnap_core::Result<Value>) -> String {
    match r {
        Ok(v) => json!({ "ok": v }),
        Err(e) => {
            json!({"error": {"kind": e.kind().as_str(), "message": e.to_string(), "transient": e.is_transient()}})
        }
    }
    .to_string()
}

/// Runs `op` and returns `{"ok": result}` or `{"error": {...}}` as JSON.
/// `progress(phase, done, total)` is called at most every 100 ms.
#[pyfunction]
#[pyo3(signature = (op, args, options=None, progress=None, cancel=None))]
fn call(
    py: Python<'_>,
    op: &str,
    args: Vec<Option<String>>,
    options: Option<&str>,
    progress: Option<Py<PyAny>>,
    cancel: Option<PyRef<'_, CancelToken>>,
) -> PyResult<String> {
    let job = job(op, args)?;
    let control = cancel.map(|t| t.control.clone()).unwrap_or_default();
    if let Some(f) = progress {
        control.set_throttled_progress(Duration::from_millis(100), move |p: Progress| {
            let phase = serde_json::to_value(p.phase).ok().and_then(|v| v.as_str().map(str::to_owned));
            Python::attach(|py| {
                if let Err(e) = f.call1(py, (phase.unwrap_or_default(), p.done, p.total)) {
                    e.write_unraisable(py, None);
                }
            });
        });
    }
    let opts = match options.map(serde_json::from_str::<Value>).transpose() {
        Ok(v) => Options::new(v, control.clone()),
        Err(e) => Err(Error::InvalidArgument(format!("options are not valid JSON: {e}"))),
    };
    let opts = match opts {
        Ok(o) => o,
        Err(e) => return Ok(envelope(Err(e))),
    };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name(format!("websnap-{op}"))
        .spawn(move || {
            let _ = tx.send(job(&opts));
        })
        .map_err(|e| PyRuntimeError::new_err(format!("cannot start a worker thread: {e}")))?;
    // Only this thread receives; the mutex makes the receiver shareable with
    // the closures that run without the GIL.
    let rx = std::sync::Mutex::new(rx);
    let recv = |timeout: Option<Duration>| {
        let rx = rx.lock().unwrap_or_else(|p| p.into_inner());
        match timeout {
            Some(t) => rx.recv_timeout(t),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        }
    };
    loop {
        match py.detach(|| recv(Some(Duration::from_millis(100)))) {
            Ok(r) => return Ok(envelope(r)),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Err(interrupt) = py.check_signals() {
                    // Stop the operation, let it clean up, then re-raise.
                    control.cancel();
                    let _ = py.detach(|| recv(None));
                    return Err(interrupt);
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(PyRuntimeError::new_err(format!("websnap {op} stopped unexpectedly")));
            }
        }
    }
}

/// The library version.
#[pyfunction]
fn version() -> &'static str {
    websnap_ops::version()
}

#[pymodule]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<CancelToken>()?;
    m.add_function(wrap_pyfunction!(call, m)?)?;
    m.add_function(wrap_pyfunction!(version, m)?)?;
    Ok(())
}
