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
use websnap_core::root;
use websnap_core::sign::{self, Authenticity, PublicKey, SecretKey};
use websnap_core::store::{Access, GcOptions, StoreOptions};
use websnap_core::sync::{self, ReceiveOptions, SyncReport};
use websnap_core::{Descriptor, Error, ErrorKind, Manifest, ObjectId, PackOptions, RestoreOptions, Store, diff};

mod mesh;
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
    /// Cancel when standard input closes. Used for commands run over SSH,
    /// which no signal reaches when the caller stops.
    #[arg(long, global = true, hide = true)]
    cancel_on_eof: bool,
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
    /// Manage trust roots: which keys sign releases, how many must agree,
    /// and their rotation
    #[command(subcommand)]
    Root(RootCommand),
    /// Add signatures to the release statement a bucket reference holds
    ///
    /// For thresholds: each holder of a release key co-signs the statement
    /// the publisher wrote. The statement itself is not changed.
    Cosign {
        /// Bucket (s3://, gs://, azure://, oci://, file://)
        bucket: String,
        /// Reference name
        name: String,
        /// Secret key to sign with (repeatable)
        #[arg(long, value_name = "FILE", required = true)]
        key: Vec<PathBuf>,
        /// Allow a plain http:// object storage endpoint (local development only)
        #[arg(long)]
        allow_http: bool,
    },
    /// Send a snapshot to a release root (local directory or ssh://host/path), a
    /// bucket, or a hosting platform (netlify://, vercel://, cloudflare-pages://)
    Push {
        snapshot: String,
        /// Release root (directory, ssh://host/path), bucket (s3://, gs://, azure://, oci://, file://)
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
    /// ssh://), a bucket (s3://, gs://, azure://, oci://, file:// or https://.../refs/NAME.snap.json)
    /// or a published bundle (https://.../app.snap)
    Pull {
        source: String,
        /// Reference, identity or prefix known to the source (for URLs, an identity the snapshot must match)
        snapshot: Option<String>,
        #[command(flatten)]
        trust: TrustArgs,
        /// Fetch content-addressed objects from this peer first (`websnap share`;
        /// repeatable; buckets and descriptor URLs only). What peers return is verified
        #[arg(long, value_name = "URL")]
        peer: Vec<String>,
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
        /// Bucket (s3://, gs://, azure://, oci://, file://) or descriptor URL (https://.../refs/NAME.snap.json)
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
        /// Fetch content-addressed objects from this peer first (`websnap share`;
        /// repeatable; buckets and descriptor URLs only). What peers return is verified
        #[arg(long, value_name = "URL")]
        peer: Vec<String>,
        /// Allow plain http:// URLs (local development only)
        #[arg(long)]
        allow_http: bool,
        #[command(flatten)]
        mesh: Box<mesh::MeshArgs>,
    },
    /// Authenticated sharing between the nodes of a group (WebSnap Mesh)
    #[command(subcommand)]
    Mesh(mesh::MeshCommand),
    /// Update every node of a fleet to a snapshot, over SSH, through the mesh
    ///
    /// Runs `websnap sync` on each node of the fleet file. With the mesh on,
    /// a few seeds fetch from the source and the other nodes mostly from
    /// each other; each node must already run `websnap mesh serve`.
    Distribute(mesh::DistributeArgs),
    /// Serve the store's content to other machines pulling the same releases
    ///
    /// Read-only, content-addressed objects and manifests only: receivers name
    /// this server with --peer and verify everything it returns. References,
    /// descriptors and keys are never served. Runs until SIGTERM or Ctrl-C.
    Share {
        /// Release root whose store to serve (default: the --store store)
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        /// Address and port to listen on; use the LAN address to serve other machines
        #[arg(long, value_name = "ADDR:PORT", default_value = "127.0.0.1:8417")]
        listen: String,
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
    /// Record a runtime requirement in the descriptor, such as ruby=3.3
    /// (repeatable; informational, never executed)
    #[arg(long, value_name = "KEY=VALUE", value_parser = parse_runtime)]
    runtime: Vec<(String, String)>,
}

fn parse_runtime(s: &str) -> Result<(String, String), String> {
    let (k, v) = s.split_once('=').ok_or("expected KEY=VALUE")?;
    if k.is_empty() || !k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.') {
        return Err("the key must be letters, digits, '_', '-' or '.'".into());
    }
    Ok((k.to_string(), v.to_string()))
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
    /// Pinned trust root (a root.json): its release keys and threshold decide, and
    /// rotations published in the bucket are followed
    #[arg(long, value_name = "FILE", conflicts_with_all = ["trusted_key", "threshold"])]
    trust_root: Option<PathBuf>,
    /// Distinct trusted keys that must sign
    #[arg(long, value_name = "N")]
    threshold: Option<usize>,
    /// Refuse a release statement issued longer ago than this, e.g. 30d
    #[arg(long, value_name = "DURATION", value_parser = parse_interval)]
    max_age: Option<Duration>,
    /// Keep accepted-release and root state here instead of in the store
    /// [env: WEBSNAP_STATE_DIR]
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
}

