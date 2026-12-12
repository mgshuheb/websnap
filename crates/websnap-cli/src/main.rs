use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use serde_json::json;
use websnap_core::bundle::{self, BundleReader, RangeSource};
use websnap_core::deploy::ReleaseRoot;
use websnap_core::protocol::Conn;
use websnap_core::sign::{self, Authenticity, PublicKey, SecretKey};
use websnap_core::ssh::{SshOptions, SshSession, SshTarget};
use websnap_core::store::{Access, GcOptions, StoreOptions};
use websnap_core::sync::{self, ReceiveOptions, SyncReport};
use websnap_core::{Descriptor, Error, ErrorKind, Manifest, ObjectId, PackOptions, RestoreOptions, Store, diff};

mod output;
use output::{Out, bytes};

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
    /// Send a snapshot to a release root (local directory or ssh://host/path)
    Push {
        snapshot: String,
        destination: String,
        /// Publish it as the destination's current release
        #[arg(long)]
        activate: bool,
    },
    /// Fetch a snapshot into the store from a release root (local or
    /// ssh://) or a published bundle (https://.../app.snap)
    Pull {
        source: String,
        /// Reference, identity or prefix known to the source (not used for bundle URLs)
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
    },
    /// Speak the transfer protocol on stdin/stdout (invoked by push and pull over SSH)
    Serve {
        /// Release root served (its store is <root>/store)
        #[arg(long, value_name = "DIR")]
        root: PathBuf,
        #[command(flatten)]
        trust: TrustArgs,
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
    let out = Out {
        json: cli.global.json,
        quiet: cli.global.quiet,
    };
    match run(cli, &out) {
        Ok(code) => code,
        Err(e) => {
            out.error(&e);
            ExitCode::from(exit_code(&e))
        }
    }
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
        ErrorKind::Cancelled => 130,
        _ => 1,
    }
}

fn store_dir(g: &Global) -> PathBuf {
    if let Some(s) = &g.store {
        return s.clone();
    }
    if let Some(s) = std::env::var_os("WEBSNAP_STORE") {
        return PathBuf::from(s);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(windows) {
        if let Some(d) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(d).join("websnap");
        }
    } else if cfg!(target_os = "macos") {
        if let Some(h) = home {
            return h.join("Library/Caches/websnap");
        }
    } else if let Some(d) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(d).join("websnap");
    } else if let Some(h) = home {
        return h.join(".cache/websnap");
    }
    PathBuf::from(".websnap")
}

fn store_opts(g: &Global, wait: bool) -> StoreOptions {
    StoreOptions {
        durable: !g.no_fsync,
        wait,
        ..Default::default()
    }
}

fn open_store(g: &Global, access: Access, wait: bool) -> Result<Store, Error> {
    Store::open_with(store_dir(g), access, store_opts(g, wait))
}

/// A snapshot named on the command line: either retained in the store or
/// provided as a file.
enum Input {
    Stored(ObjectId),
    Bundle(PathBuf),
    Descriptor(Descriptor),
}

fn input(store: &Store, spec: &str) -> Result<Input, Error> {
    let path = Path::new(spec);
    if path.is_file() {
        if spec.ends_with(".snap.json") || spec.ends_with(".json") {
            let bytes = std::fs::read(path).map_err(|e| Error::Io {
                op: "read",
                path: path.into(),
                source: e,
            })?;
            return Ok(Input::Descriptor(Descriptor::from_json(&bytes)?));
        }
        return Ok(Input::Bundle(path.to_path_buf()));
    }
    Ok(Input::Stored(store.resolve(spec)?))
}

/// Loads descriptor and manifest; bundles are imported into the store first.
fn load(store: &Store, spec: &str, out: &Out) -> Result<(Descriptor, Manifest), Error> {
    match input(store, spec)? {
        Input::Stored(id) => {
            let d = store.get_descriptor(&id)?;
            let m = store.get_manifest(&d.manifest)?;
            Ok((d, m))
        }
        Input::Bundle(path) => {
            let r = BundleReader::open(&path, store.limits())?;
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
            Ok((d, m))
        }
    }
}

