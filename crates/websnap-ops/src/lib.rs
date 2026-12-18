//! WebSnap operations for the language bindings. Every operation takes its
//! positional arguments plus an [`Options`] map with snake_case keys and
//! returns a JSON value with snake_case keys, so the Node.js and Python
//! bindings stay thin and behave the same as the CLI.
//!
//! Options common to every operation:
//! - `store`: content store directory (default: the user cache directory).
//! - `fsync`: durable writes (default true).
//! - `trusted_keys`, `require_signature`: trust policy for operations that
//!   accept content.
//! - `allow_http`: permit `http://` endpoints (local development only).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use websnap_core::control::Control;
use websnap_core::deploy::ReleaseRoot;
use websnap_core::hosting::{self, HostingOptions};
use websnap_core::http::HttpOptions;
use websnap_core::release::ReleaseOptions;
use websnap_core::sign::{SecretKey, TrustPolicy};
use websnap_core::store::{Access, GcOptions, StoreOptions};
use websnap_core::sync::ReceiveOptions;
use websnap_core::{Error, ObjectId, PackOptions, RestoreOptions, Result, Store, bucket, bundle, diff, remote};

/// Options for one call, with the control that carries its cancellation and
/// progress.
pub struct Options {
    map: Map<String, Value>,
    control: Control,
}

/// Every option an operation reads. Anything else is refused, so that a
/// misspelled option (such as one meant to require signatures) is an error
/// rather than silently ignored.
const KNOWN: &[&str] = &[
    "activate",
    "allow_downgrade",
    "allow_http",
    "bases",
    "branch",
    "credentials",
    "default_excludes",
    "descriptor",
    "direct",
    "dry_run",
    "exclude",
    "expires_in",
    "fsync",
    "hooks",
    "include",
    "keep_last",
    "keep_releases",
    "listen",
    "max_age",
    "min_receiver",
    "name",
    "origin",
    "output",
    "parallel",
    "peers",
    "platforms",
    "preview",
    "replace",
    "require_release",
    "require_signature",
    "retry",
    "retry_quarantined",
    "runtime",
    "signing_key",
    "state_dir",
    "store",
    "threshold",
    "trust_root",
    "trusted_keys",
];

impl Options {
    /// `value` must be an object or null, naming only options some
    /// operation reads.
    pub fn new(value: Option<Value>, control: Control) -> Result<Options> {
        let map = match value {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map,
            Some(_) => return Err(Error::InvalidArgument("options must be an object".into())),
        };
        if let Some(k) = map.keys().find(|k| !KNOWN.contains(&k.as_str())) {
            return Err(Error::InvalidArgument(format!("unknown option `{k}`")));
        }
        Ok(Options { map, control })
    }

    fn get(&self, k: &str) -> Option<&Value> {
        self.map.get(k).filter(|v| !v.is_null())
    }
    /// The hooks file named by the `hooks` option, loaded.
    fn hooks(&self) -> Result<Option<std::sync::Arc<websnap_core::hooks::Hooks>>> {
        self.str("hooks")?
            .map(|p| websnap_core::hooks::Hooks::load(std::path::Path::new(&p)).map(std::sync::Arc::new))
            .transpose()
    }

