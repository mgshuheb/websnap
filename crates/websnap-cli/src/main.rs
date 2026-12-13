use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use serde_json::json;
use websnap_core::bucket;
use websnap_core::bundle::{self, BundleReader, RangeSource};
use websnap_core::deploy::ReleaseRoot;
use websnap_core::hooks::Hooks;
use websnap_core::hosting::{self, HostingOptions};
use websnap_core::protocol::Conn;
use websnap_core::remote;
use websnap_core::sign::{self, Authenticity, PublicKey, SecretKey};
use websnap_core::store::{Access, GcOptions, StoreOptions};
use websnap_core::sync::{self, ReceiveOptions, SyncReport};
use websnap_core::{Descriptor, Error, ErrorKind, Manifest, ObjectId, PackOptions, RestoreOptions, Store, diff};

mod output;
use output::{Out, bytes, printable};

#[derive(Parser)]
#[command(
    name = "websnap",
    version,
    about = "Package, verify and distribute application snapshots. Transfer only what's missing."
)]
struct Cli {
    #[command(flatten)]
    global: Global,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Global {
    /// Content store directory [env: WEBSNAP_STORE; default: user cache directory]
    #[arg(long, global = true, value_name = "DIR")]
    store: Option<PathBuf>,
    /// Emit machine-readable JSON on stdout
    #[arg(long, global = true)]
    json: bool,
    /// Suppress non-error output
    #[arg(long, short, global = true)]
    quiet: bool,
    /// Skip fsync. Faster, but a power loss may lose recently written data
    #[arg(long, global = true)]
    no_fsync: bool,
    /// Report progress on stderr as JSON lines ({"phase","done","total"})
    #[arg(long, global = true)]
    progress: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Create a snapshot of a directory
    Pack(PackArgs),
    /// Show a snapshot's metadata and contents
    Inspect {
        /// Snapshot reference, identity, prefix, or .snap/.snap.delta/.snap.json file
        snapshot: String,
        /// List every entry
        #[arg(long)]
        files: bool,
    },
    /// Verify integrity and, optionally, authenticity of a snapshot
    Verify {
        snapshot: String,
        #[command(flatten)]
        trust: TrustArgs,
        /// Also check that this directory matches the snapshot exactly
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
    /// Reconstruct a snapshot into a directory
    Restore {
        snapshot: String,
        #[arg(long, short, value_name = "DIR")]
        output: PathBuf,
        /// Replace the output directory if it exists
        #[arg(long)]
        replace: bool,
        #[command(flatten)]
        trust: TrustArgs,
    },
    /// Compare two snapshots
    Diff {
        old: String,
        new: String,
    },
    /// Write a portable snapshot (.snap) or incremental bundle (.snap.delta)
    Export {
        snapshot: String,
        #[arg(long, short, value_name = "FILE")]
        output: PathBuf,
        /// Omit content of these snapshots (produces an incremental bundle)
        #[arg(long, value_name = "SNAPSHOT")]
        base: Vec<String>,
    },
    /// Import a .snap or .snap.delta bundle into the store
    Import {
        file: PathBuf,
    },
    /// Show snapshot history
    History,
    /// Keep a snapshot from being removed by garbage collection
    Pin {
        snapshot: String,
    },
    Unpin {
        snapshot: String,
    },
    /// Stop retaining a snapshot (content is reclaimed by gc)
    Remove {
        snapshot: String,
    },
    /// Name a snapshot
    Tag {
        name: String,
        snapshot: String,
    },
    /// Remove unreferenced content from the store
    Gc {
        #[arg(long)]
        dry_run: bool,
        /// Also drop all but the N most recent unpinned, untagged snapshots
        #[arg(long, value_name = "N")]
        keep_last: Option<usize>,
        /// Wait for running operations instead of failing
        #[arg(long)]
        wait: bool,
    },
    /// Inspect or verify the content store
    #[command(subcommand)]
    Cache(CacheCommand),
    /// Manage signing keys
    #[command(subcommand)]
    Key(KeyCommand),
    /// Send a snapshot to a release root (local directory or ssh://host/path), a
    /// bucket, or a hosting platform (netlify://, vercel://, cloudflare-pages://)
    Push {
        snapshot: String,
        /// Release root (directory, ssh://host/path), bucket (s3://, gs://, azure://, file://)
        /// or hosting platform (netlify://SITE, vercel://[TEAM/]PROJECT, cloudflare-pages://ACCOUNT/PROJECT)
        destination: String,
        /// Publish it as the destination's current release (release roots only)
        #[arg(long)]
        activate: bool,
        /// Reference to set at the destination (default: SNAPSHOT, when it is a reference)
        #[arg(long)]
        name: Option<String>,
        /// Create a preview deployment instead of a production one (hosting platforms)
        #[arg(long)]
        preview: bool,
        /// Branch to deploy as (Netlify, Cloudflare Pages)
        #[arg(long)]
        branch: Option<String>,
        #[command(flatten)]
        release: ReleaseArgs,
        /// Allow a plain http:// object storage endpoint (local development only)
        #[arg(long)]
        allow_http: bool,
    },
    /// Fetch a snapshot into the store from a release root (local or
    /// ssh://), a bucket (s3://, gs://, azure://, file:// or https://.../refs/NAME.snap.json)
    /// or a published bundle (https://.../app.snap)
    Pull {
        source: String,
        /// Reference, identity or prefix known to the source (for URLs, an identity the snapshot must match)
        snapshot: Option<String>,
        #[command(flatten)]
        trust: TrustArgs,
        /// Allow plain http:// URLs (local development only)
        #[arg(long)]
        allow_http: bool,
    },
    /// Make a retained snapshot the current release of a release root
    Rollback {
        /// Snapshot to activate (default: the previously active one)
        snapshot: Option<String>,
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        /// Release directories to keep, the current one included
        #[arg(long, value_name = "N", default_value_t = websnap_core::deploy::DEFAULT_KEEP_RELEASES)]
        keep_releases: usize,
        /// Commands to run before and after each activation (a TOML file; see README)
        #[arg(long, value_name = "FILE")]
        hooks: Option<PathBuf>,
    },
    /// Show the active release of a release root and its directory
    ///
    /// On Windows `current` is a pointer file rather than a symbolic link;
    /// this prints the directory to load on every platform.
    Current {
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
    },
    /// Keep a release root at the snapshot a bucket reference names
    ///
    /// Fetches only the objects the release root's store lacks, activates the
    /// snapshot atomically and removes content no kept release needs. With
    /// --every, keeps checking the reference and activates each new snapshot;
    /// it stops cleanly on SIGTERM or Ctrl-C.
    Sync {
        /// Bucket (s3://, gs://, azure://, file://) or descriptor URL (https://.../refs/NAME.snap.json)
        source: String,
        /// For a bucket, the reference name or snapshot identity to follow; for a URL, an identity the snapshot must match
        snapshot: Option<String>,
        /// Release root to keep up to date (its store is <root>/store)
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        /// Keep following the reference, checking at this interval (for example 30s or 5m)
        #[arg(long, value_name = "INTERVAL", value_parser = parse_interval, conflicts_with = "dry_run")]
        every: Option<Duration>,
        /// Report whether the release root would change, fetching only the descriptor
        #[arg(long)]
        dry_run: bool,
        /// Release directories to keep, the current one included
        #[arg(long, value_name = "N", default_value_t = websnap_core::deploy::DEFAULT_KEEP_RELEASES)]
        keep_releases: usize,
        /// Commands to run before and after each activation (a TOML file; see README)
        #[arg(long, value_name = "FILE")]
        hooks: Option<PathBuf>,
        /// Try again a release whose activation hooks failed (it is otherwise skipped
        /// until the reference names another release)
        #[arg(long)]
        retry_quarantined: bool,
        #[command(flatten)]
        trust: TrustArgs,
        /// Allow plain http:// URLs (local development only)
        #[arg(long)]
        allow_http: bool,
    },
    /// Speak the transfer protocol on stdin/stdout (invoked by push and pull over SSH)
    Serve {
        /// Release root served (its store is <root>/store)
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        #[command(flatten)]
        trust: TrustArgs,
        /// Release directories to keep, the current one included
        #[arg(long, value_name = "N", default_value_t = websnap_core::deploy::DEFAULT_KEEP_RELEASES)]
        keep_releases: usize,
        /// Commands to run before and after each activation (a TOML file; see README)
        #[arg(long, value_name = "FILE")]
        hooks: Option<PathBuf>,
    },
    /// Sign a snapshot
    Sign {
        snapshot: String,
        #[arg(long, value_name = "FILE")]
        key: PathBuf,
    },
}

#[derive(Args)]
struct PackArgs {
    dir: PathBuf,
    /// Tag the snapshot with this name
    #[arg(long)]
    name: Option<String>,
    /// Exclude paths matching a glob (repeatable)
    #[arg(long, value_name = "GLOB")]
    exclude: Vec<String>,
    /// Include paths even if excluded, including by default (repeatable)
    #[arg(long, value_name = "GLOB")]
    include: Vec<String>,
    /// Do not apply the default exclusions (.git, .env*, private keys, ...)
    #[arg(long)]
    no_default_excludes: bool,
    /// Sign the snapshot with this secret key
    #[arg(long, value_name = "FILE")]
    sign: Option<PathBuf>,
    /// Also write a portable snapshot file
    #[arg(long, short, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Also write a reference descriptor (.snap.json)
    #[arg(long, value_name = "FILE")]
    descriptor: Option<PathBuf>,
}

#[derive(Args)]
struct TrustArgs {
    /// Trusted public key (ed25519:<hex>) or file containing one (repeatable)
    #[arg(long, value_name = "KEY")]
    trusted_key: Vec<String>,
    /// Fail unless signed by a trusted key
    #[arg(long)]
    require_signature: bool,
    /// Fail unless a bucket reference carries a release statement signed by a trusted key
    #[arg(long)]
    require_release: bool,
    /// Accept a release older than one already accepted from the same channel
    #[arg(long)]
    allow_downgrade: bool,
}

/// The release statement written with a bucket reference.
#[derive(Args)]
struct ReleaseArgs {
    /// Sign the reference's release statement with this secret key (buckets)
    #[arg(long, value_name = "FILE")]
    sign: Option<PathBuf>,
    /// Receivers refuse the release after this long, e.g. 30d (buckets; republish to extend)
    #[arg(long, value_name = "DURATION", value_parser = parse_interval)]
    expires: Option<Duration>,
    /// Platform the release is for, as OS-ARCH, e.g. linux-x86_64 (repeatable; buckets)
    #[arg(long, value_name = "OS-ARCH")]
    platform: Vec<String>,
    /// Oldest WebSnap receiver version able to install the release (buckets)
    #[arg(long, value_name = "VERSION")]
    min_receiver: Option<String>,
}

impl ReleaseArgs {
    fn given(&self) -> bool {
        self.sign.is_some() || self.expires.is_some() || !self.platform.is_empty() || self.min_receiver.is_some()
    }

    fn options(&self) -> Result<websnap_core::release::ReleaseOptions, Error> {
        Ok(websnap_core::release::ReleaseOptions {
            key: self.sign.as_deref().map(SecretKey::load).transpose()?.map(std::sync::Arc::new),
            expires_in: self.expires.map(|d| d.as_secs()),
            platforms: self.platform.clone(),
            min_receiver: self.min_receiver.clone(),
        })
    }
}

#[derive(Subcommand)]
enum CacheCommand {
    /// Show store location and usage
    Inspect,
    /// Verify every stored object
    Verify {
        /// Remove damaged objects so they can be fetched again
        #[arg(long)]
        repair: bool,
    },
}

#[derive(Subcommand)]
enum KeyCommand {
    /// Generate a signing key pair
    Generate {
        /// Path for the new secret key (created with owner-only permissions)
        #[arg(long, short, value_name = "FILE")]
        output: PathBuf,
    },
    /// Print the public key of a secret key
    Public { key: PathBuf },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let out = Out { json: cli.global.json, quiet: cli.global.quiet };
    if let Err(e) = signals::install() {
        out.error(&e);
        return ExitCode::from(exit_code(&e));
    }
    match run(cli, &out) {
        Ok(code) => code,
        Err(e) => {
            // A signal can surface as another failure first, such as an
            // ssh child exiting on the same Ctrl-C.
            let e = if signals::received() { Error::Cancelled } else { e };
            out.error(&e);
            ExitCode::from(exit_code(&e))
        }
    }
}

/// SIGINT and SIGTERM (Ctrl-C and Ctrl-Break on Windows) cancel the running
/// operation at its next checkpoint, so stores, outputs and release roots
/// keep their previous state, and the command exits with status 130. A
/// second signal exits at once.
mod signals {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use websnap_core::Error;
    use websnap_core::control::Control;

    static RECEIVED: AtomicBool = AtomicBool::new(false);
    static CONTROLS: Mutex<Vec<Control>> = Mutex::new(Vec::new());

    pub fn install() -> Result<(), Error> {
        ctrlc::set_handler(|| {
            if RECEIVED.swap(true, Ordering::SeqCst) {
                std::process::exit(130);
            }
            for c in CONTROLS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                c.cancel();
            }
        })
        .map_err(|e| Error::InvalidArgument(format!("cannot install a signal handler: {e}")))
    }

    /// A control that the next signal cancels.
    pub fn control() -> Control {
        let c = Control::new();
        if RECEIVED.load(Ordering::SeqCst) {
            c.cancel();
        }
        CONTROLS.lock().unwrap_or_else(|e| e.into_inner()).push(c.clone());
        c
    }

    pub fn received() -> bool {
        RECEIVED.load(Ordering::SeqCst)
    }
}

/// Reads the hooks file a server-side command was given.
fn load_hooks(path: Option<&Path>) -> Result<Option<std::sync::Arc<Hooks>>, Error> {
    path.map(|p| Hooks::load(p).map(std::sync::Arc::new)).transpose()
}

/// Exit codes are part of the CLI contract; see README.
fn exit_code(e: &Error) -> u8 {
    match e.kind() {
        ErrorKind::Integrity => 3,
        ErrorKind::NotFound => 4,
        ErrorKind::Conflict => 5,
        ErrorKind::Authentication => 6,
        ErrorKind::Transport | ErrorKind::Protocol => 7,
        ErrorKind::Unsupported | ErrorKind::Limit => 8,
        ErrorKind::Hook => 9,
        ErrorKind::Cancelled => 130,
        _ => 1,
    }
}

fn store_dir(g: &Global) -> PathBuf {
    g.store.clone().unwrap_or_else(remote::default_store_dir)
}

fn store_opts(g: &Global, wait: bool) -> StoreOptions {
    let control = signals::control();
    if g.progress {
        control.set_throttled_progress(std::time::Duration::from_millis(200), |p| {
            eprintln!("{}", json!(p));
        });
    }
    StoreOptions { durable: !g.no_fsync, wait, control, ..Default::default() }
}

fn open_store(g: &Global, access: Access, wait: bool) -> Result<Store, Error> {
    Store::open_with(store_dir(g), access, store_opts(g, wait))
}

/// A snapshot named on the command line: either retained in the store or
/// provided as a file.
enum Input {
    Stored(ObjectId),
    Bundle(PathBuf),
    Descriptor(Box<Descriptor>),
}

fn input(store: &Store, spec: &str) -> Result<Input, Error> {
    let path = Path::new(spec);
    if path.is_file() {
        if spec.ends_with(".snap.json") || spec.ends_with(".json") {
            let bytes = std::fs::read(path).map_err(|e| Error::Io { op: "read", path: path.into(), source: e })?;
            return Ok(Input::Descriptor(Box::new(Descriptor::from_json(&bytes)?)));
        }
        return Ok(Input::Bundle(path.to_path_buf()));
    }
    Ok(Input::Stored(store.resolve(spec)?))
}

/// Loads descriptor and manifest; bundles are imported into the store first.
/// With a trust policy, a bundle's signatures are checked before anything
/// from it is written to the store.
fn load(store: &Store, spec: &str, out: &Out, trust: Option<&TrustArgs>) -> Result<(Descriptor, Manifest), Error> {
    match input(store, spec)? {
        Input::Stored(id) => {
            let d = store.get_descriptor(&id)?;
            let m = store.get_manifest(&d.manifest)?;
            Ok((d, m))
        }
        Input::Bundle(path) => {
            let r = BundleReader::open(&path, store.limits())?;
            if let Some(t) = trust {
                check_trust(&r.index.descriptor, t)?;
            }
            let rep = r.import(store)?;
            out.note(&format!("Imported {} objects from {}", rep.objects, path.display()));
            let d = store.get_descriptor(&rep.snapshot)?;
            let m = store.get_manifest(&d.manifest)?;
            Ok((d, m))
        }
        Input::Descriptor(d) => {
            let m = store.get_manifest(&d.manifest)?;
            d.check_manifest(&m)?;
            if !store.has_snapshot(&d.snapshot) {
                store.put_descriptor(&d)?;
            }
            Ok((*d, m))
        }
    }
}

fn policy(t: &TrustArgs) -> Result<sign::TrustPolicy, Error> {
    let mut p = sign::TrustPolicy::from_specs(&t.trusted_key, t.require_signature)?;
    p.require_release = t.require_release;
    p.allow_downgrade = t.allow_downgrade;
    Ok(p)
}

fn trusted_keys(t: &TrustArgs) -> Result<Vec<PublicKey>, Error> {
    Ok(policy(t)?.trusted)
}

fn check_trust(d: &Descriptor, t: &TrustArgs) -> Result<Authenticity, Error> {
    policy(t)?.enforce_descriptor(d)
}

fn auth_label(a: &Authenticity) -> String {
    match a {
        Authenticity::Unsigned => "unsigned".into(),
        Authenticity::SignedUntrusted => "signed (signer not trusted)".into(),
        Authenticity::Trusted { key } => format!("signed by trusted key {key}"),
    }
}

/// Checks that every blob is present and intact.
fn verify_content(store: &Store, m: &Manifest) -> Result<u64, Error> {
    use rayon::prelude::*;
    let blobs = m.unique_blobs();
    blobs.par_iter().try_for_each(|(id, len)| {
        let data = store.get_blob(id)?;
        if data.len() as u64 != *len {
            return Err(Error::CorruptObject { id: *id, reason: "length differs from manifest".into() });
        }
        Ok(())
    })?;
    Ok(blobs.len() as u64)
}

fn run(cli: Cli, out: &Out) -> Result<ExitCode, Error> {
    let g = &cli.global;
    match cli.command {
        Command::Pack(a) => {
            let store = open_store(g, Access::Shared, true)?;
            let opts = PackOptions {
                exclude: a.exclude,
                include: a.include,
                default_excludes: !a.no_default_excludes,
                ..Default::default()
            };
            let (manifest, report) = websnap_core::create_snapshot(&store, &a.dir, &opts)?;
            let snapshot = manifest.snapshot_id();
            if let Some(key) = &a.sign {
                let key = SecretKey::load(key)?;
                let mut d = store.get_descriptor(&snapshot)?;
                let sig = key.sign(&snapshot);
                if !d.signatures.contains(&sig) {
                    d.signatures.push(sig);
                }
                store.put_descriptor(&d)?;
            }
            if let Some(name) = &a.name {
                store.set_ref(name, &snapshot)?;
            }
            if let Some(path) = &a.output {
                bundle::export(&store, &snapshot, &[], path)?;
            }
            if let Some(path) = &a.descriptor {
                let d = store.get_descriptor(&snapshot)?;
                write_file(path, d.to_json().as_bytes())?;
            }
            for p in &report.excluded {
                out.warn(&format!("excluded {p}"));
            }
            for p in &report.suspicious {
                out.warn(&format!("{p} appears to contain a private key"));
            }
            out.emit(json!(report), || {
                vec![
                    ("Snapshot", snapshot.to_string()),
                    ("Files", format!("{} ({} directories, {} symlinks)", report.files, report.dirs, report.symlinks)),
                    ("Artifact size", bytes(report.bytes)),
                    ("Content reused", bytes(report.reused_bytes)),
                    ("Stored", format!("{} in {} new objects", bytes(report.stored_bytes), report.new_blobs)),
                    ("Elapsed", format!("{} ms", report.elapsed_ms)),
                ]
            });
        }
        Command::Inspect { snapshot, files } => {
            let store = open_store(g, Access::Shared, true)?;
            let (d, m) = if let Input::Bundle(path) = input(&store, &snapshot)? {
                let r = BundleReader::open(&path, store.limits())?;
                (r.index.descriptor.clone(), r.manifest()?)
            } else {
                load(&store, &snapshot, out, None)?
            };
            let s = m.stats();
            let entries: Vec<_> = if files { m.entries.iter().map(entry_json).collect() } else { Vec::new() };
            out.emit(json!({"descriptor": d, "stats": s, "profile": m.profile, "entries": entries}), || {
                let mut rows = vec![
                    ("Snapshot", d.snapshot.to_string()),
                    ("Manifest", d.manifest.to_string()),
                    ("Files", s.files.to_string()),
                    ("Directories", s.dirs.to_string()),
                    ("Symlinks", s.symlinks.to_string()),
                    ("Artifact size", bytes(s.bytes)),
                    ("Chunking profile", m.profile.to_string()),
                    ("Signatures", d.signatures.len().to_string()),
                ];
                if !d.requires.is_empty() {
                    rows.push(("Requires", d.requires.join(", ")));
                }
                rows
            });
            if files && !out.json && !out.quiet {
                for e in &m.entries {
                    println!("{}", printable(&entry_line(e)));
                }
            }
        }
        Command::Verify { snapshot, trust, dir } => {
            let store = open_store(g, Access::Shared, true)?;
            let (d, m) = if let Input::Bundle(path) = input(&store, &snapshot)? {
                // Verify the file itself without importing it.
                let r = BundleReader::open(&path, store.limits())?;
                let m = r.manifest()?;
                verify_bundle(&r, &m, &store)?;
                (r.index.descriptor.clone(), m)
            } else {
                let (d, m) = load(&store, &snapshot, out, Some(&trust))?;
                verify_content(&store, &m)?;
                (d, m)
            };
            let auth = check_trust(&d, &trust)?;
            if let Some(dir) = dir {
                let opts = PackOptions {
                    default_excludes: false,
                    profile: websnap_core::chunk::PROFILE_1,
                    ..Default::default()
                };
                let (actual, _) = websnap_core::pack::scan(&dir, &opts)?;
                if actual.snapshot_id() != d.snapshot {
                    let changes = diff::compare(&m, &actual).changes;
                    return Err(Error::CorruptObject {
                        id: d.snapshot,
                        reason: format!(
                            "{} differs from the snapshot ({} changed paths, first: {})",
                            dir.display(),
                            changes.len(),
                            changes.first().map(|c| c.path.as_str()).unwrap_or("?")
                        ),
                    });
                }
            }
            out.emit(json!({"snapshot": d.snapshot, "integrity": "passed", "authenticity": auth}), || {
                vec![
                    ("Snapshot", d.snapshot.to_string()),
                    ("Integrity", "passed".into()),
                    ("Authenticity", auth_label(&auth)),
                ]
            });
        }
        Command::Restore { snapshot, output, replace, trust } => {
            let store = open_store(g, Access::Shared, true)?;
            let (d, m) = load(&store, &snapshot, out, Some(&trust))?;
            let auth = check_trust(&d, &trust)?;
            let r = websnap_core::restore(&store, &m, &output, &RestoreOptions { replace, reuse: None })?;
            store.record_history(&d.snapshot, "restore")?;
            out.emit(json!({"report": r, "authenticity": auth}), || {
                vec![
                    ("Snapshot", d.snapshot.to_string()),
                    ("Output", output.display().to_string()),
                    ("Files", r.files.to_string()),
                    ("Artifact size", bytes(r.bytes)),
                    ("Elapsed", format!("{} ms", r.elapsed_ms)),
                    ("Verification", "passed".into()),
                ]
            });
        }
        Command::Diff { old, new } => {
            let store = open_store(g, Access::Shared, true)?;
            let (_, a) = load(&store, &old, out, None)?;
            let (_, b) = load(&store, &new, out, None)?;
            let r = diff::compare(&a, &b);
            if out.json {
                out.emit(json!(r), Vec::new);
            } else if !out.quiet {
                for c in &r.changes {
                    let tag = match c.change {
                        diff::Change::Added => "A",
                        diff::Change::Removed => "D",
                        diff::Change::Modified => "M",
                        diff::Change::Metadata => "T",
                    };
                    println!("{tag} {}", printable(&c.path));
                }
                println!(
                    "{} changed paths; {} new content in {} objects, {} shared",
                    r.changes.len(),
                    bytes(r.new_bytes),
                    r.new_blobs,
                    bytes(r.shared_bytes)
                );
            }
        }
        Command::Export { snapshot, output, base } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            let bases = base.iter().map(|b| store.resolve(b)).collect::<Result<Vec<_>, _>>()?;
            let r = bundle::export(&store, &id, &bases, &output)?;
            out.emit(json!(r), || {
                vec![
                    ("Snapshot", id.to_string()),
                    ("Output", output.display().to_string()),
                    ("Kind", if r.complete { "portable".into() } else { "incremental".to_string() }),
                    ("Objects", format!("{} included, {} omitted", r.objects, r.omitted_objects)),
                    ("Size", bytes(r.bytes)),
                ]
            });
        }
        Command::Import { file } => {
            let store = open_store(g, Access::Shared, true)?;
            let r = BundleReader::open(&file, store.limits())?.import(&store)?;
            out.emit(json!(r), || {
                vec![
                    ("Snapshot", r.snapshot.to_string()),
                    ("Objects", r.objects.to_string()),
                    ("Stored", bytes(r.stored_bytes)),
                ]
            });
        }
        Command::History => {
            let store = open_store(g, Access::Shared, true)?;
            let h = store.history()?;
            let refs = store.list_refs()?;
            if out.json {
                out.emit(json!({"history": h, "refs": refs.iter().map(|(n, i)| json!({"name": n, "snapshot": i})).collect::<Vec<_>>()}), Vec::new);
            } else if !out.quiet {
                for e in &h {
                    let names: Vec<&str> =
                        refs.iter().filter(|(_, i)| *i == e.snapshot).map(|(n, _)| n.as_str()).collect();
                    let retained = if store.has_snapshot(&e.snapshot) { "" } else { " (removed)" };
                    println!(
                        "{}  {:<8} {}{}{}",
                        e.time,
                        e.event,
                        e.snapshot.short(),
                        if names.is_empty() { String::new() } else { format!(" [{}]", names.join(", ")) },
                        retained
                    );
                }
            }
        }
        Command::Pin { snapshot } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            store.pin(&id)?;
            out.note(&format!("Pinned {id}"));
        }
        Command::Unpin { snapshot } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            store.unpin(&id)?;
            out.note(&format!("Unpinned {id}"));
        }
        Command::Remove { snapshot } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            store.remove_snapshot(&id)?;
            for (name, target) in store.list_refs()? {
                if target == id {
                    store.delete_ref(&name)?;
                }
            }
            out.note(&format!("Removed {id}; run `websnap gc` to reclaim its content"));
        }
        Command::Tag { name, snapshot } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            if !store.has_snapshot(&id) {
                return Err(Error::SnapshotNotFound(snapshot));
            }
            store.set_ref(&name, &id)?;
            out.note(&format!("{name} -> {id}"));
        }
        Command::Gc { dry_run, keep_last, wait } => {
            let store = open_store(g, Access::Exclusive, wait)?;
            let r = store.gc(GcOptions { dry_run, keep_last })?;
            out.emit(json!(r), || {
                vec![
                    ("Snapshots removed", r.snapshots_removed.to_string()),
                    ("Objects removed", format!("{} ({})", r.objects_removed, bytes(r.bytes_removed))),
                    ("Objects retained", r.objects_retained.to_string()),
                    ("Mode", if dry_run { "dry run".into() } else { "applied".to_string() }),
                ]
            });
        }
        Command::Cache(CacheCommand::Inspect) => {
            let store = open_store(g, Access::Shared, true)?;
            let s = store.stats()?;
            out.emit(json!({"path": store.root(), "stats": s}), || {
                vec![
                    ("Path", store.root().display().to_string()),
                    ("Snapshots", s.snapshots.to_string()),
                    ("Objects", s.objects.to_string()),
                    ("Stored", bytes(s.stored_bytes)),
                ]
            });
        }
        Command::Cache(CacheCommand::Verify { repair }) => {
            let store = open_store(g, Access::Shared, true)?;
            let r = store.verify_all(repair)?;
            out.emit(json!(r), || {
                vec![
                    ("Objects checked", r.objects_checked.to_string()),
                    ("Damaged", r.corrupt.len().to_string()),
                    ("Removed", r.removed.to_string()),
                ]
            });
            if !r.corrupt.is_empty() && !repair {
                return Ok(ExitCode::from(3));
            }
        }
        Command::Key(KeyCommand::Generate { output }) => {
            let k = SecretKey::generate()?;
            k.save(&output)?;
            out.emit(json!({"public_key": k.public().to_string(), "secret_key_file": output}), || {
                vec![("Public key", k.public().to_string()), ("Secret key", output.display().to_string())]
            });
        }
        Command::Key(KeyCommand::Public { key }) => {
            let k = SecretKey::load(&key)?;
            out.emit(json!({"public_key": k.public().to_string()}), || vec![("Public key", k.public().to_string())]);
        }
        Command::Push { snapshot, destination, activate, name, preview, branch, release, allow_http }
            if hosting::is_hosting(&destination) =>
        {
            if activate || name.is_some() || release.given() {
                return Err(Error::InvalidArgument(
                    "hosting platforms activate every production deployment; --activate, --name and release options do not apply".into(),
                ));
            }
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            let opts = HostingOptions {
                http: websnap_core::http::HttpOptions::from_env(allow_http),
                preview,
                branch,
                ..Default::default()
            };
            let r = with_retries(out, || hosting::deploy(&store, &id, &destination, &opts))?;
            out.emit(json!(r), || {
                let mut rows = vec![
                    ("Snapshot", r.snapshot.to_string()),
                    ("Platform", r.platform.to_string()),
                    ("Deployment", r.deployment.clone()),
                ];
                if let Some(u) = &r.url {
                    rows.push(("URL", u.clone()));
                }
                rows.extend([
                    ("Kind", if r.preview { "preview".into() } else { "production".to_string() }),
                    ("Uploaded", format!("{} in {} of {} files", bytes(r.uploaded_bytes), r.uploaded_files, r.files)),
                    ("Already held", bytes(r.reused_bytes)),
                    ("Elapsed", format!("{} ms", r.elapsed_ms)),
                ]);
                rows
            });
        }
        Command::Push { preview, branch, .. } if preview || branch.is_some() => {
            return Err(Error::InvalidArgument("--preview and --branch apply to hosting platforms only".into()));
        }
        Command::Push { destination, release, .. } if release.given() && !bucket::is_bucket(&destination) => {
            return Err(Error::InvalidArgument(
                "--sign, --expires, --platform and --min-receiver describe a bucket reference's release".into(),
            ));
        }
        Command::Push { snapshot, destination, activate, name, release, allow_http, .. }
            if bucket::is_bucket(&destination) =>
        {
            if activate {
                return Err(Error::InvalidArgument(
                    "buckets have no current release to activate; publish a reference with --name and pull it".into(),
                ));
            }
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            let name = name.or_else(|| remote::send_options(&store, &snapshot, &id, false).name);
            let target = bucket::open(&destination, &websnap_core::http::HttpOptions::from_env(allow_http))?;
            if name.is_none() && release.given() {
                return Err(Error::InvalidArgument("a release statement needs a reference: pass --name".into()));
            }
            let release = release.options()?;
            let r = with_retries(out, || bucket::publish(&store, target.as_ref(), &id, name.as_deref(), &release))?;
            emit_sync(out, &r);
        }
        Command::Push { snapshot, destination, activate, name, .. } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            let mut send = remote::send_options(&store, &snapshot, &id, activate);
            if name.is_some() {
                send.name = name;
            }
            let r = with_retries(out, || transfer_push(g, &store, &id, &destination, &send))?;
            emit_sync(out, &r);
        }
        Command::Pull { source, snapshot, trust, allow_http }
            if bucket::is_bucket(&source) || bucket::is_descriptor_url(&source) =>
        {
            let store = open_store(g, Access::Shared, true)?;
            let http = websnap_core::http::HttpOptions::from_env(allow_http);
            let (source, key, expected, name) = if bucket::is_bucket(&source) {
                let spec = snapshot.ok_or_else(|| {
                    Error::InvalidArgument("pulling from a bucket needs a reference name or snapshot identity".into())
                })?;
                let key = bucket::descriptor_key(&spec)?;
                let name = key.starts_with("refs/").then(|| spec.clone());
                (bucket::open(&source, &http)?, key, None, name)
            } else {
                let (b, key) = bucket::open_descriptor_url(&source, &http)?;
                let name = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json")).map(String::from);
                (b, key, snapshot, name)
            };
            let policy = policy(&trust)?;
            let r = with_retries(out, || {
                bucket::fetch(&store, source.as_ref(), &key, expected.as_deref(), name.as_deref(), &policy)
            })?;
            emit_sync(out, &r);
        }
        Command::Pull { source, snapshot, trust, allow_http }
            if source.starts_with("http://") || source.starts_with("https://") =>
        {
            let store = open_store(g, Access::Shared, true)?;
            let http = websnap_core::http::HttpOptions::from_env(allow_http);
            let policy = policy(&trust)?;
            let report = with_retries(out, || remote::pull_http(&store, &source, snapshot.as_deref(), &http, &policy))?;
            emit_sync(out, &report);
        }
        Command::Pull { source, snapshot, trust, .. } => {
            let snapshot = snapshot.ok_or_else(|| {
                Error::InvalidArgument("pulling from a release root needs a snapshot argument".into())
            })?;
            let store = open_store(g, Access::Shared, true)?;
            let opts = ReceiveOptions {
                trusted_keys: trusted_keys(&trust)?,
                require_signature: trust.require_signature,
                ..Default::default()
            };
            let r = with_retries(out, || transfer_pull(g, &store, &source, &snapshot, &opts))?;
            emit_sync(out, &r);
        }
        Command::Rollback { snapshot, root, keep_releases, hooks } => {
            let rr =
                ReleaseRoot::new(&root).with_keep_releases(keep_releases).with_hooks(load_hooks(hooks.as_deref())?);
            let store = rr.open_store(Access::Shared, store_opts(g, true))?;
            let id = match snapshot {
                Some(s) => store.resolve(&s)?,
                None => rr
                    .previous(&store)?
                    .ok_or_else(|| Error::SnapshotNotFound("no previously activated release".into()))?,
            };
            let r = rr.activate(&store, &id, false)?;
            out.emit(json!(r), || {
                vec![
                    ("Active", r.snapshot.to_string()),
                    ("Previous", r.previous.map(|p| p.to_string()).unwrap_or_else(|| "none".into())),
                    (
                        "Reconstructed",
                        match (r.materialized, r.recycled) {
                            (false, _) => "no (existing release reused)".to_string(),
                            (true, Some(old)) => format!("yes, from release {old}"),
                            (true, None) => "yes".into(),
                        },
                    ),
                    ("Elapsed", format!("{} ms", r.elapsed_ms)),
                ]
            });
        }
        Command::Current { root } => {
            let rr = ReleaseRoot::new(&root);
            match rr.current()? {
                None => out.emit(json!(null), || vec![("Active", "none".to_string())]),
                Some(id) => {
                    let dir = rr.release_dir(&id);
                    let previous = rr.previous_release()?;
                    out.emit(json!({"snapshot": id, "dir": dir, "previous": previous}), || {
                        vec![
                            ("Active", id.to_string()),
                            ("Directory", dir.display().to_string()),
                            ("Previous", previous.map(|p| p.to_string()).unwrap_or_else(|| "none".into())),
                        ]
                    })
                }
            }
        }
        Command::Sync {
            source,
            snapshot,
            root,
            every,
            dry_run,
            keep_releases,
            hooks,
            retry_quarantined,
            trust,
            allow_http,
        } => {
            let mode = match (every, dry_run) {
                (_, true) => SyncMode::DryRun,
                (Some(i), _) => SyncMode::Every(i),
                (None, false) => SyncMode::Once,
            };
            let hooks = load_hooks(hooks.as_deref())?;
            let sync = SyncArgs { keep: keep_releases, hooks, retry_quarantined, allow_http };
            run_sync(g, out, &source, snapshot, &root, mode, sync, &trust)?;
        }
        Command::Serve { root, trust, keep_releases, hooks } => {
            let hooks = load_hooks(hooks.as_deref())?;
            std::fs::create_dir_all(&root).map_err(|e| Error::Io {
                op: "create directory",
                path: root.clone(),
                source: e,
            })?;
            let rr = ReleaseRoot::new(&root);
            let store = rr.open_store(Access::Shared, store_opts(g, true))?;
            let opts = ReceiveOptions {
                release_root: Some(root.clone()),
                keep_releases: Some(keep_releases),
                hooks,
                trusted_keys: trusted_keys(&trust)?,
                require_signature: trust.require_signature,
            };
            let mut conn = Conn::new(
                std::io::BufReader::with_capacity(1 << 20, std::io::stdin().lock()),
                std::io::BufWriter::with_capacity(1 << 20, std::io::stdout().lock()),
            );
            sync::serve(&mut conn, &store, &opts)?;
        }
        Command::Sign { snapshot, key } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            let key = SecretKey::load(&key)?;
            let mut d = store.get_descriptor(&id)?;
            let sig = key.sign(&id);
            if !d.signatures.contains(&sig) {
                d.signatures.push(sig.clone());
            }
            store.put_descriptor(&d)?;
            out.emit(json!(sig), || vec![("Snapshot", id.to_string()), ("Signed by", sig.key.clone())]);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Verifies every object in a bundle without importing it. Objects an