/// The release statement written with a bucket reference.
#[derive(Args)]
struct ReleaseArgs {
    /// Sign the reference's release statement with this secret key (repeatable; buckets)
    #[arg(long, value_name = "FILE")]
    sign: Vec<PathBuf>,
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
        !self.sign.is_empty() || self.expires.is_some() || !self.platform.is_empty() || self.min_receiver.is_some()
    }

    fn options(&self) -> Result<websnap_core::release::ReleaseOptions, Error> {
        Ok(websnap_core::release::ReleaseOptions {
            keys: self.sign.iter().map(|p| SecretKey::load(p).map(std::sync::Arc::new)).collect::<Result<_, _>>()?,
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

/// A role's keys and threshold on the command line.
#[derive(Args)]
struct RoleArgs {
    /// Public key (ed25519:<hex>, or a file) allowed to sign root documents (repeatable)
    #[arg(long, value_name = "KEY")]
    root_key: Vec<String>,
    /// Root keys that must sign a root document (default 1)
    #[arg(long, value_name = "N")]
    root_threshold: Option<u32>,
    /// Public key allowed to sign releases (repeatable)
    #[arg(long, value_name = "KEY")]
    release_key: Vec<String>,
    /// Release keys that must sign a release (default 1)
    #[arg(long, value_name = "N")]
    release_threshold: Option<u32>,
    /// The root expires after this long, e.g. 365d
    #[arg(long, value_name = "DURATION", value_parser = parse_interval)]
    expires: Option<Duration>,
}

#[derive(Subcommand)]
enum RootCommand {
    /// Write version 1 of a trust root (unsigned; sign it with `root sign`)
    Init {
        #[command(flatten)]
        roles: RoleArgs,
        #[arg(long, short, value_name = "FILE")]
        output: PathBuf,
    },
    /// Write the next version of a trust root; roles not given are kept
    /// (unsigned; a threshold of the current and of the new root keys sign it)
    Rotate {
        /// The current root
        current: PathBuf,
        #[command(flatten)]
        roles: RoleArgs,
        #[arg(long, short, value_name = "FILE")]
        output: PathBuf,
    },
    /// Add signatures to a trust root
    Sign {
        file: PathBuf,
        /// Secret root key (repeatable)
        #[arg(long, value_name = "FILE", required = true)]
        key: Vec<PathBuf>,
    },
    /// Check a trust root's signatures, and that it may follow --previous
    Verify {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        previous: Option<PathBuf>,
    },
    /// Publish a trust root to a bucket (roots/VERSION.root.json), where
    /// receivers that pinned an earlier version find it
    Publish {
        file: PathBuf,
        /// Bucket (s3://, gs://, azure://, oci://, file://)
        bucket: String,
        /// The root it replaces, when the bucket does not hold it
        #[arg(long, value_name = "FILE")]
        previous: Option<PathBuf>,
        /// Allow a plain http:// object storage endpoint (local development only)
        #[arg(long)]
        allow_http: bool,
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
    if cli.global.cancel_on_eof {
        signals::cancel_on_eof();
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

    /// Cancels as a signal would once standard input reaches its end.
    pub fn cancel_on_eof() {
        std::thread::spawn(|| {
            let mut sink = [0u8; 256];
            let mut stdin = std::io::stdin().lock();
            while matches!(std::io::Read::read(&mut stdin, &mut sink), Ok(n) if n > 0) {}
            RECEIVED.store(true, Ordering::SeqCst);
            for c in CONTROLS.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                c.cancel();
            }
        });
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
                policy(t)?.enforce_detached(&r.index.descriptor)?;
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
    p.threshold = t.threshold.unwrap_or(1);
    p.max_age = t.max_age.map(|d| d.as_secs());
    p.state_dir = t.state_dir.clone();
    if let Some(f) = &t.trust_root {
        p = p.with_root_file(f)?;
    }
    Ok(p)
}

/// The keys and threshold snapshot transfers (release roots, SSH) check.
fn receive_trust(t: &TrustArgs) -> Result<(Vec<PublicKey>, usize, bool), Error> {
    let p = policy(t)?;
    let p = match &p.root {
        Some(r) => p.under_root(r)?,
        None => p,
    };
    Ok((p.trusted, p.threshold, p.require_signature))
}

impl RoleArgs {
    fn role(
        keys: &[String],
        threshold: Option<u32>,
        keep: Option<&root::Role>,
        what: &str,
    ) -> Result<root::Role, Error> {
        if keys.is_empty() {
            return match keep {
                Some(r) if threshold.is_none() => Ok(r.clone()),
                Some(r) => Ok(root::Role { threshold: threshold.unwrap_or(1), ..r.clone() }),
                None => Err(Error::InvalidArgument(format!("pass at least one --{what}-key"))),
            };
        }
        let keys = keys.iter().map(|k| PublicKey::from_spec(k)).collect::<Result<Vec<_>, _>>()?;
        Ok(root::Role::new(&keys, threshold.unwrap_or(1)))
    }

    fn build(&self, version: u64, keep: Option<&root::Root>) -> Result<root::Root, Error> {
        let r = root::Root::new(
            version,
            self.expires.map(|d| websnap_core::release::now() + d.as_secs()),
            Self::role(&self.root_key, self.root_threshold, keep.map(|r| &r.roles.root), "root")?,
            Self::role(&self.release_key, self.release_threshold, keep.map(|r| &r.roles.release), "release")?,
        );
        r.validate()?;
        Ok(r)
    }
}

fn write_root(r: &root::Root, path: &Path) -> Result<(), Error> {
    std::fs::write(path, r.to_json()).map_err(|e| Error::Io { op: "write", path: path.into(), source: e })
}

fn emit_root(out: &Out, r: &root::Root, file: &Path, status: &str) {
    let signed = r.signatures.len();
    out.emit(
        json!({"file": file, "version": r.version, "expires": r.expires, "roles": r.roles, "signatures": signed, "status": status}),
        || {
            let role = |x: &root::Role| format!("{} of {} keys", x.threshold, x.keys.len());
            vec![
                ("Root", file.display().to_string()),
                ("Version", r.version.to_string()),
                ("Root role", role(&r.roles.root)),
                ("Release role", role(&r.roles.release)),
                ("Signatures", signed.to_string()),
                ("Status", status.to_string()),
            ]
        },
    );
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
            if !a.runtime.is_empty() {
                let mut d = store.get_descriptor(&snapshot)?;
                d.runtime = a.runtime.into_iter().collect();
                store.put_descriptor(&d)?;
            }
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
                (r.index.descriptor.clone(), r.manifest(&store)?)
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
                policy(&trust)?.enforce_detached(&r.index.descriptor)?;
                let m = r.manifest(&store)?;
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
        Command::Root(RootCommand::Init { roles, output }) => {
            let r = roles.build(1, None)?;
            write_root(&r, &output)?;
            emit_root(out, &r, &output, "unsigned: sign it with `websnap root sign`");
        }
        Command::Root(RootCommand::Rotate { current, roles, output }) => {
            let cur = root::Root::load(&current)?;
            let r = roles.build(cur.version + 1, Some(&cur))?;
            write_root(&r, &output)?;
            emit_root(out, &r, &output, "unsigned: the current and the new root keys sign it");
        }
        Command::Root(RootCommand::Sign { file, key }) => {
            let mut r = root::Root::load(&file)?;
            for k in &key {
                r.sign(&SecretKey::load(k)?)?;
            }
            write_root(&r, &file)?;
            let status = match r.verify_self() {
                Ok(()) => "signed by its root threshold".to_string(),
                Err(e) => e.to_string(),
            };
            emit_root(out, &r, &file, &status);
        }
        Command::Root(RootCommand::Verify { file, previous }) => {
            let r = root::Root::load(&file)?;
            match &previous {
                Some(p) => root::Root::load(p)?.verify_successor(&r)?,
                None => r.verify_self()?,
            }
            r.check_expiry(websnap_core::release::now())?;
            emit_root(out, &r, &file, if previous.is_some() { "valid successor" } else { "valid" });
        }
        Command::Root(RootCommand::Publish { file, bucket: dest, previous, allow_http }) => {
            let r = root::Root::load(&file)?;
            let previous = previous.as_deref().map(root::Root::load).transpose()?;
            let target = bucket::open(&dest, &websnap_core::http::HttpOptions::from_env(allow_http))?;
            with_retries(out, || bucket::publish_root(target.as_ref(), &r, previous.as_ref()))?;
            emit_root(out, &r, &file, &format!("published to {}", target.describe()));
        }
        Command::Cosign { bucket: dest, name, key, allow_http } => {
            let keys = key.iter().map(|k| SecretKey::load(k)).collect::<Result<Vec<_>, _>>()?;
            let target = bucket::open(&dest, &websnap_core::http::HttpOptions::from_env(allow_http))?;
            let r = with_retries(out, || bucket::cosign(target.as_ref(), &name, &keys.iter().collect::<Vec<_>>()))?;
            out.emit(json!(r), || {
                vec![
                    ("Channel", r.channel.clone()),
                    ("Release", r.sequence.to_string()),
                    ("Signatures", r.signatures.len().to_string()),
                ]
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
        Command::Pull { source, snapshot, trust, peer, allow_http }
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
            let source = websnap_core::peer::with_peers(source, &peer, allow_http)?;
            let policy = policy(&trust)?;
            let r = with_retries(out, || {
                bucket::fetch(&store, source.as_ref(), &key, expected.as_deref(), name.as_deref(), &policy)
            })?;
            emit_sync(out, &r);
        }
        Command::Pull { peer, .. } if !peer.is_empty() => {
            return Err(Error::InvalidArgument("--peer applies to buckets and descriptor URLs".into()));
        }
        Command::Pull { source, snapshot, trust, allow_http, .. }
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
            let (trusted_keys, threshold, require_signature) = receive_trust(&trust)?;
            let opts = ReceiveOptions { trusted_keys, threshold, require_signature, ..Default::default() };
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
            peer,
            allow_http,
            mesh,
        } => {
            let mode = match (every, dry_run) {
                (_, true) => SyncMode::DryRun,
                (Some(i), _) => SyncMode::Every(i),
                (None, false) => SyncMode::Once,
            };
            let hooks = load_hooks(hooks.as_deref())?;
            let sync = SyncArgs { keep: keep_releases, hooks, retry_quarantined, allow_http, peers: peer, mesh };
            run_sync(g, out, &source, snapshot, &root, mode, sync, &trust)?;
        }
        Command::Mesh(cmd) => mesh::run(g, out, cmd)?,
        Command::Distribute(a) => mesh::distribute(g, out, a)?,
        Command::Share { root, listen } => {
            let dir = match &root {
                Some(r) => r.join("store"),
                None => store_dir(g),
            };
            if !dir.join("objects").is_dir() {
                return Err(Error::InvalidArgument(format!("{} is not a store", dir.display())));
            }
            let listener = std::net::TcpListener::bind(&listen)
                .map_err(|e| Error::Transport(format!("cannot listen on {listen}: {e}")))?;
            let addr = listener.local_addr().map_err(|e| Error::Transport(e.to_string()))?;
            out.emit(json!({"listening": addr.to_string(), "store": dir}), || {
                vec![("Serving", dir.display().to_string()), ("Peer URL", format!("http://{addr}"))]
            });
            let opts = store_opts(g, true);
            let control = opts.control.clone();
            let open = || Store::open_with(&dir, Access::Shared, opts.clone());
            match websnap_core::peer::serve(&open, listener, &control) {
                Err(e) if e.kind() == ErrorKind::Cancelled => {}
                r => r?,
            }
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
            let (trusted_keys, threshold, require_signature) = receive_trust(&trust)?;
            let opts = ReceiveOptions {
                release_root: Some(root.clone()),
                keep_releases: Some(keep_releases),
                hooks,
                trusted_keys,
                require_signature,
                threshold,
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
    peers: Vec<String>,
    mesh: Box<mesh::MeshArgs>,
}

/// What a sync reports about where its bytes came from.
enum Sent {
    Peers(u64, u64),
    Mesh(websnap_core::mesh::MeshStats),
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
    let SyncArgs { keep, hooks, retry_quarantined, allow_http, peers, mesh: mesh_args } = sync;
    let http = websnap_core::http::HttpOptions::from_env(allow_http);
    let (origin, key, expected, name) = if let Some(spec) = source.strip_prefix("mesh://") {
        let snap = snapshot.ok_or_else(|| {
            Error::InvalidArgument("syncing from a mesh node needs the snapshot identity (b3:...)".into())
        })?;
        let key = bucket::descriptor_key(&snap)?;
        if !key.starts_with("snapshots/") {
            return Err(Error::InvalidArgument("a mesh node is synced from by snapshot identity (b3:...)".into()));
        }
        (mesh::SyncOrigin::Node(spec.to_string()), key, None, None)
    } else if bucket::is_bucket(source) {
        let spec = snapshot.ok_or_else(|| {
            Error::InvalidArgument("syncing from a bucket needs a reference name or snapshot identity".into())
        })?;
        let key = bucket::descriptor_key(&spec)?;
        let name = key.starts_with("refs/").then(|| spec.clone());
        (mesh::SyncOrigin::Bucket(bucket::open(source, &http)?), key, None, name)
    } else if bucket::is_descriptor_url(source) {
        let (b, key) = bucket::open_descriptor_url(source, &http)?;
        let name = key.strip_prefix("refs/").and_then(|k| k.strip_suffix(".snap.json")).map(String::from);
        (mesh::SyncOrigin::Bucket(b), key, snapshot, name)
    } else {
        return Err(Error::InvalidArgument(
            "sync follows a bucket (s3://, gs://, azure://, oci://, file://), a descriptor URL (https://.../refs/NAME.snap.json) or a mesh node (mesh://NAME@HOST:PORT)"
                .into(),
        ));
    };
    if !peers.is_empty() && (mesh::is_node(source) || mesh_args.mesh_group.is_some()) {
        return Err(Error::InvalidArgument("--peer and the mesh options cannot be combined".into()));
    }
    let release = (key.as_str(), expected, name);
    let rest = (keep, hooks, retry_quarantined);
    let signed = !trust.trusted_key.is_empty() || trust.require_signature || trust.trust_root.is_some();
    match mesh::mesh_bucket(origin, &mesh_args, signed)? {
        Ok(m) => run_sync_through(g, out, &m, None, Some(&m), release, root, mode, rest, trust),
        Err(target) if peers.is_empty() => {
            run_sync_through(g, out, target.as_ref(), None, None, release, root, mode, rest, trust)
        }
        Err(target) => {
            let p = websnap_core::peer::PeerBucket::new(target, &peers, allow_http)?;
            run_sync_through(g, out, &p, Some(&p), None, release, root, mode, rest, trust)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_sync_through(
    g: &Global,
    out: &Out,
    target: &dyn bucket::Bucket,
    peered: Option<&websnap_core::peer::PeerBucket>,
    meshed: Option<&websnap_core::mesh::MeshBucket>,
    (key, expected, name): (&str, Option<String>, Option<String>),
    root: &Path,
    mode: SyncMode,
    (keep, hooks, retry_quarantined): (usize, Option<std::sync::Arc<Hooks>>, bool),
    trust: &TrustArgs,
) -> Result<(), Error> {
    let key = key.to_string();
    let mut last_mesh = websnap_core::mesh::MeshStats::default();
    let mut sent_since = |last: &mut (u64, u64)| -> Option<Sent> {
        if let Some(m) = meshed {
            let now = m.stats();
            let d = mesh::stats_since(&now, &last_mesh);
            last_mesh = now;
            return Some(Sent::Mesh(d));
        }
        peered.map(|p| {
            let now = (p.peer_bytes(), p.origin_bytes());
            let d = (now.0 - last.0, now.1 - last.1);
            *last = now;
            Sent::Peers(d.0, d.1)
        })
    };
    let mut last_sent = (0, 0);
    let check = &policy(trust)?;
    if let SyncMode::DryRun = mode {
        let rr = ReleaseRoot::new(root);
        let u = with_retries(out, || bucket::check_release(&rr, target, &key, expected.as_deref(), check))?;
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
        let u = bucket::update_release(&rr, &store, target, &key, expected.as_deref(), name.as_deref(), check)?;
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
        emit_update(out, &u, sent_since(&mut last_sent));
        return Ok(());
    };
    // The same failure (a quarantined release, an unreachable bucket) is
    // reported once, not at every interval.
    let mut last_error = None;
    loop {
        match with_retries(out, step) {
            Ok(u) => {
                last_error = None;
                let sent = sent_since(&mut last_sent);
                if u.changed {
                    emit_update(out, &u, sent)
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

/// `sent` is where the fetched bytes came from, when peers or the mesh
/// were used.
fn emit_update(out: &Out, u: &bucket::ReleaseUpdate, sent: Option<Sent>) {
    let mut v = json!(u);
    if let Some(o) = v.as_object_mut() {
        match &sent {
            Some(Sent::Peers(peer, origin)) => {
                o.insert("peer_bytes".into(), json!(peer));
                o.insert("origin_bytes".into(), json!(origin));
            }
            Some(Sent::Mesh(m)) => {
                o.insert("peer_bytes".into(), json!(m.peer_bytes));
                o.insert("origin_bytes".into(), json!(m.origin_bytes));
                o.insert("mesh".into(), json!(m));
            }
            None => {}
        }
    }
    out.emit(v, || {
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
        match &sent {
            Some(Sent::Peers(peer, origin)) => {
                rows.push(("From peers", bytes(*peer)));
                rows.push(("From the source", bytes(*origin)));
            }
            Some(Sent::Mesh(m)) => rows.extend(mesh::mesh_rows(m)),
            None => {}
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