    fn str(&self, k: &str) -> Result<Option<String>> {
        match self.get(k) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(Error::InvalidArgument(format!("option `{k}` must be a string"))),
        }
    }
    fn bool(&self, k: &str, default: bool) -> Result<bool> {
        match self.get(k) {
            None => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(Error::InvalidArgument(format!("option `{k}` must be a boolean"))),
        }
    }
    fn u64(&self, k: &str) -> Result<Option<u64>> {
        match self.get(k) {
            None => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| Error::InvalidArgument(format!("option `{k}` must be a non-negative integer"))),
        }
    }
    fn strs(&self, k: &str) -> Result<Vec<String>> {
        match self.get(k) {
            None => Ok(Vec::new()),
            Some(Value::String(s)) => Ok(vec![s.clone()]),
            Some(Value::Array(a)) => a
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| Error::InvalidArgument(format!("option `{k}` must contain strings")))
                })
                .collect(),
            Some(_) => Err(Error::InvalidArgument(format!("option `{k}` must be a list of strings"))),
        }
    }
    fn store_options(&self) -> Result<StoreOptions> {
        Ok(StoreOptions {
            durable: self.bool("fsync", true)?,
            wait: true,
            control: self.control.clone(),
            ..Default::default()
        })
    }
    fn store(&self, access: Access) -> Result<Store> {
        let dir = self.str("store")?.map(PathBuf::from).unwrap_or_else(remote::default_store_dir);
        Store::open_with(dir, access, self.store_options()?)
    }
    fn trust(&self) -> Result<TrustPolicy> {
        let mut p = TrustPolicy::from_specs(&self.strs("trusted_keys")?, self.bool("require_signature", false)?)?;
        p.require_release = self.bool("require_release", false)?;
        p.allow_downgrade = self.bool("allow_downgrade", false)?;
        p.threshold = self.u64("threshold")?.unwrap_or(1) as usize;
        p.max_age = self.u64("max_age")?;
        p.state_dir = self.str("state_dir")?.map(PathBuf::from);
        if let Some(f) = self.str("trust_root")? {
            if !p.trusted.is_empty() {
                return Err(Error::InvalidArgument("`trust_root` and `trusted_keys` exclude each other".into()));
            }
            p = p.with_root_file(Path::new(&f))?;
        }
        Ok(p)
    }
    /// The release statement for a bucket reference: `signing_key` (one
    /// path or a list, each adding a signature), `expires_in` (seconds),
    /// `platforms`, `min_receiver`.
    fn release(&self) -> Result<Option<ReleaseOptions>> {
        let r = ReleaseOptions {
            keys: self
                .strs("signing_key")?
                .iter()
                .map(|k| SecretKey::load(Path::new(k)).map(Arc::new))
                .collect::<Result<_>>()?,
            expires_in: self.u64("expires_in")?,
            platforms: self.strs("platforms")?,
            min_receiver: self.str("min_receiver")?,
        };
        let given = !r.keys.is_empty() || r.expires_in.is_some() || !r.platforms.is_empty() || r.min_receiver.is_some();
        Ok(given.then_some(r))
    }
    /// `bucket` with the `peers` option's peers in front of it.
    fn with_peers(&self, bucket: Box<dyn bucket::Bucket>) -> Result<Box<dyn bucket::Bucket>> {
        websnap_core::peer::with_peers(bucket, &self.strs("peers")?, self.bool("allow_http", false)?)
    }
    fn http(&self) -> Result<HttpOptions> {
        Ok(HttpOptions::from_env(self.bool("allow_http", false)?))
    }
    fn retry<T>(&self, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        if self.bool("retry", true)? { remote::with_retries(|_, _, _| {}, f) } else { f() }
    }
}

fn to_value<T: serde::Serialize>(v: &T) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

fn io(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.to_path_buf();
    move |source| Error::Io { op, path, source }
}

/// Creates a snapshot of `dir`. Options: `exclude`, `include`,
/// `default_excludes`, `name`, `signing_key`, `runtime`, `output` (write a
/// `.snap` bundle), `descriptor` (write the descriptor JSON).
pub fn pack(dir: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let opts = PackOptions {
        exclude: o.strs("exclude")?,
        include: o.strs("include")?,
        default_excludes: o.bool("default_excludes", true)?,
        ..Default::default()
    };
    let runtime: Option<BTreeMap<String, String>> = o
        .get("runtime")
        .map(|v| serde_json::from_value(v.clone()))
        .transpose()
        .map_err(|_| Error::InvalidArgument("option `runtime` must map names to strings".into()))?;
    let (manifest, report) = websnap_core::create_snapshot(&store, Path::new(dir), &opts)?;
    let snapshot = manifest.snapshot_id();
    if let Some(runtime) = runtime {
        let mut d = store.get_descriptor(&snapshot)?;
        d.runtime = runtime;
        store.put_descriptor(&d)?;
    }
    if let Some(key) = o.str("signing_key")? {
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
        std::fs::write(&path, d.to_json()).map_err(io("write", Path::new(&path)))?;
    }
    Ok(to_value(&report))
}

