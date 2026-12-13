//! `websnap mesh ...`, `websnap distribute` and the mesh options of `sync`.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand};
use serde_json::json;
use websnap_core::bucket::{self, Bucket};
use websnap_core::mesh::fleet::{self, Fleet, NodeResult, Source};
use websnap_core::mesh::issue::CaDir;
use websnap_core::mesh::tls::Credentials;
use websnap_core::mesh::{self, MeshBucket, MeshOptions, MeshStats, Neighbour, Origin, Peer, Role, ServeOptions};
use websnap_core::store::Access;
use websnap_core::{Error, ErrorKind, Store};

use crate::output::{Out, bytes, printable};
use crate::{Global, signals, store_dir, store_opts};

/// Mesh options of `websnap sync`.
#[derive(Args, Default)]
pub struct MeshArgs {
    /// Fetch through the mesh as a member of this group: objects come from
    /// --mesh-seed and --mesh-peer nodes as well as the source, and this
    /// node's `websnap mesh serve` shares them as they arrive
    #[arg(long, value_name = "GROUP")]
    pub mesh_group: Option<String>,
    /// This node's mesh credentials directory (ca.pem, node.pem, node.key, optional crl.pem)
    #[arg(long, value_name = "DIR")]
    pub mesh_credentials: Option<PathBuf>,
    /// A seed of the group (repeatable)
    #[arg(long, value_name = "NAME@HOST:PORT[/REGION]")]
    pub mesh_seed: Vec<String>,
    /// Another node of the group (repeatable)
    #[arg(long, value_name = "NAME@HOST:PORT[/REGION]")]
    pub mesh_peer: Vec<String>,
    /// seed: fetch from the source what no neighbour has; peer: use the source only as a fallback
    #[arg(long, value_name = "ROLE", default_value = "peer", value_parser = ["seed", "peer"])]
    pub mesh_role: String,
    /// balanced, fastest, lowest-origin or lowest-bandwidth
    #[arg(long, value_name = "STRATEGY", default_value = "balanced")]
    pub mesh_strategy: String,
    /// This node's region
    #[arg(long, value_name = "REGION")]
    pub mesh_region: Option<String>,
    /// Seconds without progress from neighbours before falling back to the source
    #[arg(long, value_name = "SECS", default_value_t = 10)]
    pub mesh_stall: u64,
    /// Neighbours used at once (seeds always included)
    #[arg(long, value_name = "N", default_value_t = 16)]
    pub mesh_max_peers: usize,
    /// Never fetch objects from the source as a peer; fail if neighbours cannot provide them
    #[arg(long)]
    pub no_origin_fallback: bool,
    /// Use only neighbours in this node's region
    #[arg(long)]
    pub no_cross_region: bool,
}

/// The source of a `sync`: a bucket, or a mesh node (`mesh://`).
pub enum SyncOrigin {
    Bucket(Box<dyn Bucket>),
    Node(String),
}

/// Whether `source` names a mesh node.
pub fn is_node(source: &str) -> bool {
    source.starts_with("mesh://")
}