/// incremental bundle omits must be present in the store.
fn verify_bundle(r: &BundleReader<bundle::FileSource>, m: &Manifest, store: &Store) -> Result<(), Error> {
    for e in &r.index.entries {
        if e.kind != bundle::ObjectKind::Blob {
            continue;
        }
        let payload = r.source().read_at(e.offset, e.len)?;
        let raw = websnap_core::codec::decode(e.codec, &payload, e.raw_len as usize, e.id)?;
        if ObjectId::blob(&raw) != e.id {
            return Err(Error::CorruptObject {
                id: e.id,
                reason: "bundled content does not match its identity".into(),
            });
        }
    }
    for (id, _) in m.unique_blobs() {
        if r.index.find(bundle::ObjectKind::Blob, &id).is_none() && !store.has_blob(&id) {
            return Err(Error::MissingObject(id));
        }
    }
    Ok(())
}

fn write_file(path: &Path, data: &[u8]) -> Result<(), Error> {
    std::fs::write(path, data).map_err(|e| Error::Io { op: "write", path: path.into(), source: e })
}

fn entry_json(e: &websnap_core::manifest::Entry) -> serde_json::Value {
    use websnap_core::manifest::EntryKind;
    match &e.kind {
        EntryKind::Dir => json!({"path": e.path_lossy(), "type": "dir"}),
        EntryKind::File { executable, size, content, chunks } => json!({
            "path": e.path_lossy(), "type": "file", "size": size, "executable": executable,
            "content": content, "chunks": chunks.len().max(1)
        }),
        EntryKind::Symlink { target } => {
            json!({"path": e.path_lossy(), "type": "symlink", "target": String::from_utf8_lossy(target)})
        }
    }
}