/// Describes a retained snapshot.
pub fn inspect(snapshot: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let d = store.get_descriptor(&store.resolve(snapshot)?)?;
    let m = store.get_manifest(&d.manifest)?;
    Ok(json!({"descriptor": d, "stats": m.stats(), "profile": m.profile.to_string()}))
}

/// Verifies every object of a retained snapshot and applies the trust policy.
pub fn verify(snapshot: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let d = store.get_descriptor(&store.resolve(snapshot)?)?;
    let m = store.get_manifest(&d.manifest)?;
    let mut checked = 0u64;
    for (blob, _) in m.unique_blobs() {
        store.get_blob(&blob)?;
        checked += 1;
    }
    let auth = o.trust()?.enforce(&d.snapshot, &d.signatures)?;
    Ok(json!({"snapshot": d.snapshot, "objects_checked": checked, "integrity": "passed", "authenticity": auth}))
}

/// Reconstructs a snapshot into `output`, atomically. Options: `replace`.
pub fn restore(snapshot: &str, output: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let id = store.resolve(snapshot)?;
    let d = store.get_descriptor(&id)?;
    let auth = o.trust()?.enforce(&d.snapshot, &d.signatures)?;
    let m = store.get_manifest(&d.manifest)?;
    let opts = RestoreOptions { replace: o.bool("replace", false)?, reuse: None };
    let r = websnap_core::restore(&store, &m, Path::new(output), &opts)?;
    store.record_history(&id, "restore")?;
    let mut v = to_value(&r);
    v["snapshot"] = to_value(&id);
    v["authenticity"] = to_value(&auth);
    Ok(v)
}

/// Compares two retained snapshots.
pub fn diff(old: &str, new: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let load = |s: &str| -> Result<_> {
        let d = store.get_descriptor(&store.resolve(s)?)?;
        store.get_manifest(&d.manifest)
    };
    Ok(to_value(&diff::compare(&load(old)?, &load(new)?)))
}

/// Writes a `.snap` bundle, or a `.snap.delta` bundle when `bases` names
/// snapshots the consumer already has.
pub fn export_bundle(snapshot: &str, output: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let id = store.resolve(snapshot)?;
    let bases = o.strs("bases")?.iter().map(|b| store.resolve(b)).collect::<Result<Vec<_>>>()?;
    Ok(to_value(&bundle::export(&store, &id, &bases, Path::new(output))?))
}

/// Imports a `.snap` or `.snap.delta` bundle, verifying every object.
pub fn import_bundle(file: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let reader = bundle::BundleReader::open(Path::new(file), store.limits())?;
    let d = &reader.index.descriptor;
    o.trust()?.enforce(&d.snapshot, &d.signatures)?;
    Ok(to_value(&reader.import(&store)?))
}

/// Sends a snapshot to a release root (directory or `ssh://host/path`), a
/// bucket (`s3://`, `gs://`, `azure://`, `file://`) or a hosting platform
/// (`netlify://`, `vercel://`, `cloudflare-pages://`), transferring only
/// missing content. Options: `activate` (release roots), `name`, `preview`
/// and `branch` (hosting platforms), `signing_key`, `expires_in`,
/// `platforms` and `min_receiver` (the release statement of a bucket
/// reference), `retry`.
pub fn push(snapshot: &str, destination: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let id = store.resolve(snapshot)?;
    let activate = o.bool("activate", false)?;
    let release = o.release()?;
    if release.is_some() && !bucket::is_bucket(destination) {
        return Err(Error::InvalidArgument(
            "`signing_key`, `expires_in`, `platforms` and `min_receiver` describe a bucket reference's release".into(),
        ));
    }
    if hosting::is_hosting(destination) {
        if activate || o.str("name")?.is_some() {
            return Err(Error::InvalidArgument(
                "hosting platforms activate every production deployment; `activate` and `name` do not apply".into(),
            ));
        }
        drop(store);
        return deploy(snapshot, destination, o);
    }
    if o.bool("preview", false)? || o.str("branch")?.is_some() {
        return Err(Error::InvalidArgument("`preview` and `branch` apply to hosting platforms only".into()));
    }
    let mut send = remote::send_options(&store, snapshot, &id, activate);
    if let Some(name) = o.str("name")? {
        send.name = Some(name);
    }
    if bucket::is_bucket(destination) {
        if activate {
            return Err(Error::InvalidArgument(
                "buckets have no current release to activate; publish a reference with `name` and pull it".into(),
            ));
        }
        if send.name.is_none() && release.is_some() {
            return Err(Error::InvalidArgument("a release statement needs a reference: pass `name`".into()));
        }
        let release = release.unwrap_or_default();
        let target = bucket::open(destination, &o.http()?)?;
        return Ok(to_value(
            &o.retry(|| bucket::publish(&store, target.as_ref(), &id, send.name.as_deref(), &release))?,
        ));
    }
    let sopts = o.store_options()?;
    Ok(to_value(&o.retry(|| remote::push_to(&store, &id, destination, &send, &sopts))?))
}