/// The bucket a sync reads through: the mesh when a group or a node
/// source was given, else `None`.
pub fn mesh_bucket(origin: SyncOrigin, a: &MeshArgs) -> Result<Result<MeshBucket, Box<dyn Bucket>>, Error> {
    let node = matches!(origin, SyncOrigin::Node(_));
    if a.mesh_group.is_none() {
        if !a.mesh_seed.is_empty() || !a.mesh_peer.is_empty() {
            return Err(Error::InvalidArgument("--mesh-seed and --mesh-peer need --mesh-group".into()));
        }
        if !node {
            return match origin {
                SyncOrigin::Bucket(b) => Ok(Err(b)),
                SyncOrigin::Node(_) => unreachable!(),
            };
        }
    }
    let dir =
        a.mesh_credentials.clone().ok_or_else(|| Error::InvalidArgument("the mesh needs --mesh-credentials".into()))?;
    let creds = Arc::new(Credentials::load(dir)?);
    let origin = match origin {
        SyncOrigin::Bucket(b) => Origin::Bucket(b),
        SyncOrigin::Node(spec) => {
            let (name, addr, region) = fleet::parse_peer_spec(&spec)?;
            Origin::Node(Arc::new(Peer::new(&name, &addr, creds.clone())?), region)
        }
    };
    let mut neighbours = Vec::new();
    for (specs, seed) in [(&a.mesh_seed, true), (&a.mesh_peer, false)] {
        for s in specs {
            let (name, addr, region) = fleet::parse_peer_spec(s)?;
            neighbours.push(Neighbour { peer: Arc::new(Peer::new(&name, &addr, creds.clone())?), region, seed });
        }
    }
    let role = match (a.mesh_group.is_some(), a.mesh_role.as_str()) {
        // Straight from a node, outside any group: the node is the source.
        (false, _) | (_, "seed") => Role::Seed,
        _ => Role::Peer,
    };
    if let Some(g) = &a.mesh_group {
        mesh::validate_group(g)?;
    }
    let opts = MeshOptions {
        role,
        strategy: a.mesh_strategy.parse()?,
        origin_fallback: !a.no_origin_fallback,
        stall: Duration::from_secs(a.mesh_stall.max(1)),
        max_peers: a.mesh_max_peers.max(1),
        region: a.mesh_region.clone(),
        cross_region: !a.no_cross_region,
        admit_to: a.mesh_group.clone(),
        ..Default::default()
    };
    Ok(Ok(MeshBucket::new(origin, neighbours, opts)))
}

/// The difference between two readings of a mesh's totals.
pub fn stats_since(now: &MeshStats, last: &MeshStats) -> MeshStats {
    let mut d = now.clone();
    d.origin_bytes -= last.origin_bytes.min(d.origin_bytes);
    d.peer_bytes -= last.peer_bytes.min(d.peer_bytes);
    d.cross_region_bytes -= last.cross_region_bytes.min(d.cross_region_bytes);
    d.reassigned -= last.reassigned.min(d.reassigned);
    d.verification_failures -= last.verification_failures.min(d.verification_failures);
    for (s, l) in d.sources.iter_mut().zip(&last.sources) {
        s.bytes -= l.bytes.min(s.bytes);
        s.objects -= l.objects.min(s.objects);
        s.requests -= l.requests.min(s.requests);
        s.failures -= l.failures.min(s.failures);
        s.corrupt -= l.corrupt.min(s.corrupt);
    }
    d
}

pub fn mesh_rows(m: &MeshStats) -> Vec<(&'static str, String)> {
    let mut rows = vec![
        ("From the source", bytes(m.origin_bytes)),
        ("From the mesh", bytes(m.peer_bytes)),
        ("Across regions", bytes(m.cross_region_bytes)),
    ];
    if m.reassigned > 0 {
        rows.push(("Reassigned", format!("{} objects", m.reassigned)));
    }
    if m.verification_failures > 0 {
        rows.push(("Rejected", format!("{} objects that failed verification", m.verification_failures)));
    }
    rows
}

