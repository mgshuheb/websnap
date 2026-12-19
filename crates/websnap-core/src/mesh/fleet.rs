//! Fleet distribution: one snapshot to many machines, directly or through
//! the mesh.
//!
//! A fleet file (TOML) names the group and its nodes:
//!
//! ```toml
//! [fleet]
//! name = "production"            # the mesh group
//!
//! [distribution]
//! strategy = "balanced"          # balanced, fastest, lowest-origin, lowest-bandwidth
//! mesh = true
//! origin_fallback = true
//! max_concurrent_peers = 16      # neighbours per node
//! seeds = 2                      # chosen automatically unless nodes say seed = true
//! root = "/srv/app"              # release root on the nodes
//! credentials = "/etc/websnap/mesh"  # credentials directory on the nodes
//!
//! [origin]                       # optional: the distributing machine serves
//! name = "deploy-01"
//! address = "10.0.0.2:7443"
//!
//! [[nodes]]
//! name = "server-01"             # the DNS name in its certificate
//! address = "10.0.0.11:7443"     # where its mesh server listens
//! ssh = "deploy@10.0.0.11"       # how to run websnap there (default: the address's host)
//! region = "us-east"
//! seed_eligible = true
//! ```
//!
//! Credentials are never in the fleet file: each machine has its own
//! credentials directory ([`super::tls`]).
//!
//! [`plan`] chooses seeds (one per region in turn, among eligible nodes)
//! and, for each node, a bounded set of neighbours: the seeds, then nodes
//! in the same region, then others, in an order that differs per node so
//! load spreads. [`distribute`] then runs `websnap sync` on every node at
//! once over SSH; seeds bring content from the origin and the others take
//! it from their neighbours as it arrives. Each node reports what it
//! received and from where, and the report adds those measurements up.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::source::{Role, Strategy};
use crate::control::Control;
use crate::{Error, ObjectId, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fleet {
    pub fleet: FleetName,
    #[serde(default)]
    pub distribution: Distribution,
    pub origin: Option<OriginNode>,
    #[serde(default)]
    pub nodes: Vec<Node>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetName {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Distribution {
    pub strategy: Strategy,
    pub mesh: bool,
    pub origin_fallback: bool,
    pub max_concurrent_peers: usize,
    pub seeds: usize,
    pub cross_region: bool,
    pub stall_secs: u64,
    /// Release root on the nodes, unless a node names its own.
    pub root: Option<String>,
    /// Credentials directory on the nodes.
    pub credentials: String,
    /// Nodes worked on at once.
    pub parallel: usize,
    /// Times a node that failed is tried again, with origin fallback.
    pub retries: u32,
}

impl Default for Distribution {
    fn default() -> Self {
        Distribution {
            strategy: Strategy::Balanced,
            mesh: true,
            origin_fallback: true,
            max_concurrent_peers: 16,
            seeds: 2,
            cross_region: true,
            stall_secs: 10,
            root: None,
            credentials: "/etc/websnap/mesh".into(),
            parallel: 64,
            retries: 1,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginNode {
    pub name: String,
    pub address: String,
    pub region: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Node {
    pub name: String,
    pub address: String,
    pub ssh: Option<String>,
    pub root: Option<String>,
    /// The node's credentials directory, if not `distribution.credentials`.
    pub credentials: Option<String>,
    pub region: Option<String>,
    #[serde(default)]
    pub seed_eligible: bool,
    #[serde(default)]
    pub seed: bool,
}

fn dns_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn label(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl Fleet {
    pub fn parse(text: &str) -> Result<Fleet> {
        let f: Fleet = toml::from_str(text).map_err(|e| {
            // One line: where, then what (toml's own text draws the line).
            let message = e.message().trim().replace('\n', " ");
            Error::InvalidArgument(match e.span() {
                Some(s) => {
                    format!("fleet file, line {}: {message}", text[..s.start.min(text.len())].matches('\n').count() + 1)
                }
                None => format!("fleet file: {message}"),
            })
        })?;
        f.validate()?;
        Ok(f)
    }

    pub fn load(path: &std::path::Path) -> Result<Fleet> {
        let text = std::fs::read_to_string(path).map_err(Error::io("read", path))?;
        Fleet::parse(&text).map_err(|e| match e {
            Error::InvalidArgument(m) => Error::InvalidArgument(format!("{}: {m}", path.display())),
            e => e,
        })
    }

    pub fn group(&self) -> &str {
        &self.fleet.name
    }

    fn validate(&self) -> Result<()> {
        super::validate_group(&self.fleet.name)?;
        let bad = |m: String| Err(Error::InvalidArgument(format!("fleet file: {m}")));
        let mut names = HashSet::new();
        let mut addresses = HashSet::new();
        let origin = self.origin.iter().map(|o| (&o.name, &o.address, &o.region));
        for (name, address, region) in self.nodes.iter().map(|n| (&n.name, &n.address, &n.region)).chain(origin) {
            if !dns_name(name) {
                return bad(format!("node name {name:?} must be a DNS name (it is checked against its certificate)"));
            }
            if !names.insert(name.as_str()) {
                return bad(format!("node {name} appears twice"));
            }
            if address.rsplit_once(':').is_none_or(|(h, p)| !host(h) || p.parse::<u16>().is_err()) {
                return bad(format!("node {name}: address {address:?} must be HOST:PORT, or [IPV6]:PORT"));
            }
            if !addresses.insert(address.to_ascii_lowercase()) {
                return bad(format!("node {name}: address {address} is used by another node"));
            }
            if let Some(r) = region
                && !label(r)
            {
                return bad(format!("node {name}: region {r:?} may contain only letters, digits and . _ -"));
            }
        }
        let d = &self.distribution;
        if d.max_concurrent_peers == 0 || d.max_concurrent_peers > 63 {
            return bad("max_concurrent_peers must be 1 to 63".into());
        }
        if d.parallel == 0 {
            return bad("parallel must be at least 1".into());
        }
        if d.stall_secs == 0 {
            return bad("stall_secs must be at least 1".into());
        }
        Ok(())
    }

    /// The release root on `node`.
    pub fn root(&self, node: &Node) -> Result<String> {
        node.root
            .clone()
            .or_else(|| self.distribution.root.clone())
            .ok_or_else(|| Error::InvalidArgument(format!("node {}: no root (set distribution.root)", node.name)))
    }

    /// The SSH destination of `node`, `[user@]host[:port]`.
    pub fn ssh_target(&self, node: &Node, root: &str) -> Result<crate::ssh::SshTarget> {
        let dest = match &node.ssh {
            Some(s) => s.clone(),
            None => {
                node.address.rsplit_once(':').map(|(h, _)| h.trim_matches(['[', ']']).to_string()).unwrap_or_default()
            }
        };
        let (user, hostport) = match dest.rsplit_once('@') {
            Some((u, h)) => (Some(u), h.to_string()),
            None => (None, dest.clone()),
        };
        // A bare IPv6 address goes in brackets, as URLs need.
        let hostport = if hostport.matches(':').count() > 1 && !hostport.starts_with('[') {
            format!("[{hostport}]")
        } else {
            hostport
        };
        let url = match user {
            Some(u) => format!("ssh://{u}@{hostport}{}{root}", if root.starts_with('/') { "" } else { "/~/" }),
            None => format!("ssh://{hostport}{}{root}", if root.starts_with('/') { "" } else { "/~/" }),
        };
        crate::ssh::SshTarget::parse(&url)
    }
}

/// What each node does.
#[derive(Debug, Clone, Serialize)]
pub struct NodePlan {
    pub name: String,
    pub role: Role,
    /// Indices into the fleet's nodes.
    #[serde(skip)]
    pub neighbours: Vec<usize>,
    pub neighbour_names: Vec<String>,
}

fn mix(a: &str, b: &str) -> u64 {
    let h = blake3::hash(format!("{a}\0{b}").as_bytes());
    u64::from_le_bytes(h.as_bytes()[..8].try_into().expect("8 bytes"))
}

/// Chooses seeds and neighbours. `usable[i]` says whether node i can take
/// part (unreachable nodes are planned for but chosen as nobody's
/// neighbour or seed). Deterministic for a given fleet.
pub fn plan(fleet: &Fleet, usable: &[bool]) -> Vec<NodePlan> {
    let d = &fleet.distribution;
    let n = fleet.nodes.len();
    let ok = |i: usize| usable.get(i).copied().unwrap_or(true);
    let explicit: Vec<usize> = (0..n).filter(|&i| fleet.nodes[i].seed && ok(i)).collect();
    let seeds: Vec<usize> = if !explicit.is_empty() {
        explicit
    } else {
        let any_eligible = fleet.nodes.iter().any(|x| x.seed_eligible);
        let mut by_region: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for i in (0..n).filter(|&i| ok(i) && (!any_eligible || fleet.nodes[i].seed_eligible)) {
            by_region.entry(fleet.nodes[i].region.clone().unwrap_or_default()).or_default().push(i);
        }
        for v in by_region.values_mut() {
            v.sort_by_key(|&i| mix(fleet.group(), &fleet.nodes[i].name));
        }
        // One per region in turn; without cross-region sharing every
        // region needs a seed of its own.
        let want = if d.cross_region { d.seeds.max(1) } else { d.seeds.max(by_region.len()) };
        let mut chosen = Vec::new();
        let mut round = 0;
        while chosen.len() < want.min(by_region.values().map(Vec::len).sum()) {
            for v in by_region.values() {
                if let Some(&i) = v.get(round)
                    && chosen.len() < want
                {
                    chosen.push(i);
                }
            }
            round += 1;
        }
        chosen
    };
    let region = |i: usize| fleet.nodes[i].region.as_deref();
    (0..n)
        .map(|i| {
            let me = &fleet.nodes[i].name;
            let allowed = |j: usize| j != i && ok(j) && (d.cross_region || region(i) == region(j));
            let mut nb: Vec<usize> = seeds.iter().copied().filter(|&j| allowed(j)).collect();
            nb.sort_by_key(|&j| (region(j) != region(i), mix(me, &fleet.nodes[j].name)));
            let mut others: Vec<usize> = (0..n).filter(|&j| allowed(j) && !seeds.contains(&j)).collect();
            others.sort_by_key(|&j| (region(j) != region(i), mix(me, &fleet.nodes[j].name)));
            for j in others {
                if nb.len() >= d.max_concurrent_peers {
                    break;
                }
                nb.push(j);
            }
            nb.truncate(d.max_concurrent_peers.max(seeds.len().min(63)));
            NodePlan {
                name: me.clone(),
                role: if seeds.contains(&i) { Role::Seed } else { Role::Peer },
                neighbour_names: nb.iter().map(|&j| fleet.nodes[j].name.clone()).collect(),
                neighbours: nb,
            }
        })
        .collect()
}

/// How a node is reached as a neighbour or origin: `NAME@HOST:PORT`, with
/// `/REGION` when it has one.
pub fn peer_spec(name: &str, address: &str, region: Option<&str>) -> String {
    match region {
        Some(r) => format!("{name}@{address}/{r}"),
        None => format!("{name}@{address}"),
    }
}

/// A host name, IPv4 address or bracketed IPv6 address.
fn host(h: &str) -> bool {
    match h.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            !h.is_empty() && h.len() <= 253 && h.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        }
    }
}

/// Parses [`peer_spec`]: (name, address, region).
pub fn parse_peer_spec(s: &str) -> Result<(String, String, Option<String>)> {
    let bad = || Error::InvalidArgument(format!("mesh peer {s:?}: expected NAME@HOST:PORT[/REGION]"));
    let (name, rest) = s.split_once('@').ok_or_else(bad)?;
    let (address, region) = match rest.split_once('/') {
        Some((a, r)) if label(r) => (a, Some(r.to_string())),
        Some(_) => return Err(bad()),
        None => (rest, None),
    };
    if !dns_name(name) || address.rsplit_once(':').is_none_or(|(h, p)| h.is_empty() || p.parse::<u16>().is_err()) {
        return Err(bad());
    }
    Ok((name.to_string(), address.to_string(), region))
}

/// Where nodes get the snapshot from.
#[derive(Debug, Clone)]
pub enum Source {
    /// A bucket or descriptor base the snapshot was published to, as
    /// `websnap sync` takes it.
    Bucket(String),
    /// The fleet's `[origin]` node, serving the snapshot over the mesh.
    OriginNode,
}

/// The `websnap` arguments that make `node` fetch and activate `snapshot`.
pub fn sync_args(
    fleet: &Fleet,
    plan: &[NodePlan],
    i: usize,
    snapshot: &ObjectId,
    source: &Source,
) -> Result<Vec<String>> {
    let node = &fleet.nodes[i];
    let d = &fleet.distribution;
    let creds = node.credentials.clone().unwrap_or_else(|| d.credentials.clone());
    let origin = match source {
        Source::Bucket(b) => b.clone(),
        Source::OriginNode => {
            let o = fleet
                .origin
                .as_ref()
                .ok_or_else(|| Error::InvalidArgument("the fleet file has no [origin] node".into()))?;
            format!("mesh://{}", peer_spec(&o.name, &o.address, o.region.as_deref()))
        }
    };
    let mut a: Vec<String> =
        ["--json", "sync", &origin, &format!("b3:{}", snapshot.to_hex()), "--root", &fleet.root(node)?]
            .iter()
            .map(|s| s.to_string())
            .collect();
    let push = |a: &mut Vec<String>, k: &str, v: String| {
        a.push(k.into());
        a.push(v);
    };
    if matches!(source, Source::OriginNode) {
        push(&mut a, "--mesh-credentials", creds.clone());
    }
    if !d.mesh {
        return Ok(a);
    }
    push(&mut a, "--mesh-group", fleet.group().into());
    if !matches!(source, Source::OriginNode) {
        push(&mut a, "--mesh-credentials", creds.clone());
    }
    let role = match plan[i].role {
        Role::Seed => "seed",
        Role::Peer => "peer",
    };
    push(&mut a, "--mesh-role", role.into());
    let strategy = serde_json::to_value(d.strategy).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
    push(&mut a, "--mesh-strategy", strategy);
    push(&mut a, "--mesh-stall", d.stall_secs.to_string());
    push(&mut a, "--mesh-max-peers", d.max_concurrent_peers.to_string());
    if let Some(r) = &node.region {
        push(&mut a, "--mesh-region", r.clone());
    }
    for &j in &plan[i].neighbours {
        let nb = &fleet.nodes[j];
        let flag = if plan[j].role == Role::Seed { "--mesh-seed" } else { "--mesh-peer" };
        push(&mut a, flag, peer_spec(&nb.name, &nb.address, nb.region.as_deref()));
    }
    if !d.origin_fallback {
        a.push("--no-origin-fallback".into());
    }
    if !d.cross_region {
        a.push("--no-cross-region".into());
    }
    Ok(a)
}

/// One node's outcome, from what it reported.
#[derive(Debug, Clone, Default, Serialize)]
pub struct NodeResult {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub role: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub attempts: u32,
    /// The last attempt's time.
    pub elapsed_ms: u64,
    /// Whether the node changed release (false if it already had it).
    pub changed: bool,
    /// Byte counts are the last attempt's, as the node reported them: a
    /// failed attempt reports nothing, and what it received before failing
    /// counts as reused by the next.
    pub origin_bytes: u64,
    pub peer_bytes: u64,
    pub cross_region_bytes: u64,
    pub reused_bytes: u64,
    pub reassigned: u64,
    pub verification_failures: u64,
}

/// What a fleet distribution did, measured on the nodes.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DistributeReport {
    pub snapshot: String,
    pub fleet: String,
    pub mesh: bool,
    pub nodes: usize,
    pub completed: usize,
    pub failed: usize,
    pub seeds: Vec<String>,
    /// Payload bytes the nodes received from the origin.
    pub origin_bytes: u64,
    /// Payload bytes the nodes received from one another.
    pub peer_bytes: u64,
    pub cross_region_bytes: u64,
    /// Bytes of the snapshot the nodes already had, including any received
    /// by an attempt that then failed.
    pub reused_bytes: u64,
    pub reassigned: u64,
    pub verification_failures: u64,
    /// From the start until the last node finished.
    pub elapsed_ms: u64,
    pub node_results: Vec<NodeResult>,
}

/// Runs a `websnap` command on a node and returns its standard output.
pub type Runner<'a> = dyn Fn(&Fleet, &Node, &[String], &Control) -> Result<String> + Sync + 'a;

/// Runs `websnap` on a node over SSH (see [`crate::ssh::run`]).
pub fn ssh_runner(
    opts: crate::ssh::SshOptions,
) -> impl Fn(&Fleet, &Node, &[String], &Control) -> Result<String> + Sync {
    move |fleet, node, args, control| {
        let root = fleet.root(node)?;
        crate::ssh::run(&fleet.ssh_target(node, &root)?, &opts, args, control)
    }
}

/// Fills a node result from the JSON a node's `websnap --json sync` printed.
fn read_report(r: &mut NodeResult, stdout: &str) {
    let Some(v) = stdout.lines().rev().find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()) else { return };
    let u = |p: &str| v.pointer(p).and_then(|x| x.as_u64()).unwrap_or(0);
    r.changed = v.get("changed").and_then(|c| c.as_bool()).unwrap_or(false);
    r.reused_bytes = u("/fetched/reused_bytes");
    if v.get("mesh").is_some() {
        r.origin_bytes = u("/mesh/origin_bytes");
        r.peer_bytes = u("/mesh/peer_bytes");
        r.cross_region_bytes = u("/mesh/cross_region_bytes");
        r.reassigned = u("/mesh/reassigned");
        r.verification_failures = u("/mesh/verification_failures");
    } else {
        r.origin_bytes = u("/fetched/protocol_bytes");
    }
}

/// Distributes `snapshot` to every node of `fleet` from `source`, running
/// `websnap sync` on each with `run`, all at once up to
/// `distribution.parallel`. A node that fails is tried again (up to
/// `distribution.retries` times) once the others have finished, allowed to
/// use the origin. `progress` is told about each node as it finishes, and
/// `control` reports the nodes settled in [`Phase::Distribute`](crate::control::Phase::Distribute).
pub fn distribute(
    fleet: &Fleet,
    snapshot: &ObjectId,
    source: &Source,
    run: &Runner,
    control: &Control,
    progress: &(dyn Fn(&NodeResult) + Sync),
) -> Result<DistributeReport> {
    let start = Instant::now();
    let plans = plan(fleet, &vec![true; fleet.nodes.len()]);
    let mut results: Vec<NodeResult> = fleet
        .nodes
        .iter()
        .zip(&plans)
        .map(|(n, p)| NodeResult {
            name: n.name.clone(),
            region: n.region.clone(),
            role: if fleet.distribution.mesh {
                match p.role {
                    Role::Seed => "seed".into(),
                    Role::Peer => "peer".into(),
                }
            } else {
                "direct".into()
            },
            ..Default::default()
        })
        .collect();
    let mut todo: Vec<usize> = (0..fleet.nodes.len()).collect();
    control.begin(crate::control::Phase::Distribute, fleet.nodes.len() as u64);
    // Seeds first, so they start before the parallel limit is reached.
    todo.sort_by_key(|&i| plans[i].role != Role::Seed);
    for attempt in 0..=fleet.distribution.retries {
        if todo.is_empty() || control.is_cancelled() {
            break;
        }
        let mut f = fleet.clone();
        if attempt > 0 {
            // A retry may use the origin whatever the policy said.
            f.distribution.origin_fallback = true;
        }
        let args: Vec<Result<Vec<String>>> = todo.iter().map(|&i| sync_args(&f, &plans, i, snapshot, source)).collect();
        let next = AtomicUsize::new(0);
        let done: Mutex<Vec<(usize, NodeResult)>> = Mutex::new(Vec::new());
        std::thread::scope(|s| {
            for _ in 0..f.distribution.parallel.min(todo.len()) {
                s.spawn(|| {
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&i) = todo.get(k) else { return };
                        let mut r = results[i].clone();
                        r.attempts += 1;
                        let t = Instant::now();
                        let outcome = match &args[k] {
                            Ok(a) => run(&f, &f.nodes[i], a, control),
                            Err(e) => Err(Error::InvalidArgument(e.to_string())),
                        };
                        r.elapsed_ms = t.elapsed().as_millis() as u64;
                        match outcome {
                            Ok(out) => {
                                r.ok = true;
                                r.error = None;
                                read_report(&mut r, &out);
                            }
                            Err(e) => {
                                r.ok = false;
                                r.error = Some(e.to_string());
                            }
                        }
                        progress(&r);
                        if r.ok || attempt == fleet.distribution.retries {
                            // Cancellation is checked between attempts.
                            let _ = control.advance(1);
                        }
                        done.lock().unwrap_or_else(|e| e.into_inner()).push((i, r));
                    }
                });
            }
        });
        for (i, r) in done.into_inner().unwrap_or_else(|e| e.into_inner()) {
            results[i] = r;
        }
        todo.retain(|&i| !results[i].ok);
    }
    let mut report = DistributeReport {
        snapshot: snapshot.to_string(),
        fleet: fleet.group().to_string(),
        mesh: fleet.distribution.mesh,
        nodes: results.len(),
        seeds: if fleet.distribution.mesh {
            plans.iter().filter(|p| p.role == Role::Seed).map(|p| p.name.clone()).collect()
        } else {
            Vec::new()
        },
        elapsed_ms: start.elapsed().as_millis() as u64,
        ..Default::default()
    };
    for r in &results {
        if r.ok {
            report.completed += 1;
        } else {
            report.failed += 1;
        }
        report.origin_bytes += r.origin_bytes;
        report.peer_bytes += r.peer_bytes;
        report.cross_region_bytes += r.cross_region_bytes;
        report.reused_bytes += r.reused_bytes;
        report.reassigned += r.reassigned;
        report.verification_failures += r.verification_failures;
    }
    report.node_results = results;
    if control.is_cancelled() {
        return Err(Error::Cancelled);
    }
    Ok(report)
}

/// Where the nodes of [`distribute_snapshot`] get the snapshot from.
pub enum Deploy<'a> {
    /// Publish it to this bucket (by identity, no reference) and have the
    /// nodes sync from there.
    Bucket { location: &'a str, http: &'a crate::http::HttpOptions },
    /// Serve it from this machine as the fleet's `[origin]` node, on
    /// `listen` (default: the origin's address), until every node is done.
    OriginNode { credentials: &'a super::tls::Credentials, listen: Option<&'a str> },
}

/// Distributes `snapshot` from the store `open` opens: publishes it to a
/// bucket or serves it as the fleet's origin node, then runs [`distribute`].
pub fn distribute_snapshot(
    fleet: &Fleet,
    open: &(dyn Fn() -> Result<crate::Store> + Sync),
    snapshot: &ObjectId,
    how: Deploy,
    run: &Runner,
    control: &Control,
    progress: &(dyn Fn(&NodeResult) + Sync),
) -> Result<DistributeReport> {
    let store = open()?;
    let desc = store.get_descriptor(snapshot)?;
    match how {
        Deploy::Bucket { location, http } => {
            if !crate::bucket::is_bucket(location) {
                return Err(Error::InvalidArgument(format!(
                    "{location} is not a bucket (s3://, gs://, azure://, oci://, file://)"
                )));
            }
            let target = crate::bucket::open(location, http)?;
            crate::remote::with_retries(
                |_, _, _| {},
                || crate::bucket::publish(&store, target.as_ref(), snapshot, None, &Default::default()),
            )?;
            drop(store);
            distribute(fleet, snapshot, &Source::Bucket(location.to_string()), run, control, progress)
        }
        Deploy::OriginNode { credentials, listen } => {
            let origin = fleet.origin.as_ref().ok_or_else(|| {
                Error::InvalidArgument("the fleet file has no [origin] node; publish to a bucket instead".into())
            })?;
            if !store.has_manifest(&desc.manifest) {
                return Err(Error::InvalidArgument(format!("the store does not hold snapshot {snapshot}'s content")));
            }
            super::admit(&store, fleet.group(), &desc)?;
            drop(store);
            let listen = listen.unwrap_or(&origin.address);
            let listener = std::net::TcpListener::bind(listen)
                .map_err(|e| Error::Transport(format!("cannot listen on {listen}: {e}")))?;
            let opts = super::ServeOptions::new(fleet.group(), &origin.name);
            let stats = super::ServerStats::default();
            let server_control = Control::new();
            std::thread::scope(|s| {
                let server = s.spawn(|| super::serve(open, credentials, listener, &opts, &stats, &server_control));
                let r = distribute(fleet, snapshot, &Source::OriginNode, run, control, progress);
                server_control.cancel();
                match server.join() {
                    Ok(Err(e)) if e.kind() != crate::ErrorKind::Cancelled && r.is_ok() => Err(e),
                    _ => r,
                }
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet(extra: &str) -> Fleet {
        let mut t = String::from(
            "[fleet]\nname = \"production\"\n[distribution]\nroot = \"/srv/app\"\nseeds = 3\nmax_concurrent_peers = 4\n",
        );
        t.push_str(extra);
        for (i, r) in
            ["us-east", "us-east", "us-east", "us-west", "us-west", "eu-west", "eu-west", "eu-west"].iter().enumerate()
        {
            t.push_str(&format!("[[nodes]]\nname = \"n{i}\"\naddress = \"10.0.0.{i}:7443\"\nregion = \"{r}\"\n"));
        }
        Fleet::parse(&t).unwrap()
    }

    #[test]
    fn seeds_spread_over_regions_and_neighbours_prefer_their_region() {
        let f = fleet("");
        let p = plan(&f, &[true; 8]);
        let seeds: Vec<&NodePlan> = p.iter().filter(|x| x.role == Role::Seed).collect();
        assert_eq!(seeds.len(), 3);
        let regions: HashSet<_> =
            seeds.iter().map(|s| f.nodes.iter().find(|n| n.name == s.name).unwrap().region.clone()).collect();
        assert_eq!(regions.len(), 3, "one seed per region");
        for (i, np) in p.iter().enumerate() {
            assert!(!np.neighbours.contains(&i));
            assert!(np.neighbours.len() <= 4);
            // Seeds of this node's region come first.
            let first = np.neighbours[0];
            if np.role == Role::Peer {
                assert_eq!(p[first].role, Role::Seed);
            }
        }
        assert_eq!(
            plan(&f, &[true; 8]).iter().map(|x| x.neighbour_names.clone()).collect::<Vec<_>>(),
            p.iter().map(|x| x.neighbour_names.clone()).collect::<Vec<_>>(),
            "deterministic"
        );
    }

    #[test]
    fn without_cross_region_sharing_neighbours_stay_home() {
        let f = fleet("cross_region = false\n");
        let p = plan(&f, &[true; 8]);
        for (i, np) in p.iter().enumerate() {
            for &j in &np.neighbours {
                assert_eq!(f.nodes[i].region, f.nodes[j].region);
            }
        }
        // Every region has a seed.
        for r in ["us-east", "us-west", "eu-west"] {
            assert!(p.iter().enumerate().any(|(i, x)| x.role == Role::Seed && f.nodes[i].region.as_deref() == Some(r)));
        }
    }

    #[test]
    fn explicit_seeds_and_unusable_nodes() {
        let mut f = fleet("");
        f.nodes[7].seed = true;
        let mut usable = [true; 8];
        usable[0] = false;
        let p = plan(&f, &usable);
        assert_eq!(p.iter().filter(|x| x.role == Role::Seed).map(|x| x.name.as_str()).collect::<Vec<_>>(), ["n7"]);
        assert!(p.iter().all(|x| !x.neighbours.contains(&0)));
    }

    #[test]
    fn args_and_specs() {
        let f = fleet("");
        let p = plan(&f, &[true; 8]);
        let s = ObjectId::blob(b"s");
        let a = sync_args(&f, &p, 4, &s, &Source::Bucket("s3://b/app".into())).unwrap();
        assert_eq!(&a[..6], ["--json", "sync", "s3://b/app", &format!("b3:{}", s.to_hex()), "--root", "/srv/app"]);
        assert!(a.contains(&"--mesh-group".to_string()) && a.contains(&"production".to_string()));
        assert!(sync_args(&f, &p, 4, &s, &Source::OriginNode).is_err(), "no [origin]");
        assert_eq!(
            parse_peer_spec("n1@10.0.0.1:7443/us-east").unwrap(),
            ("n1".into(), "10.0.0.1:7443".into(), Some("us-east".into()))
        );
        assert_eq!(parse_peer_spec("n1@[::1]:7443").unwrap().1, "[::1]:7443");
        for bad in ["n1", "n1@host", "n_1@h:1", "n1@h:1/a b", "@h:1"] {
            assert!(parse_peer_spec(bad).is_err(), "{bad}");
        }
        let t = f.ssh_target(&f.nodes[1], "/srv/app").unwrap();
        assert_eq!((t.host.as_str(), t.path.as_str()), ("10.0.0.1", "/srv/app"));
        // IPv6: from the address, and from an ssh setting with a user.
        let mut v6 = f.nodes[1].clone();
        v6.address = "[fd00::1]:7443".into();
        assert_eq!(f.ssh_target(&v6, "/srv/app").unwrap().host, "fd00::1");
        v6.ssh = Some("deploy@fd00::2".into());
        let t = f.ssh_target(&v6, "app").unwrap();
        assert_eq!((t.host.as_str(), t.user.as_deref()), ("fd00::2", Some("deploy")));
        v6.ssh = Some("deploy@[fd00::2]:2222".into());
        assert_eq!(f.ssh_target(&v6, "app").unwrap().port, Some(2222));
    }

    #[test]
    fn parse_errors_name_the_line_on_one_line() {
        let e = Fleet::parse("[fleet]\nname = \"a\"\n[[nodes]]\nname = 3\n").unwrap_err().to_string();
        assert!(e.contains("line 4") && !e.contains('\n'), "{e}");
    }

    #[test]
    fn rejects_bad_fleets() {
        for t in [
            "[fleet]\nname = \"a b\"\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x_y\"\naddress = \"h:1\"\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x\"\naddress = \"h\"\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x\"\naddress = \"fd00::1:7443\"\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x\"\naddress = \"h:1\"\n[[nodes]]\nname = \"x\"\naddress = \"h:2\"\n",
            "[fleet]\nname = \"p\"\npassword = \"no\"\n",
            "[fleet]\nname = \"p\"\n[distribution]\nmax_concurrent_peers = 0\n",
            "[fleet]\nname = \"p\"\n[distribution]\nstall_secs = 0\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x\"\naddress = \"h:1\"\n[[nodes]]\nname = \"y\"\naddress = \"H:1\"\n",
            "[fleet]\nname = \"p\"\n[origin]\nname = \"o\"\naddress = \"h:1\"\n[[nodes]]\nname = \"x\"\naddress = \"h:1\"\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x\"\naddress = \"$(id):7443\"\n",
            "[fleet]\nname = \"p\"\n[[nodes]]\nname = \"x\"\naddress = \"[nothex]:7443\"\n",
        ] {
            assert!(Fleet::parse(t).is_err(), "{t}");
        }
    }
}
