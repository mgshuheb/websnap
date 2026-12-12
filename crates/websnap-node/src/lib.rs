//! Node.js bindings. Every operation runs on the libuv thread pool and
//! resolves to a plain object; errors carry a stable `code`
//! (`WEBSNAP_INTEGRITY`, `WEBSNAP_NOT_FOUND`, ...) added by the JavaScript
//! wrapper from the `[websnap:<kind>]` message prefix.

use std::path::{Path, PathBuf};

use napi::bindgen_prelude::*;
use napi::threadsafe_function::{ThreadsafeFunction, ThreadsafeFunctionCallMode};
use napi_derive::napi;
use serde_json::{Map, Value, json};
use websnap_core::control::{Control, Progress};
use websnap_core::deploy::ReleaseRoot;
use websnap_core::sign::{SecretKey, TrustPolicy};
use websnap_core::store::{Access, GcOptions, StoreOptions};
use websnap_core::sync::ReceiveOptions;
use websnap_core::{Error, PackOptions, RestoreOptions, Store, bundle, diff, remote};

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

/// Converts snake_case keys to camelCase, recursively.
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
                    (out, camel(v))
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

/// Options shared by every call.
struct Opts(Map<String, Value>, Control);

impl Opts {
    fn new(v: Option<Value>, control: Control) -> websnap_core::Result<Opts> {
        match v {
            None | Some(Value::Null) => Ok(Opts(Map::new(), control)),
            Some(Value::Object(m)) => Ok(Opts(m, control)),
            Some(_) => Err(Error::InvalidArgument("options must be an object".into())),
        }
    }
    fn str(&self, k: &str) -> websnap_core::Result<Option<String>> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(Error::InvalidArgument(format!("option `{k}` must be a string"))),
        }
    }
    fn bool(&self, k: &str, default: bool) -> websnap_core::Result<bool> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(Error::InvalidArgument(format!("option `{k}` must be a boolean"))),
        }
    }
    fn u64(&self, k: &str) -> websnap_core::Result<Option<u64>> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| Error::InvalidArgument(format!("option `{k}` must be a non-negative integer"))),
        }
    }
    fn strs(&self, k: &str) -> websnap_core::Result<Vec<String>> {
        match self.0.get(k) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::String(s)) => Ok(vec![s.clone()]),
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| Error::InvalidArgument(format!("option `{k}` must contain strings")))
                })
                .collect(),
            Some(_) => Err(Error::InvalidArgument(format!("option `{k}` must be a string array"))),
        }
    }
    fn store_options(&self) -> websnap_core::Result<StoreOptions> {
        Ok(StoreOptions { durable: self.bool("fsync", true)?, control: self.1.clone(), ..Default::default() })
    }
    fn store(&self, access: Access) -> websnap_core::Result<Store> {
        let dir = self.str("store")?.map(PathBuf::from).unwrap_or_else(remote::default_store_dir);
        Store::open_with(dir, access, self.store_options()?)
    }
    fn trust(&self) -> websnap_core::Result<TrustPolicy> {
        TrustPolicy::from_specs(&self.strs("trustedKeys")?, self.bool("requireSignature", false)?)
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

/// Creates a snapshot of `dir`.
#[napi(ts_return_type = "Promise<PackResult>")]
pub fn pack(
    dir: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let opts = PackOptions {
            exclude: o.strs("exclude")?,
            include: o.strs("include")?,
            default_excludes: o.bool("defaultExcludes", true)?,
            ..Default::default()
        };
        let (manifest, report) = websnap_core::create_snapshot(&store, Path::new(&dir), &opts)?;
        let snapshot = manifest.snapshot_id();
        if let Some(rt) = o.0.get("runtime").filter(|v| !v.is_null()) {
            let runtime: std::collections::BTreeMap<String, String> = serde_json::from_value(rt.clone())
                .map_err(|_| Error::InvalidArgument("option `runtime` must map names to strings".into()))?;
            let mut d = store.get_descriptor(&snapshot)?;
            d.runtime = runtime;
            store.put_descriptor(&d)?;
        }
        if let Some(key) = o.str("signingKey")? {
            let key = SecretKey::load(Path::new(&key))?;
            let mut d = store.get_descriptor(&snapshot)?;
            let sig = key.sign(&snapshot);
            if !d.signatures.contains(&sig) {
                d.signatures.push(sig);
            }
            store.put_descriptor(&d)?;
        }
        if let Some(name) = o.str("name")? {
            store.set_ref(&name, &snapshot)?;
        }
        if let Some(path) = o.str("output")? {
            bundle::export(&store, &snapshot, &[], Path::new(&path))?;
        }
        if let Some(path) = o.str("descriptor")? {
            let d = store.get_descriptor(&snapshot)?;
            std::fs::write(&path, d.to_json()).map_err(|e| Error::Io { op: "write", path: path.into(), source: e })?;
        }
        Ok(to_value(&report))
    })
}