fn entry_line(e: &websnap_core::manifest::Entry) -> String {
    use websnap_core::manifest::EntryKind;
    match &e.kind {
        EntryKind::Dir => format!("d          {}/", e.path_lossy()),
        EntryKind::File { executable, size, .. } => {
            format!("{} {:>9} {}", if *executable { "x" } else { "f" }, bytes(*size), e.path_lossy())
        }
        EntryKind::Symlink { target } => {
            format!("l          {} -> {}", e.path_lossy(), String::from_utf8_lossy(target))
        }
    }
}

fn transfer_push(
    g: &Global,
    store: &Store,
    id: &ObjectId,
    dest: &str,
    send: &sync::SendOptions,
) -> Result<SyncReport, Error> {
    remote::push_to(store, id, dest, send, &store_opts(g, true))
}

fn transfer_pull(
    g: &Global,
    store: &Store,
    source: &str,
    spec: &str,
    opts: &ReceiveOptions,
) -> Result<SyncReport, Error> {
    remote::pull_from(store, source, spec, opts, &store_opts(g, true))
}

/// Accepts `90`, `90s`, `5m` or `1h`.
fn parse_interval(s: &str) -> Result<Duration, String> {
    let (n, unit) = s.find(|c: char| !c.is_ascii_digit()).map_or((s, "s"), |i| s.split_at(i));
    let n: u64 = n.parse().map_err(|_| format!("invalid interval {s:?}; use for example 30s or 5m"))?;
    let secs = match unit {
        "s" => n,
        "m" => n.saturating_mul(60),
        "h" => n.saturating_mul(3600),
        "d" => n.saturating_mul(86400),
        _ => return Err(format!("invalid interval unit in {s:?}; use s, m, h or d")),
    };
    if secs == 0 {
        return Err("the interval must be at least 1s".into());
    }
    Ok(Duration::from_secs(secs))
}