fn trusted_keys(t: &TrustArgs) -> Result<Vec<PublicKey>, Error> {
    t.trusted_key
        .iter()
        .map(|k| {
            if Path::new(k).is_file() {
                PublicKey::load(Path::new(k))
            } else {
                PublicKey::parse(k)
            }
        })
        .collect()
}

fn check_trust(d: &Descriptor, t: &TrustArgs) -> Result<Authenticity, Error> {
    let keys = trusted_keys(t)?;
    let auth = sign::check(&d.snapshot, &d.signatures, &keys)?;
    let required = t.require_signature || !keys.is_empty();
    if required && !matches!(auth, Authenticity::Trusted { .. }) {
        return Err(Error::Signature(match auth {
            Authenticity::Unsigned => "snapshot is not signed".into(),
            _ => "snapshot is not signed by a trusted key".into(),
        }));
    }
    Ok(auth)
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
            return Err(Error::CorruptObject {
                id: *id,
                reason: "length differs from manifest".into(),
            });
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
                    (
                        "Files",
                        format!(
                            "{} ({} directories, {} symlinks)",
                            report.files, report.dirs, report.symlinks
                        ),
                    ),
                    ("Artifact size", bytes(report.bytes)),
                    ("Content reused", bytes(report.reused_bytes)),
                    (
                        "Stored",
                        format!("{} in {} new objects", bytes(report.stored_bytes), report.new_blobs),
                    ),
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
                load(&store, &snapshot, out)?
            };
            let s = m.stats();
            let entries: Vec<_> = if files {
                m.entries.iter().map(entry_json).collect()
            } else {
                Vec::new()
            };
            out.emit(
                json!({"descriptor": d, "stats": s, "profile": m.profile, "entries": entries}),
                || {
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
                },
            );
            if files && !out.json && !out.quiet {
                for e in &m.entries {
                    println!("{}", entry_line(e));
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
                let (d, m) = load(&store, &snapshot, out)?;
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
            out.emit(
                json!({"snapshot": d.snapshot, "integrity": "passed", "authenticity": auth}),
                || {
                    vec![
                        ("Snapshot", d.snapshot.to_string()),
                        ("Integrity", "passed".into()),
                        ("Authenticity", auth_label(&auth)),
                    ]
                },
            );
        }
        Command::Restore {
            snapshot,
            output,
            replace,
            trust,
        } => {
            let store = open_store(g, Access::Shared, true)?;
            let (d, m) = load(&store, &snapshot, out)?;
            let auth = check_trust(&d, &trust)?;
            let r = websnap_core::restore(&store, &m, &output, &RestoreOptions { replace })?;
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
            let (_, a) = load(&store, &old, out)?;
            let (_, b) = load(&store, &new, out)?;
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
                    println!("{tag} {}", c.path);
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
                    (
                        "Kind",
                        if r.complete {
                            "portable".into()
                        } else {
                            "incremental".to_string()
                        },
                    ),
                    (
                        "Objects",
                        format!("{} included, {} omitted", r.objects, r.omitted_objects),
                    ),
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
                    let names: Vec<&str> = refs
                        .iter()
                        .filter(|(_, i)| *i == e.snapshot)
                        .map(|(n, _)| n.as_str())
                        .collect();
                    let retained = if store.has_snapshot(&e.snapshot) {
                        ""
                    } else {
                        " (removed)"
                    };
                    println!(
                        "{}  {:<8} {}{}{}",
                        e.time,
                        e.event,
                        e.snapshot.short(),
                        if names.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", names.join(", "))
                        },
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
        Command::Gc {
            dry_run,
            keep_last,
            wait,
        } => {
            let store = open_store(g, Access::Exclusive, wait)?;
            let r = store.gc(GcOptions { dry_run, keep_last })?;
            out.emit(json!(r), || {
                vec![
                    ("Snapshots removed", r.snapshots_removed.to_string()),
                    (
                        "Objects removed",
                        format!("{} ({})", r.objects_removed, bytes(r.bytes_removed)),
                    ),
                    ("Objects retained", r.objects_retained.to_string()),
                    (
                        "Mode",
                        if dry_run {
                            "dry run".into()
                        } else {
                            "applied".to_string()
                        },
                    ),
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
            out.emit(
                json!({"public_key": k.public().to_string(), "secret_key_file": output}),
                || {
                    vec![
                        ("Public key", k.public().to_string()),
                        ("Secret key", output.display().to_string()),
                    ]
                },
            );
        }
        Command::Key(KeyCommand::Public { key }) => {
            let k = SecretKey::load(&key)?;
            out.emit(json!({"public_key": k.public().to_string()}), || {
                vec![("Public key", k.public().to_string())]
            });
        }
        Command::Push {
            snapshot,
            destination,
            activate,
        } => {
            let store = open_store(g, Access::Shared, true)?;
            let id = store.resolve(&snapshot)?;
            let r = with_retries(out, || transfer_push(g, &store, &id, &destination, activate))?;
            emit_sync(out, &r);
        }
        Command::Pull {
            source,
            snapshot,
            trust,
            allow_http,
        } if source.starts_with("http://") || source.starts_with("https://") => {
            let store = open_store(g, Access::Shared, true)?;
            let start = std::time::Instant::now();
            let http = websnap_core::http::HttpOptions::from_env(allow_http);
            let (desc, rep) = with_retries(out, || {
                let source = websnap_core::http::HttpSource::new(&source, &http)?;
                let reader = BundleReader::new(source, store.limits())?;
                let desc = reader.index.descriptor.clone();
                if let Some(s) = &snapshot {
                    let hex = s.trim_start_matches("b3:");
                    if hex.len() < 8 || !desc.snapshot.to_hex().starts_with(hex) {
                        return Err(Error::InvalidArgument(format!(
                            "bundle contains {}, not {s}",
                            desc.snapshot
                        )));
                    }
                }
                check_trust(&desc, &trust)?;
                let rep = reader.import(&store)?;
                Ok((desc, rep))
            })?;
            let report = SyncReport {
                snapshot: desc.snapshot,
                artifact_bytes: desc.size,
                objects_sent: rep.objects,
                payload_bytes: rep.fetched_bytes,
                missing_bytes: rep.imported_bytes,
                reused_bytes: desc.size.saturating_sub(rep.imported_bytes),
                up_to_date: rep.objects == 0,
                elapsed_ms: start.elapsed().as_millis() as u64,
                ..Default::default()
            };
            emit_sync(out, &report);
        }
        Command::Pull {
            source,
            snapshot,
            trust,
            ..
        } => {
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
        Command::Rollback { snapshot, root } => {
            let rr = ReleaseRoot::new(&root);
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
                    (
                        "Previous",
                        r.previous.map(|p| p.to_string()).unwrap_or_else(|| "none".into()),
                    ),
                    (
                        "Reconstructed",
                        if r.materialized {
                            "yes".into()
                        } else {
                            "no (existing release reused)".to_string()
                        },
                    ),
                    ("Elapsed", format!("{} ms", r.elapsed_ms)),
                ]
            });
        }
        Command::Serve { root, trust } => {
            std::fs::create_dir_all(&root).map_err(|e| Error::Io {
                op: "create directory",
                path: root.clone(),
                source: e,
            })?;
            let rr = ReleaseRoot::new(&root);
            let store = rr.open_store(Access::Shared, store_opts(g, true))?;
            let opts = ReceiveOptions {
                release_root: Some(root.clone()),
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
            out.emit(json!(sig), || {
                vec![("Snapshot", id.to_string()), ("Signed by", sig.key.clone())]
            });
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
    std::fs::write(path, data).map_err(|e| Error::Io {
        op: "write",
        path: path.into(),
        source: e,
    })
}

fn entry_json(e: &websnap_core::manifest::Entry) -> serde_json::Value {
    use websnap_core::manifest::EntryKind;
    match &e.kind {
        EntryKind::Dir => json!({"path": e.path_lossy(), "type": "dir"}),
        EntryKind::File {
            executable,
            size,
            content,
            chunks,
        } => json!({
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
            format!(
                "{} {:>9} {}",
                if *executable { "x" } else { "f" },
                bytes(*size),
                e.path_lossy()
            )
        }
        EntryKind::Symlink { target } => {
            format!("l          {} -> {}", e.path_lossy(), String::from_utf8_lossy(target))
        }
    }
}

fn is_ssh(dest: &str) -> bool {
    dest.starts_with("ssh://")
        || (!cfg!(windows) && !Path::new(dest).exists() && dest.contains(':') && !dest.contains("://"))
}

fn transfer_push(g: &Global, store: &Store, id: &ObjectId, dest: &str, activate: bool) -> Result<SyncReport, Error> {
    if is_ssh(dest) {
        let target = SshTarget::parse(dest)?;
        let (session, mut conn) = SshSession::connect(&target, &SshOptions::default())?;
        let res = sync::push(&mut conn, store, id, activate);
        session.finish(conn, res)
    } else {
        let root = Path::new(dest);
        std::fs::create_dir_all(root).map_err(|e| Error::Io {
            op: "create directory",
            path: root.into(),
            source: e,
        })?;
        let rr = ReleaseRoot::new(root);
        let dst = rr.open_store(Access::Shared, store_opts(g, true))?;
        let opts = ReceiveOptions {
            release_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        sync::push_local(store, &dst, id, &opts, activate)
    }
}

fn transfer_pull(
    g: &Global,
    store: &Store,
    source: &str,
    spec: &str,
    opts: &ReceiveOptions,
) -> Result<SyncReport, Error> {
    if is_ssh(source) {
        let target = SshTarget::parse(source)?;
        let (session, mut conn) = SshSession::connect(&target, &SshOptions::default())?;
        let res = sync::pull(&mut conn, store, spec, opts);
        session.finish(conn, res)
    } else {
        let rr = ReleaseRoot::new(source);
        let src = rr.open_store(Access::Shared, store_opts(g, true))?;
        let id = src.resolve(spec)?;
        sync::push_local(&src, store, &id, opts, false)
    }
}

/// Retries transient transport failures with bounded exponential backoff and
/// jitter. Transfers resume, so a retry only sends what is still missing.
fn with_retries<T>(out: &Out, mut f: impl FnMut() -> Result<T, Error>) -> Result<T, Error> {
    const ATTEMPTS: u32 = 4;
    let mut attempt = 1;
    loop {
        match f() {
            Err(e) if e.is_transient() && attempt < ATTEMPTS => {
                let mut j = [0u8; 1];
                let _ = getrandom::fill(&mut j);
                let delay = std::time::Duration::from_millis((500u64 << attempt) + j[0] as u64 * 2);
                out.warn(&format!(
                    "{e}; retrying in {} ms (attempt {}/{ATTEMPTS})",
                    delay.as_millis(),
                    attempt + 1
                ));
                std::thread::sleep(delay);
                attempt += 1;
            }
            r => return r,
        }
    }
}

fn emit_sync(out: &Out, r: &SyncReport) {
    out.emit(json!(r), || {
        vec![
            ("Snapshot", r.snapshot.to_string()),
            ("Artifact size", bytes(r.artifact_bytes)),
            ("Content reused", bytes(r.reused_bytes)),
            (
                "Payload sent",
                format!("{} in {} objects", bytes(r.payload_bytes), r.objects_sent),
            ),
            ("Protocol total", bytes(r.protocol_bytes)),
            ("Activated", if r.activated { "yes".into() } else { "no".to_string() }),
            ("Elapsed", format!("{} ms", r.elapsed_ms)),
            ("Verification", "passed".into()),
        ]
    });
}
