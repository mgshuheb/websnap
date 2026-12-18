//! Node.js bindings over `websnap-ops`. Every operation runs on the libuv
//! thread pool and resolves to a plain object with camelCase keys; errors carry a stable `code`
//! (`WEBSNAP_INTEGRITY`, `WEBSNAP_NOT_FOUND`, ...) added by the JavaScript
//! wrapper from the `[websnap:<kind>]` message prefix.

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::Value;
use websnap_core::control::{Control, Progress};
use websnap_ops::Options;

type Job = Box<dyn FnOnce() -> websnap_core::Result<Value> + Send>;

pub struct Work(Option<Job>);

impl Task for Work {
    type Output = Value;
    type JsValue = Json;

    fn compute(&mut self) -> napi::Result<Value> {
        let job = self.0.take().ok_or_else(|| napi::Error::from_reason("task already ran"))?;
        job().map(camel).map_err(|e| napi::Error::from_reason(format!("[websnap:{}] {e}", e.kind().as_str())))
    }

    fn resolve(&mut self, _env: Env, output: Value) -> napi::Result<Json> {
        Ok(Json(output))
    }
}

/// A JSON result handed to JavaScript as a plain object.
pub struct Json(Value);

impl TypeName for Json {
    fn type_name() -> &'static str {
        "Object"
    }
    fn value_type() -> ValueType {
        ValueType::Object
    }
}

impl ToNapiValue for Json {
    unsafe fn to_napi_value(env: napi::sys::napi_env, val: Self) -> napi::Result<napi::sys::napi_value> {
        // SAFETY: forwards the environment napi gave us unchanged.
        unsafe { Value::to_napi_value(env, val.0) }
    }
}

fn spawn(f: impl FnOnce() -> websnap_core::Result<Value> + Send + 'static) -> AsyncTask<Work> {
    AsyncTask::new(Work(Some(Box::new(f))))
}

/// Keys whose values are maps of the user's own names, left as given.
const USER_MAPS: &[&str] = &["runtime"];

/// Converts snake_case keys to camelCase, recursively, except inside maps
/// of the user's own names ([`USER_MAPS`]).
fn camel(v: Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.into_iter()
                .map(|(k, v)| {
                    let mut out = String::with_capacity(k.len());
                    let mut up = false;
                    for c in k.chars() {
                        if c == '_' {
                            up = true;
                        } else if up {
                            out.extend(c.to_uppercase());
                            up = false;
                        } else {
                            out.push(c);
                        }
                    }
                    let v = if USER_MAPS.contains(&k.as_str()) { v } else { camel(v) };
                    (out, v)
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.into_iter().map(camel).collect()),
        v => v,
    }
}

/// A progress report delivered to JavaScript.
#[napi(object)]
pub struct ProgressEvent {
    /// `pack`, `restore`, `send`, `receive` or `import`.
    pub phase: String,
    /// Logical bytes processed in this phase.
    pub done: f64,
    /// Logical bytes this phase will process.
    pub total: f64,
}

type ProgressFn = ThreadsafeFunction<ProgressEvent, (), ProgressEvent, Status, false>;

/// Cancels the operations it is passed to. Created by the JavaScript wrapper
/// from an `AbortSignal`.
#[napi]
pub struct CancelToken {
    control: Control,
}

#[napi]
impl CancelToken {
    #[napi(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> CancelToken {
        CancelToken { control: Control::new() }
    }

    #[napi]
    pub fn cancel(&self) {
        self.control.cancel();
    }
}

/// Builds the control for one call: cancellation from `token` and progress,
/// throttled to one report per 100 ms plus phase boundaries and completion.
fn control(progress: Option<ProgressFn>, token: Option<&CancelToken>) -> Control {
    let c = token.map(|t| t.control.clone()).unwrap_or_default();
    if let Some(f) = progress {
        c.set_throttled_progress(std::time::Duration::from_millis(100), move |p: Progress| {
            let phase = serde_json::to_value(p.phase).ok().and_then(|v| v.as_str().map(str::to_owned));
            let ev = ProgressEvent { phase: phase.unwrap_or_default(), done: p.done as f64, total: p.total as f64 };
            f.call(ev, ThreadsafeFunctionCallMode::NonBlocking);
        });
    }
    c
}

/// Converts the top-level camelCase option names JavaScript uses to the
/// snake_case names `websnap-ops` reads. Nested values, such as `runtime`
/// maps, are left alone.
fn options(v: Option<Value>, control: Control) -> websnap_core::Result<Options> {
    let v = match v {
        Some(Value::Object(m)) => Some(Value::Object(
            m.into_iter()
                .map(|(k, v)| {
                    let mut out = String::with_capacity(k.len() + 4);
                    for c in k.chars() {
                        if c.is_ascii_uppercase() {
                            out.push('_');
                            out.push(c.to_ascii_lowercase());
                        } else {
                            out.push(c);
                        }
                    }
                    (out, v)
                })
                .collect(),
        )),
        v => v,
    };
    Options::new(v, control)
}

/// Runs `f` on the thread pool with the call's options and control.
fn run(
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
    f: impl FnOnce(&Options) -> websnap_core::Result<Value> + Send + 'static,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || f(&self::options(options, control)?))
}

/// Creates a snapshot of `dir`.
#[napi(ts_return_type = "Promise<PackResult>")]
pub fn pack(
    dir: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::pack(&dir, o))
}