enum SyncMode {
    Once,
    Every(Duration),
    DryRun,
}

struct SyncArgs {
    keep: usize,
    hooks: Option<std::sync::Arc<Hooks>>,
    retry_quarantined: bool,
    allow_http: bool,
}

#[allow(clippy::too_many_arguments)]
fn run_sync(
    g: &Global,
    out: &Out,
    source: &str,
    snapshot: Option<String>,
    root: &Path,
    mode: SyncMode,
    sync: SyncArgs,
    trust: &TrustArgs,
) -> Result<(), Error> {
    let SyncArgs { keep, hooks, retry_quarantined, allow_http } = sync;
    let http = websnap_core::http::HttpOptions::from_env(allow_http);
    let (target, key, expected, name) = if bucket::is_bucket(source) {
        let spec = snapshot.ok_or_else(|| {
            Error::InvalidArgument("syncing from a bucket needs a reference name or snapshot identity".into())
        })?;
        let key = bucket::descriptor_key(&spec)?;
        let name = key.starts_with("refs/").then(|| spec.clone());
        (bucket::open(source, &http)?, key, None, name)
    } else if bucket::is_descriptor_url(source) {
        let (b, key) = bucket::open_descriptor_url(source, &http)?;
        let name = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json")).map(String::from);
        (b, key, snapshot, name)
    } else {
        return Err(Error::InvalidArgument(
            "sync follows a bucket (s3://, gs://, azure://, file://) or a descriptor URL (https://.../refs/NAME.snap.json)"
                .into(),
        ));
    };
    let check = &policy(trust)?;
    if let SyncMode::DryRun = mode {
        let rr = ReleaseRoot::new(root);
        let u = with_retries(out, || bucket::check_release(&rr, target.as_ref(), &key, expected.as_deref(), check))?;
        out.emit(json!({"snapshot": u.snapshot, "changed": u.changed, "dry_run": true}), || {
            vec![
                ("Reference names", u.snapshot.to_string()),
                ("Would change", if u.changed { "yes".into() } else { "no (already current)".into() }),
            ]
        });
        return Ok(());
    }
    let every = match mode {
        SyncMode::Every(i) => Some(i),
        _ => None,
    };
    std::fs::create_dir_all(root).map_err(|e| Error::Io { op: "create directory", path: root.into(), source: e })?;
    let rr = ReleaseRoot::new(root).with_keep_releases(keep).with_hooks(hooks);
    if retry_quarantined {
        rr.release_quarantine()?;
    }
    // SIGTERM (as Kubernetes sends, which a process running as PID 1 would
    // otherwise ignore) cancels a transfer in progress and ends the loop;
    // activation itself is a single atomic rename.
    let opts = store_opts(g, true);
    let step = || -> Result<bucket::ReleaseUpdate, Error> {
        let store = rr.open_store(Access::Shared, opts.clone())?;
        let u =
            bucket::update_release(&rr, &store, target.as_ref(), &key, expected.as_deref(), name.as_deref(), check)?;
        drop(store);
        if u.changed {
            // Keep the content of the retained releases, for rollback.
            let store = rr.open_store(Access::Exclusive, opts.clone())?;
            store.gc(GcOptions { dry_run: false, keep_last: Some(keep) })?;
        }
        Ok(u)
    };
    let Some(every) = every else {
        let u = with_retries(out, step)?;
        emit_update(out, &u);
        return Ok(());
    };
    // The same failure (a quarantined release, an unreachable bucket) is
    // reported once, not at every interval.
    let mut last_error = None;
    loop {
        match with_retries(out, step) {
            Ok(u) => {
                last_error = None;
                if u.changed {
                    emit_update(out, &u)
                }
            }
            Err(e) if e.kind() == ErrorKind::Cancelled => return Ok(()),
            // Keep serving the current release and try again next time.
            Err(e) => {
                let m = e.to_string();
                if last_error.as_ref() != Some(&m) {
                    out.error(&e);
                    last_error = Some(m);
                }
            }
        }
        let deadline = std::time::Instant::now() + every;
        while std::time::Instant::now() < deadline {
            if opts.control.is_cancelled() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200).min(deadline - std::time::Instant::now()));
        }
    }
}