/// Publishes a snapshot to a hosting platform (`netlify://SITE`,
/// `vercel://[TEAM/]PROJECT`, `cloudflare-pages://ACCOUNT/PROJECT`),
/// uploading only the files it lacks. Options: `preview`, `branch`, `retry`.
/// The API token comes from the platform's environment variable.
pub fn deploy(snapshot: &str, destination: &str, o: &Options) -> Result<Value> {
    if !hosting::is_hosting(destination) {
        return Err(Error::InvalidArgument(format!(
            "{destination}: expected netlify://, vercel:// or cloudflare-pages://"
        )));
    }
    let store = o.store(Access::Shared)?;
    let id = store.resolve(snapshot)?;
    let opts = HostingOptions {
        http: o.http()?,
        preview: o.bool("preview", false)?,
        branch: o.str("branch")?,
        ..Default::default()
    };
    Ok(to_value(&o.retry(|| hosting::deploy(&store, &id, destination, &opts))?))
}

/// Where a bucket-backed snapshot comes from: the bucket, the descriptor's
/// key, an identity the snapshot must match, and the reference to record.
type BucketSource = (Box<dyn bucket::Bucket>, String, Option<String>, Option<String>);

fn bucket_source(source: &str, snapshot: Option<&str>, o: &Options, what: &str) -> Result<Option<BucketSource>> {
    if bucket::is_bucket(source) {
        let spec = snapshot.ok_or_else(|| {
            Error::InvalidArgument(format!("{what} from a bucket needs a reference name or snapshot identity"))
        })?;
        let key = bucket::descriptor_key(spec)?;
        let name = key.starts_with("refs/").then(|| spec.to_string());
        Ok(Some((o.with_peers(bucket::open(source, &o.http()?)?)?, key, None, name)))
    } else if bucket::is_descriptor_url(source) {
        let (b, key) = bucket::open_descriptor_url(source, &o.http()?)?;
        let name = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json")).map(String::from);
        Ok(Some((o.with_peers(b)?, key, snapshot.map(String::from), name)))
    } else if !o.strs("peers")?.is_empty() {
        Err(Error::InvalidArgument("`peers` applies to buckets and descriptor URLs".into()))
    } else {
        Ok(None)
    }
}

/// Fetches a snapshot into the store from a bucket, a descriptor URL
/// (`https://.../refs/NAME.snap.json`), a published bundle
/// (`https://.../app.snap`) or a release root (local or `ssh://`).
pub fn pull(source: &str, snapshot: Option<&str>, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let policy = o.trust()?;
    let check = &policy;
    if let Some((b, key, expected, name)) = bucket_source(source, snapshot, o, "pulling")? {
        let r = o.retry(|| bucket::fetch(&store, b.as_ref(), &key, expected.as_deref(), name.as_deref(), check))?;
        return Ok(to_value(&r));
    }
    if source.starts_with("https://") || source.starts_with("http://") {
        let http = o.http()?;
        return Ok(to_value(&o.retry(|| remote::pull_http(&store, source, snapshot, &http, check))?));
    }
    let spec = snapshot.ok_or_else(|| Error::InvalidArgument("pulling from a release root needs a snapshot".into()))?;
    let policy = match &policy.root {
        Some(r) => policy.under_root(r)?,
        None => policy,
    };
    let recv = ReceiveOptions {
        trusted_keys: policy.trusted,
        require_signature: policy.require_signature,
        threshold: policy.threshold,
        ..Default::default()
    };
    let sopts = o.store_options()?;
    Ok(to_value(&o.retry(|| remote::pull_from(&store, source, spec, &recv, &sopts))?))
}