#[derive(Subcommand)]
pub enum MeshCommand {
    /// Serve this node's admitted snapshots to the other nodes of a group
    ///
    /// Only nodes holding a certificate from the group's CA can connect
    /// (mutual TLS), and only snapshots admitted to the group (by `sync
    /// --mesh-group`, `distribute` or `mesh admit`) are served. Runs in the
    /// foreground until SIGTERM or Ctrl-C; run it under your service manager.
    Serve {
        /// Group to serve
        #[arg(long, value_name = "GROUP")]
        group: String,
        /// This node's name, as in its certificate
        #[arg(long, value_name = "NAME")]
        name: String,
        /// Address and port to listen on; use the LAN address to serve other machines
        #[arg(long, value_name = "ADDR:PORT", default_value = "127.0.0.1:8418")]
        listen: String,
        /// Credentials directory (ca.pem, node.pem, node.key, optional crl.pem)
        #[arg(long, value_name = "DIR")]
        credentials: PathBuf,
        /// Release root whose store to serve (default: the --store store)
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
        /// Connections served at once; more are turned away
        #[arg(long, value_name = "N", default_value_t = 64)]
        max_connections: usize,
        /// Upload limit in bytes per second, across connections
        #[arg(long, value_name = "BYTES")]
        max_upload_rate: Option<u64>,
    },
    /// Admit a snapshot in the store to a group, so `mesh serve` shares it
    Admit {
        snapshot: String,
        #[arg(long, value_name = "GROUP")]
        group: String,
        /// Release root whose store holds the snapshot (default: the --store store)
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
    },
    /// Stop sharing a snapshot with a group
    Withdraw {
        snapshot: String,
        #[arg(long, value_name = "GROUP")]
        group: String,
        #[arg(long, value_name = "DIR")]
        root: Option<PathBuf>,
    },
    /// Ask nodes what they serve (a fleet file's nodes, not its origin)
    Status {
        /// Fleet file whose nodes to ask
        #[arg(long, value_name = "FILE", required_unless_present = "node")]
        fleet: Option<PathBuf>,
        /// A node to ask (repeatable)
        #[arg(long, value_name = "NAME@HOST:PORT")]
        node: Vec<String>,
        /// Credentials to connect with (default: the fleet file's)
        #[arg(long, value_name = "DIR")]
        credentials: Option<PathBuf>,
    },
    /// Create a certificate authority for a group in a directory
    Ca {
        #[arg(long, value_name = "GROUP")]
        group: String,
        /// Directory to create it in; keep it off the nodes
        #[arg(long, value_name = "DIR")]
        dir: PathBuf,
        #[arg(long, value_name = "DAYS", default_value_t = 3650)]
        days: u32,
    },
    /// Issue a node's credentials directory from a certificate authority
    Issue {
        /// Node name (a DNS name)
        name: String,
        #[arg(long, value_name = "DIR")]
        ca: PathBuf,
        /// Credentials directory to write
        #[arg(long, value_name = "DIR")]
        output: PathBuf,
        #[arg(long, value_name = "DAYS", default_value_t = 90)]
        days: u32,
    },
    /// Revoke a node's certificates and write a new revocation list
    ///
    /// Copy the CA directory's crl.pem into each node's credentials
    /// directory; servers and clients pick it up without a restart.
    Revoke {
        /// Node name or certificate serial number
        node: String,
        #[arg(long, value_name = "DIR")]
        ca: PathBuf,
        /// Validity of the revocation list; write it again before it ends
        #[arg(long, value_name = "DAYS", default_value_t = 30)]
        days: u32,
    },
}

/// `websnap distribute`.
#[derive(Args)]
pub struct DistributeArgs {
    /// Snapshot in the local store (identity, prefix or reference name)
    snapshot: String,
    /// Fleet file (TOML)
    #[arg(long, value_name = "FILE")]
    fleet: PathBuf,
    /// Publish the snapshot to this bucket and have nodes fetch from it,
    /// instead of serving it from this machine as the fleet's [origin] node
    #[arg(long, value_name = "BUCKET")]
    origin: Option<String>,
    /// Every node fetches from the source on its own, without the mesh
    #[arg(long)]
    direct: bool,
    /// This machine's credentials, as the [origin] node (with --origin, unused)
    #[arg(long, value_name = "DIR")]
    credentials: Option<PathBuf>,
    /// Address to serve the snapshot on as the [origin] node (default: its address)
    #[arg(long, value_name = "ADDR:PORT")]
    listen: Option<String>,
    /// Nodes updated at once (default: the fleet file's)
    #[arg(long, value_name = "N")]
    parallel: Option<usize>,
    /// Allow a plain http:// bucket URL (local development only)
    #[arg(long)]
    allow_http: bool,
}