/// Describes a retained snapshot.
#[napi(ts_return_type = "Promise<InspectResult>")]
pub fn inspect(
    snapshot: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let id = store.resolve(&snapshot)?;
        let d = store.get_descriptor(&id)?;
        let m = store.get_manifest(&d.manifest)?;
        Ok(json!({"descriptor": d, "stats": m.stats(), "profile": m.profile.to_string()}))
    })
}

/// Verifies every object of a retained snapshot and applies the trust policy.
#[napi(ts_return_type = "Promise<VerifyResult>")]
pub fn verify(
    snapshot: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let id = store.resolve(&snapshot)?;
        let d = store.get_descriptor(&id)?;
        let m = store.get_manifest(&d.manifest)?;
        let mut checked = 0u64;
        for (blob, _) in m.unique_blobs() {
            store.get_blob(&blob)?;
            checked += 1;
        }
        let auth = o.trust()?.enforce(&d.snapshot, &d.signatures)?;
        Ok(json!({"snapshot": d.snapshot, "objects_checked": checked, "integrity": "passed", "authenticity": auth}))
    })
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
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let id = store.resolve(&snapshot)?;
        let d = store.get_descriptor(&id)?;
        let auth = o.trust()?.enforce(&d.snapshot, &d.signatures)?;
        let m = store.get_manifest(&d.manifest)?;
        let opts = RestoreOptions { replace: o.bool("replace", false)?, reuse: None };
        let r = websnap_core::restore(&store, &m, Path::new(&output), &opts)?;
        store.record_history(&id, "restore")?;
        let mut v = to_value(&r);
        v["snapshot"] = to_value(&id);
        v["authenticity"] = to_value(&auth);
        Ok(v)
    })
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
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let load = |s: &str| -> websnap_core::Result<_> {
            let d = store.get_descriptor(&store.resolve(s)?)?;
            store.get_manifest(&d.manifest)
        };
        Ok(to_value(&diff::compare(&load(&old)?, &load(&new)?)))
    })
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
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let id = store.resolve(&snapshot)?;
        let bases = o.strs("bases")?.iter().map(|b| store.resolve(b)).collect::<websnap_core::Result<Vec<_>>>()?;
        Ok(to_value(&bundle::export(&store, &id, &bases, Path::new(&output))?))
    })
}

/// Imports a `.snap` or `.snap.delta` bundle, verifying every object.
#[napi(js_name = "importBundle", ts_return_type = "Promise<ImportResult>")]
pub fn import_bundle(
    file: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let reader = bundle::BundleReader::open(Path::new(&file), store.limits())?;
        let d = &reader.index.descriptor;
        o.trust()?.enforce(&d.snapshot, &d.signatures)?;
        Ok(to_value(&reader.import(&store)?))
    })
}