/// Brings the release root `root` to the snapshot a bucket reference or
/// descriptor URL names, fetching only missing objects, activating it
/// atomically and collecting content no kept release needs. Options:
/// `keep_releases` (default 3), `dry_run` (read only the descriptor),
/// `retry_quarantined` (try again a release whose activation hooks failed).
pub fn sync(source: &str, snapshot: Option<&str>, root: &str, o: &Options) -> Result<Value> {
    let (b, key, expected, name) = bucket_source(source, snapshot, o, "syncing")?.ok_or_else(|| {
        Error::InvalidArgument(
            "sync follows a bucket (s3://, gs://, azure://, file://) or a descriptor URL (https://.../refs/NAME.snap.json)"
                .into(),
        )
    })?;
    let check = &o.trust()?;
    let keep = o.u64("keep_releases")?.unwrap_or(3) as usize;
    if keep == 0 {
        return Err(Error::InvalidArgument("option `keep_releases` must be at least 1".into()));
    }
    let root = Path::new(root);
    let hooks = o.hooks()?;
    if o.bool("dry_run", false)? {
        let rr = ReleaseRoot::new(root);
        let u = o.retry(|| bucket::check_release(&rr, b.as_ref(), &key, expected.as_deref(), check))?;
        return Ok(json!({"snapshot": u.snapshot, "changed": u.changed, "dry_run": true}));
    }
    std::fs::create_dir_all(root).map_err(io("create directory", root))?;
    let rr = ReleaseRoot::new(root).with_keep_releases(keep).with_hooks(hooks);
    if o.bool("retry_quarantined", false)? {
        rr.release_quarantine()?;
    }
    let sopts = o.store_options()?;
    let u = o.retry(|| {
        let store = rr.open_store(Access::Shared, sopts.clone())?;
        bucket::update_release(&rr, &store, b.as_ref(), &key, expected.as_deref(), name.as_deref(), check)
    })?;
    if u.changed {
        let store = rr.open_store(Access::Exclusive, sopts.clone())?;
        store.gc(GcOptions { dry_run: false, keep_last: Some(keep) })?;
    }
    Ok(to_value(&u))
}

/// Updates every node of the fleet file `fleet` to `snapshot` from the
/// store, running `websnap sync` on each over SSH, through the mesh unless
/// `direct`. Options: `origin` (a bucket to publish to and sync from;
/// otherwise this machine serves as the fleet's `[origin]` node with the
/// `credentials` directory, on `listen`), `direct`, `parallel`,
/// `allow_http`. Resolves to the report, also when nodes failed (`failed`).
pub fn distribute(snapshot: &str, fleet: &str, o: &Options) -> Result<Value> {
    use websnap_core::mesh::fleet::{self, Deploy, Fleet};
    let mut f = Fleet::load(Path::new(fleet))?;
    if o.bool("direct", false)? {
        f.distribution.mesh = false;
    }
    if let Some(p) = o.u64("parallel")? {
        f.distribution.parallel = (p as usize).max(1);
    }
    let dir = o.str("store")?.map(PathBuf::from).unwrap_or_else(remote::default_store_dir);
    let sopts = o.store_options()?;
    let open = || Store::open_with(&dir, Access::Shared, sopts.clone());
    let id = open()?.resolve(snapshot)?;
    let http = o.http()?;
    let origin = o.str("origin")?;
    let listen = o.str("listen")?;
    let creds;
    let how = match &origin {
        Some(location) => Deploy::Bucket { location, http: &http },
        None => {
            let c = o.str("credentials")?.ok_or_else(|| {
                Error::InvalidArgument(
                    "pass `origin` (a bucket), or `credentials` to serve as the [origin] node".into(),
                )
            })?;
            creds = websnap_core::mesh::tls::Credentials::load(c)?;
            Deploy::OriginNode { credentials: &creds, listen: listen.as_deref() }
        }
    };
    let runner = fleet::ssh_runner(websnap_core::ssh::SshOptions::default());
    let r = fleet::distribute_snapshot(&f, &open, &id, how, &runner, &o.control, &|_| {})?;
    Ok(to_value(&r))
}