/// Describes a retained snapshot.
#[napi(ts_return_type = "Promise<InspectResult>")]
pub fn inspect(
    snapshot: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::inspect(&snapshot, o))
}

/// Verifies every object of a retained snapshot and applies the trust policy.
#[napi(ts_return_type = "Promise<VerifyResult>")]
pub fn verify(
    snapshot: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::verify(&snapshot, o))
}

/// Reconstructs a snapshot into `output`, atomically.
#[napi(ts_return_type = "Promise<RestoreResult>")]
pub fn restore(
    snapshot: String,
    output: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::restore(&snapshot, &output, o))
}

/// Compares two retained snapshots.
#[napi(ts_return_type = "Promise<DiffResult>")]
pub fn diff(
    old: String,
    new: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::diff(&old, &new, o))
}

/// Writes a portable `.snap` bundle, or an incremental `.snap.delta` bundle
/// when `bases` names snapshots the consumer already has.
#[napi(js_name = "exportBundle", ts_return_type = "Promise<ExportResult>")]
pub fn export_bundle(
    snapshot: String,
    output: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::export_bundle(&snapshot, &output, o))
}

/// Imports a `.snap` or `.snap.delta` bundle, verifying every object.
#[napi(js_name = "importBundle", ts_return_type = "Promise<ImportResult>")]
pub fn import_bundle(
    file: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::import_bundle(&file, o))
}

/// Sends a snapshot to a release root (a local directory or
/// `ssh://host/path`) or a bucket, transferring only missing content.
#[napi(ts_return_type = "Promise<TransferResult>")]
pub fn push(
    snapshot: String,
    destination: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::push(&snapshot, &destination, o))
}

/// Publishes a snapshot to Netlify, Vercel or Cloudflare Pages, uploading
/// only the files the platform lacks.
#[napi(ts_return_type = "Promise<DeploymentResult>")]
pub fn deploy(
    snapshot: String,
    destination: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::deploy(&snapshot, &destination, o))
}

/// Fetches a snapshot into the store from a release root (local or
/// `ssh://`), a bucket, a descriptor URL or a published bundle.
#[napi(ts_return_type = "Promise<TransferResult>")]
pub fn pull(
    source: String,
    snapshot: Option<String>,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::pull(&source, snapshot.as_deref(), o))
}

/// Brings a release root to the snapshot a bucket reference or descriptor
/// URL names, fetching only what it lacks.
#[napi(ts_return_type = "Promise<SyncResult>")]
pub fn sync(
    source: String,
    snapshot: Option<String>,
    root: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::sync(&source, snapshot.as_deref(), &root, o))
}

/// Updates every node of a fleet to a snapshot over SSH, through the mesh
/// unless `direct`.
#[napi(ts_return_type = "Promise<DistributeResult>")]
pub fn distribute(
    snapshot: String,
    fleet: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::distribute(&snapshot, &fleet, o))
}

/// Makes a retained snapshot (default: the previously active one) the
/// current release of a local release root.
#[napi(ts_return_type = "Promise<ActivateResult>")]
pub fn rollback(
    root: String,
    snapshot: Option<String>,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::rollback(&root, snapshot.as_deref(), o))
}

/// The active release of a local release root, or null.
#[napi(ts_return_type = "Promise<CurrentRelease | null>")]
pub fn current(root: String, options: Option<Value>) -> AsyncTask<Work> {
    run(options, None, None, move |o| websnap_ops::current(&root, o))
}

/// Names a retained snapshot.
#[napi(ts_return_type = "Promise<{ name: string; snapshot: string }>")]
pub fn tag(
    name: String,
    snapshot: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |o| websnap_ops::tag(&name, &snapshot, o))
}

/// Lists snapshot history and references.
#[napi(ts_return_type = "Promise<HistoryResult>")]
pub fn history(options: Option<Value>, progress: Option<ProgressFn>, cancel: Option<&CancelToken>) -> AsyncTask<Work> {
    run(options, progress, cancel, websnap_ops::history)
}

/// Removes content no retained snapshot references.
#[napi(ts_return_type = "Promise<GcResult>")]
pub fn gc(options: Option<Value>, progress: Option<ProgressFn>, cancel: Option<&CancelToken>) -> AsyncTask<Work> {
    run(options, progress, cancel, websnap_ops::gc)
}

/// Generates an Ed25519 signing key file, readable only by its owner.
#[napi(js_name = "generateKey", ts_return_type = "Promise<KeyResult>")]
pub fn generate_key(
    output: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |_| websnap_ops::generate_key(&output))
}

/// The public key of a signing key file.
#[napi(js_name = "publicKey", ts_return_type = "Promise<KeyResult>")]
pub fn public_key(
    key: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    run(options, progress, cancel, move |_| websnap_ops::public_key(&key))
}

/// The library version.
#[napi]
pub fn version() -> String {
    websnap_ops::version().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_names_are_left_alone() {
        let v = serde_json::json!({
            "reused_bytes": 1,
            "descriptor": {"runtime": {"glibc_min": "2.31", "node": ">=18"}},
            "list": [{"object_count": 2}],
        });
        let c = camel(v);
        assert_eq!(c["reusedBytes"], 1);
        assert_eq!(c["descriptor"]["runtime"]["glibc_min"], "2.31");
        assert_eq!(c["list"][0]["objectCount"], 2);
    }
}