fn store_of(g: &Global, root: &Option<PathBuf>) -> PathBuf {
    match root {
        Some(r) => r.join("store"),
        None => store_dir(g),
    }
}

pub fn run(g: &Global, out: &Out, cmd: MeshCommand) -> Result<(), Error> {
    match cmd {
        MeshCommand::Serve { group, name, listen, credentials, root, max_connections, max_upload_rate } => {
            mesh::validate_group(&group)?;
            let dir = store_of(g, &root);
            // A node that has not received anything yet serves an empty store.
            std::fs::create_dir_all(&dir).map_err(|e| Error::Io {
                op: "create directory",
                path: dir.clone(),
                source: e,
            })?;
            let creds = Credentials::load(&credentials)?;
            let listener = std::net::TcpListener::bind(&listen)
                .map_err(|e| Error::Transport(format!("cannot listen on {listen}: {e}")))?;
            let addr = listener.local_addr().map_err(|e| Error::Transport(e.to_string()))?;
            out.emit(json!({"listening": addr.to_string(), "group": group, "node": name, "store": dir}), || {
                vec![("Serving", format!("group {group} as {name}")), ("Listening", addr.to_string())]
            });
            let opts = store_opts(g, true);
            let control = opts.control.clone();
            let open = || Store::open_with(&dir, Access::Shared, opts.clone());
            let serve = ServeOptions {
                max_connections: max_connections.max(1),
                max_upload_rate,
                ..ServeOptions::new(&group, &name)
            };
            let stats = mesh::ServerStats::default();
            match mesh::serve(&open, &creds, listener, &serve, &stats, &control) {
                Err(e) if e.kind() == ErrorKind::Cancelled => {}
                r => r?,
            }
            let s = stats.snapshot();
            out.emit(json!({"stopped": true, "stats": s}), || {
                vec![
                    ("Sent", format!("{} in {} objects", bytes(s.sent_bytes), s.objects_sent)),
                    ("Requests", s.requests.to_string()),
                    ("Refused", format!("{} handshakes, {} busy", s.rejected, s.turned_away)),
                ]
            });
        }
        MeshCommand::Admit { snapshot, group, root } => {
            let store = Store::open_with(store_of(g, &root), Access::Shared, store_opts(g, true))?;
            let id = store.resolve(&snapshot)?;
            let desc = store.get_descriptor(&id)?;
            if !store.has_manifest(&desc.manifest) {
                return Err(Error::InvalidArgument(format!("the store does not hold snapshot {id}'s content")));
            }
            mesh::admit(&store, &group, &desc)?;
            out.emit(json!({"admitted": id, "group": group}), || vec![("Admitted", format!("{id} to {group}"))]);
        }
        MeshCommand::Withdraw { snapshot, group, root } => {
            let store = Store::open_with(store_of(g, &root), Access::Shared, store_opts(g, true))?;
            let id = store.resolve(&snapshot)?;
            mesh::withdraw(&store, &group, &id)?;
            out.emit(json!({"withdrawn": id, "group": group}), || vec![("Withdrawn", format!("{id} from {group}"))]);
        }
        MeshCommand::Status { fleet, node, credentials } => {
            let fleet = fleet.as_deref().map(Fleet::load).transpose()?;
            let mut specs: Vec<(String, String)> = Vec::new();
            // The [origin] node serves only while `distribute` runs.
            if let Some(f) = &fleet {
                specs.extend(f.nodes.iter().map(|n| (n.name.clone(), n.address.clone())));
            }
            for s in &node {
                let (name, addr, _) = fleet::parse_peer_spec(s)?;
                specs.push((name, addr));
            }
            let dir = credentials
                .or_else(|| fleet.as_ref().map(|f| PathBuf::from(&f.distribution.credentials)))
                .ok_or_else(|| Error::InvalidArgument("pass --credentials".into()))?;
            let creds = Arc::new(Credentials::load(dir)?);
            let results: Vec<serde_json::Value> = std::thread::scope(|s| {
                let handles: Vec<_> = specs
                    .iter()
                    .map(|(name, addr)| {
                        let creds = creds.clone();
                        s.spawn(move || match Peer::new(name, addr, creds).and_then(|p| p.info()) {
                            Ok(i) => json!({"node": name, "address": addr, "ok": true, "group": i.group,
                                "version": i.version, "snapshots": i.snapshots, "stats": i.stats}),
                            Err(e) => json!({"node": name, "address": addr, "ok": false, "error": e.to_string()}),
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap_or_else(|_| json!({"ok": false}))).collect()
            });
            let down = results.iter().filter(|r| r["ok"] != true).count();
            if out.json {
                println!("{}", json!({"nodes": results, "reachable": results.len() - down, "unreachable": down}));
            } else if !out.quiet {
                for r in &results {
                    let name = r["node"].as_str().unwrap_or("");
                    if r["ok"] == true {
                        let snaps = r["snapshots"].as_array().map(|a| a.len()).unwrap_or(0);
                        let latest =
                            r["snapshots"][0]["snapshot"].as_str().map(|s| s.chars().take(15).collect::<String>());
                        println!(
                            "{:<24} ok    {} admitted{}  sent {}  {} active",
                            printable(name),
                            snaps,
                            latest.map(|l| format!(" (latest {l})")).unwrap_or_default(),
                            bytes(r["stats"]["sent_bytes"].as_u64().unwrap_or(0)),
                            r["stats"]["active"].as_u64().unwrap_or(0),
                        );
                    } else {
                        println!("{:<24} DOWN  {}", printable(name), printable(r["error"].as_str().unwrap_or("")));
                    }
                }
            }
            if down > 0 {
                return Err(Error::Transport(format!("{down} of {} nodes unreachable", results.len())));
            }
        }
        MeshCommand::Ca { group, dir, days } => {
            CaDir::create(&dir, &group, days)?;
            out.emit(json!({"ca": dir, "group": group}), || {
                vec![("Certificate authority", dir.display().to_string()), ("Group", group.clone())]
            });
        }
        MeshCommand::Issue { name, ca, output, days } => {
            let node = CaDir::open(&ca)?.issue(&name, days, &output)?;
            out.emit(json!({"node": name, "serial": node.serial, "credentials": output}), || {
                vec![
                    ("Issued", name.clone()),
                    ("Serial", node.serial.clone()),
                    ("Credentials", output.display().to_string()),
                ]
            });
        }
        MeshCommand::Revoke { node, ca, days } => {
            let crl = CaDir::open(&ca)?.revoke(&node, days)?;
            out.emit(json!({"revoked": node, "crl": crl}), || {
                vec![
                    ("Revoked", node.clone()),
                    ("Revocation list", format!("{} (copy to each node as crl.pem)", crl.display())),
                ]
            });
        }
    }
    Ok(())
}

pub fn distribute(g: &Global, out: &Out, a: DistributeArgs) -> Result<(), Error> {
    let mut fleet = Fleet::load(&a.fleet)?;
    if a.direct {
        fleet.distribution.mesh = false;
    }
    if let Some(p) = a.parallel {
        fleet.distribution.parallel = p.max(1);
    }
    let opts = store_opts(g, true);
    let control = opts.control.clone();
    let store = Store::open_with(store_dir(g), Access::Shared, opts)?;
    let id = store.resolve(&a.snapshot)?;
    let desc = store.get_descriptor(&id)?;
    let runner = fleet::ssh_runner(websnap_core::ssh::SshOptions::default());
    let progress = |r: &NodeResult| {
        if out.json || out.quiet {
            return;
        }
        if r.ok {
            println!(
                "  ok    {:<24} {:<6} {} from the source, {} from the mesh, {} reused, {:.1} s",
                printable(&r.name),
                r.role,
                bytes(r.origin_bytes),
                bytes(r.peer_bytes),
                bytes(r.reused_bytes),
                r.elapsed_ms as f64 / 1000.0
            );
        } else {
            println!("  FAIL  {:<24} {}", printable(&r.name), printable(r.error.as_deref().unwrap_or("")));
        }
    };
    let report = if let Some(dest) = &a.origin {
        if !bucket::is_bucket(dest) {
            return Err(Error::InvalidArgument(
                "--origin takes a bucket (s3://, gs://, azure://, oci://, file://)".into(),
            ));
        }
        let target = bucket::open(dest, &websnap_core::http::HttpOptions::from_env(a.allow_http))?;
        out.note(&format!("Publishing {id} to {dest}"));
        crate::with_retries(out, || bucket::publish(&store, target.as_ref(), &id, None, &Default::default()))?;
        drop(store);
        fleet::distribute(&fleet, &id, &Source::Bucket(dest.clone()), &runner, &control, &progress)?
    } else {
        let origin = fleet.origin.clone().ok_or_else(|| {
            Error::InvalidArgument("pass --origin BUCKET, or add an [origin] node to the fleet file".into())
        })?;
        let creds = Credentials::load(
            a.credentials
                .clone()
                .ok_or_else(|| Error::InvalidArgument("serving as the [origin] node needs --credentials".into()))?,
        )?;
        let group = fleet.group().to_string();
        if !store.has_manifest(&desc.manifest) {
            return Err(Error::InvalidArgument(format!("the store does not hold snapshot {id}'s content")));
        }
        mesh::admit(&store, &group, &desc)?;
        drop(store);
        let listen = a.listen.clone().unwrap_or_else(|| origin.address.clone());
        let listener = std::net::TcpListener::bind(&listen)
            .map_err(|e| Error::Transport(format!("cannot listen on {listen}: {e}")))?;
        out.note(&format!("Serving {id} as {} on {listen}", origin.name));
        let serve_opts = ServeOptions::new(&group, &origin.name);
        let stats = mesh::ServerStats::default();
        let server_control = signals::control();
        let dir = store_dir(g);
        let sopts = store_opts(g, true);
        let open = || Store::open_with(&dir, Access::Shared, sopts.clone());
        std::thread::scope(|s| {
            let server = s.spawn(|| mesh::serve(&open, &creds, listener, &serve_opts, &stats, &server_control));
            let r = fleet::distribute(&fleet, &id, &Source::OriginNode, &runner, &control, &progress);
            server_control.cancel();
            match server.join() {
                Ok(Err(e)) if e.kind() != ErrorKind::Cancelled && r.is_ok() => Err(e),
                _ => r,
            }
        })?
    };
    out.emit(json!(report), || {
        let mut rows = vec![
            ("Snapshot", report.snapshot.clone()),
            ("Nodes", format!("{} of {} updated", report.completed, report.nodes)),
            ("Mode", if report.mesh { format!("mesh, seeds {}", report.seeds.join(", ")) } else { "direct".into() }),
            ("From the source", bytes(report.origin_bytes)),
            ("From the mesh", bytes(report.peer_bytes)),
            ("Across regions", bytes(report.cross_region_bytes)),
            ("Content reused", bytes(report.reused_bytes)),
            ("Elapsed", format!("{:.1} s", report.elapsed_ms as f64 / 1000.0)),
        ];
        if report.verification_failures > 0 {
            rows.push(("Rejected", format!("{} objects that failed verification", report.verification_failures)));
        }
        rows
    });
    if report.failed > 0 {
        return Err(Error::Transport(format!("{} of {} nodes were not updated", report.failed, report.nodes)));
    }
    Ok(())
}