/// The active release of a local release root: `{snapshot, dir, previous}`,
/// or null when nothing has been activated. `dir` is the directory to load.
pub fn current(root: &str, _: &Options) -> Result<Value> {
    let rr = ReleaseRoot::new(root);
    Ok(match rr.current()? {
        None => Value::Null,
        Some(id) => json!({"snapshot": id, "dir": rr.release_dir(&id), "previous": rr.previous_release()?}),
    })
}

/// Makes a retained snapshot (default: the previously active one) the
/// current release of a local release root. Options: `keep_releases`.
pub fn rollback(root: &str, snapshot: Option<&str>, o: &Options) -> Result<Value> {
    let mut rr = ReleaseRoot::new(root).with_hooks(o.hooks()?);
    if let Some(keep) = o.u64("keep_releases")? {
        rr = rr.with_keep_releases(keep as usize);
    }
    let store = rr.open_store(Access::Shared, o.store_options()?)?;
    let id: ObjectId = match snapshot {
        Some(s) => store.resolve(s)?,
        None => {
            rr.previous(&store)?.ok_or_else(|| Error::SnapshotNotFound("no previously activated release".into()))?
        }
    };
    Ok(to_value(&rr.activate(&store, &id, false)?))
}

/// Names a retained snapshot.
pub fn tag(name: &str, snapshot: &str, o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let id = store.resolve(snapshot)?;
    if !store.has_snapshot(&id) {
        return Err(Error::SnapshotNotFound(snapshot.into()));
    }
    store.set_ref(name, &id)?;
    Ok(json!({"name": name, "snapshot": id}))
}

/// Lists snapshot history and references.
pub fn history(o: &Options) -> Result<Value> {
    let store = o.store(Access::Shared)?;
    let refs: Vec<Value> = store.list_refs()?.into_iter().map(|(n, i)| json!({"name": n, "snapshot": i})).collect();
    Ok(json!({"history": store.history()?, "refs": refs}))
}

/// Removes content no retained snapshot references. Options: `dry_run`,
/// `keep_last`.
pub fn gc(o: &Options) -> Result<Value> {
    let store = o.store(Access::Exclusive)?;
    let r = store
        .gc(GcOptions { dry_run: o.bool("dry_run", false)?, keep_last: o.u64("keep_last")?.map(|n| n as usize) })?;
    Ok(to_value(&r))
}

/// Generates an Ed25519 signing key, written to `output` with owner-only
/// permissions. Refuses to overwrite an existing file.
pub fn generate_key(output: &str) -> Result<Value> {
    let k = SecretKey::generate()?;
    k.save(Path::new(output))?;
    Ok(json!({"public_key": k.public().to_string(), "secret_key_file": output}))
}

/// The public key of the signing key in `key`.
pub fn public_key(key: &str) -> Result<Value> {
    Ok(json!({"public_key": SecretKey::load(Path::new(key))?.public().to_string()}))
}

/// The library version.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod option_tests {
    use super::*;

    #[test]
    fn known_options_are_exactly_those_read() {
        let src = include_str!("lib.rs");
        let mut read = std::collections::BTreeSet::new();
        for accessor in [".str(\"", ".bool(\"", ".u64(\"", ".strs(\"", ".get(\""] {
            for part in src.split(accessor).skip(1) {
                let name = &part[..part.find('"').unwrap()];
                if name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') && !name.is_empty() {
                    read.insert(name);
                }
            }
        }
        let known: std::collections::BTreeSet<&str> = KNOWN.iter().copied().collect();
        assert_eq!(read, known);
    }

    #[test]
    fn unknown_options_are_refused() {
        let e = Options::new(Some(serde_json::json!({"require_signatures": true})), Control::new()).err().unwrap();
        assert!(e.to_string().contains("unknown option `require_signatures`"), "{e}");
        Options::new(Some(serde_json::json!({"require_signature": true})), Control::new()).unwrap();
    }
}