fn emit_update(out: &Out, u: &bucket::ReleaseUpdate) {
    out.emit(json!(u), || {
        let mut rows = vec![("Current", u.snapshot.to_string())];
        match (&u.fetched, &u.activated) {
            (Some(f), Some(a)) => {
                rows.push(("Fetched", format!("{} in {} objects", bytes(f.payload_bytes), f.objects_sent)));
                rows.push(("Content reused", bytes(f.reused_bytes)));
                rows.push(("Previous", a.previous.map(|p| p.to_string()).unwrap_or_else(|| "none".into())));
                rows.push(("Written", bytes(a.written_bytes)));
            }
            _ => rows.push(("Changed", "no (already current)".into())),
        }
        rows
    });
}

fn with_retries<T>(out: &Out, f: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    remote::with_retries(
        |e, delay, attempt| out.warn(&format!("{e}; retrying in {} ms (attempt {attempt}/4)", delay.as_millis())),
        f,
    )
}

fn emit_sync(out: &Out, r: &SyncReport) {
    out.emit(json!(r), || {
        vec![
            ("Snapshot", r.snapshot.to_string()),
            ("Artifact size", bytes(r.artifact_bytes)),
            ("Content reused", bytes(r.reused_bytes)),
            ("Payload sent", format!("{} in {} objects", bytes(r.payload_bytes), r.objects_sent)),
            ("Protocol total", bytes(r.protocol_bytes)),
            ("Activated", if r.activated { "yes".into() } else { "no".to_string() }),
            ("Elapsed", format!("{} ms", r.elapsed_ms)),
            ("Verification", "passed".into()),
        ]
    });
}

#[cfg(test)]
mod tests {
    use super::parse_interval;
    use std::time::Duration;

    #[test]
    fn intervals() {
        assert_eq!(parse_interval("45").unwrap(), Duration::from_secs(45));
        assert_eq!(parse_interval("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_interval("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_interval("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_interval("30d").unwrap(), Duration::from_secs(30 * 86400));
        for bad in ["", "0s", "s", "5w", "1.5m", "-1", "30 s"] {
            assert!(parse_interval(bad).is_err(), "{bad:?} was accepted");
        }
    }
}