/// Sends a snapshot to a release root (a local directory or
/// `ssh://host/path`), transferring only missing content.
#[napi(ts_return_type = "Promise<TransferResult>")]
pub fn push(
    snapshot: String,
    destination: String,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let id = store.resolve(&snapshot)?;
        let mut send = remote::send_options(&store, &snapshot, &id, o.bool("activate", false)?);
        if let Some(name) = o.str("name")? {
            send.name = Some(name);
        }
        let sopts = o.store_options()?;
        let retry = o.bool("retry", true)?;
        let r = if retry {
            remote::with_retries(|_, _, _| {}, || remote::push_to(&store, &id, &destination, &send, &sopts))?
        } else {
            remote::push_to(&store, &id, &destination, &send, &sopts)?
        };
        Ok(to_value(&r))
    })
}

/// Fetches a snapshot from a release root (local or `ssh://`) or a published
/// bundle (`https://.../app.snap`) into the store.
#[napi(ts_return_type = "Promise<TransferResult>")]
pub fn pull(
    source: String,
    snapshot: Option<String>,
    options: Option<Value>,
    progress: Option<ProgressFn>,
    cancel: Option<&CancelToken>,
) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let policy = o.trust()?;
        if source.starts_with("https://") || source.starts_with("http://") {
            let http = websnap_core::http::HttpOptions::from_env(o.bool("allowHttp", false)?);
            let r = remote::with_retries(
                |_, _, _| {},
                || {
                    remote::pull_http(&store, &source, snapshot.as_deref(), &http, |d| {
                        policy.enforce(&d.snapshot, &d.signatures).map(|_| ())
                    })
                },
            )?;
            return Ok(to_value(&r));
        }
        let spec =
            snapshot.ok_or_else(|| Error::InvalidArgument("pulling from a release root needs a snapshot".into()))?;
        let recv = ReceiveOptions {
            trusted_keys: policy.trusted.clone(),
            require_signature: policy.require_signature,
            ..Default::default()
        };
        let sopts = o.store_options()?;
        let r = remote::with_retries(|_, _, _| {}, || remote::pull_from(&store, &source, &spec, &recv, &sopts))?;
        Ok(to_value(&r))
    })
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
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let mut rr = ReleaseRoot::new(&root);
        if let Some(keep) = o.u64("keepReleases")? {
            rr = rr.with_keep_releases(keep as usize);
        }
        let store = rr.open_store(Access::Shared, o.store_options()?)?;
        let id = match snapshot {
            Some(s) => store.resolve(&s)?,
            None => {
                rr.previous(&store)?.ok_or_else(|| Error::SnapshotNotFound("no previously activated release".into()))?
            }
        };
        Ok(to_value(&rr.activate(&store, &id, false)?))
    })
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
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let id = store.resolve(&snapshot)?;
        if !store.has_snapshot(&id) {
            return Err(Error::SnapshotNotFound(snapshot));
        }
        store.set_ref(&name, &id)?;
        Ok(json!({"name": name, "snapshot": id}))
    })
}

/// Lists snapshot history and references.
#[napi(ts_return_type = "Promise<HistoryResult>")]
pub fn history(options: Option<Value>, progress: Option<ProgressFn>, cancel: Option<&CancelToken>) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Shared)?;
        let refs: Vec<Value> = store.list_refs()?.into_iter().map(|(n, i)| json!({"name": n, "snapshot": i})).collect();
        Ok(json!({"history": store.history()?, "refs": refs}))
    })
}

/// Removes content no retained snapshot references.
#[napi(ts_return_type = "Promise<GcResult>")]
pub fn gc(options: Option<Value>, progress: Option<ProgressFn>, cancel: Option<&CancelToken>) -> AsyncTask<Work> {
    let control = control(progress, cancel);
    spawn(move || {
        let o = Opts::new(options, control)?;
        let store = o.store(Access::Exclusive)?;
        let r = store
            .gc(GcOptions { dry_run: o.bool("dryRun", false)?, keep_last: o.u64("keepLast")?.map(|n| n as usize) })?;
        Ok(to_value(&r))
    })
}

/// The library version.
#[napi]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}
