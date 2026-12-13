//! Deterministic discrete-event simulator of fleet-wide artifact distribution.
//!
//! The output of this module is a simulation, never a measurement: every
//! JSON record carries `"kind": "simulation"` and the Markdown output says so
//! on its first line.
//!
//! # Model
//!
//! * One origin (node 0) and N destinations. Each node has a region, an
//!   upload and a download capacity in bytes/s, a download concurrency limit
//!   and an upload slot limit. Requests beyond a source's upload slots wait in
//!   a FIFO queue at that source.
//! * The artifact is K immutable objects. Destinations start with a cache:
//!   each release rewrites objects worth `1 - reuse` of the artifact bytes,
//!   so a node one release behind holds `reuse` of them; with `cohorts = G`
//!   the nodes are split into G cohorts that are 1..=G releases behind, so
//!   they miss different (nested) sets of objects.
//! * A transfer that is granted an upload slot pays one RTT of request
//!   overhead and then moves bytes at
//!   `min(src_upload / flows_at_src, dst_download / flows_at_dst,
//!   pair_capacity / flows_on_pair, mathis_cap)`, where the Mathis cap is
//!   `1.22 * MSS / (RTT * sqrt(loss))`. Rates are recomputed whenever a flow
//!   starts or ends at the same source, destination or region pair, and stale
//!   completion events are discarded by per-flow version counters.
//! * A received object is verified at `verify_bps` before it can be served.
//! * A destination is complete when it holds every object of the artifact.
//!
//! # Strategies
//!
//! * `full`: every destination fetches every object from the origin.
//! * `direct`: every destination fetches its missing objects from the origin.
//! * `tree`: a static tree of fan-out `fanout` rooted at the seeds; a node
//!   fetches only from its parent once the parent holds the object, and a
//!   parent fetches the union of its subtree's needs. No fallback.
//! * `mesh:ORDER:SOURCE[:rq]`: seeds fetch from peers when one holds the
//!   object, else from the origin. Other nodes fetch from peers; when no live
//!   peer holds an object, none is fetching it and nothing happened to it for
//!   `stall` seconds, they fall back to the origin. ORDER picks the next
//!   object among those available (`sequential`, `random` per node, `rarest`
//!   by live holders, `demand` by destinations still needing it); SOURCE picks
//!   the holder (`random`, `fastest` upload, `load` = least estimated
//!   completion `queue_wait + RTT + size / marginal_rate`, `load-topo` = `load`
//!   restricted to same-region holders when any exist, with cross-region
//!   costs multiplied by `topo_penalty`). In every mesh variant a request
//!   still queued at a busy source moves to a holder with a free slot when
//!   that is expected to be quicker: new holders pull such requests when they
//!   verify an object or finish an upload (rarest objects first), and a
//!   request reaching the head of a backlogged queue is redirected to an idle
//!   holder (both counted as `rerouted`). With `:rq` sources serve their queue
//!   rarest object first (fewest holders plus transfers in progress, oldest
//!   request among equals) instead of first come, first served.
//!
//! # Limitations
//!
//! * Bandwidth sharing is an equal split per resource followed by a minimum,
//!   not exact max-min fairness: capacity left unused by a flow that is
//!   limited elsewhere is not redistributed, so times are slightly
//!   pessimistic when bottlenecks differ between flows.
//! * A flow holds its share from the moment it is granted a slot, including
//!   the RTT of request overhead.
//! * No TCP dynamics beyond the loss cap (no slow start, no congestion
//!   collapse), no CPU or disk contention (verification runs in parallel at
//!   a fixed rate), no control-plane cost (holder discovery is free and
//!   instant).
//! * Source choice samples a bounded number of holders (`candidates`), as a
//!   node would only know some of its peers.
//! * Transfers in progress are never migrated: a slow cross-region flow
//!   started before a same-region holder existed runs to completion.
//! * Faults are coarse: a killed seed or departing node aborts its transfers
//!   instantly (partial bytes count as `wasted_bytes`), and destinations
//!   reissue the affected requests (`reassigned`).

use std::cmp::Reverse;
use std::collections::{BTreeSet, BinaryHeap, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;

use serde::Serialize;

const MSS: f64 = 1460.0;
const MIB: u64 = 1 << 20;
/// How often nodes waiting for an origin fallback re-check, in seconds.
const TICK: f64 = 0.25;
const NONE: u32 = u32::MAX;

// Per-node object states.
const ABSENT: u8 = 0;
const PENDING: u8 = 1;
const REQUESTED: u8 = 2;
const VERIFYING: u8 = 3;
const HAVE: u8 = 4;

// Request states.
const QUEUED: u8 = 0;
const BUSY: u8 = 1;
const DONE: u8 = 2;
const CANCELLED: u8 = 3;

// ---------------------------------------------------------------------------
// Configuration

#[derive(Clone, Debug)]
pub struct Config {
    pub nodes: usize,
    pub seeds: usize,
    pub regions: usize,
    pub origin_region: usize,
    pub artifact_bytes: u64,
    pub object_bytes: u64,
    pub reuse: f64,
    pub cohorts: usize,
    pub down_bps: f64,
    pub up_bps: f64,
    pub origin_bps: f64,
    pub origin_slots: usize,
    pub max_downloads: usize,
    pub peer_upload_slots: usize,
    pub rtt_local: f64,
    pub rtt_cross: f64,
    pub interregion_bps: Option<f64>,
    pub loss: f64,
    pub verify_bps: f64,
    pub fanout: usize,
    pub stall: f64,
    pub candidates: usize,
    pub topo_penalty: f64,
    pub kill_seed_at: Option<f64>,
    /// Departures per node per second.
    pub churn: f64,
    /// Mean time away after a departure, in seconds.
    pub churn_down: f64,
    pub slow_fraction: f64,
    pub slow_factor: f64,
    pub origin_outage: Option<(f64, f64)>,
    pub partition: Option<(usize, f64, f64)>,
    pub seed: u64,
    pub max_time: f64,
    /// Stop when nothing has progressed for this long (simulated seconds).
    pub idle_limit: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            nodes: 100,
            seeds: 2,
            regions: 1,
            origin_region: 0,
            artifact_bytes: 1_000_000_000,
            object_bytes: 4 * MIB,
            reuse: 0.0,
            cohorts: 1,
            down_bps: mbit(1000.0),
            up_bps: mbit(1000.0),
            origin_bps: mbit(1000.0),
            origin_slots: 64,
            max_downloads: 16,
            peer_upload_slots: 16,
            rtt_local: 0.001,
            rtt_cross: 0.070,
            interregion_bps: None,
            loss: 0.0,
            verify_bps: 1e9,
            fanout: 4,
            stall: 3.0,
            candidates: 16,
            topo_penalty: 4.0,
            kill_seed_at: None,
            churn: 0.0,
            churn_down: 5.0,
            slow_fraction: 0.0,
            slow_factor: 1.0,
            origin_outage: None,
            partition: None,
            seed: 1,
            max_time: 1e6,
            idle_limit: 300.0,
        }
    }
}

fn mbit(m: f64) -> f64 {
    m * 1e6 / 8.0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Sequential,
    Random,
    Rarest,
    Demand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Random,
    Fastest,
    Load,
    LoadTopo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Full,
    Direct,
    Tree,
    /// Object order, source choice, and whether sources serve their queue
    /// rarest object first (`true`) instead of first come, first served.
    Mesh(Order, Source, bool),
}

impl Strategy {
    pub fn parse(s: &str) -> Result<Strategy, String> {
        let parts: Vec<&str> = s.trim().split(':').collect();
        match parts.as_slice() {
            ["full"] => Ok(Strategy::Full),
            ["direct"] => Ok(Strategy::Direct),
            ["tree"] => Ok(Strategy::Tree),
            ["mesh"] => Ok(Strategy::Mesh(Order::Rarest, Source::Load, false)),
            ["mesh", o, src] | ["mesh", o, src, _] => {
                let o = match *o {
                    "sequential" => Order::Sequential,
                    "random" => Order::Random,
                    "rarest" => Order::Rarest,
                    "demand" => Order::Demand,
                    _ => return Err(format!("unknown object order {o:?}")),
                };
                let src = match *src {
                    "random" => Source::Random,
                    "fastest" => Source::Fastest,
                    "load" => Source::Load,
                    "load-topo" => Source::LoadTopo,
                    _ => return Err(format!("unknown source policy {src:?}")),
                };
                let rq = match parts.get(3) {
                    None => false,
                    Some(&"rq") => true,
                    Some(x) => return Err(format!("unknown mesh option {x:?} (rq)")),
                };
                Ok(Strategy::Mesh(o, src, rq))
            }
            _ => Err(format!("unknown strategy {s:?} (full, direct, tree, mesh:ORDER:SOURCE[:rq])")),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Strategy::Full => "full".into(),
            Strategy::Direct => "direct".into(),
            Strategy::Tree => "tree".into(),
            Strategy::Mesh(o, s, rq) => {
                let o = match o {
                    Order::Sequential => "sequential",
                    Order::Random => "random",
                    Order::Rarest => "rarest",
                    Order::Demand => "demand",
                };
                let s = match s {
                    Source::Random => "random",
                    Source::Fastest => "fastest",
                    Source::Load => "load",
                    Source::LoadTopo => "load-topo",
                };
                format!("mesh:{o}:{s}{}", if *rq { ":rq" } else { "" })
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic randomness

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix(self.0)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }
    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

/// splitmix64 finalizer.
fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn hash3(a: u64, b: u64, c: u64) -> u64 {
    mix(mix(mix(a) ^ b.wrapping_mul(0x9E37_79B9_7F4A_7C15)) ^ c)
}

// ---------------------------------------------------------------------------
// Results

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Completion {
    pub p50: Option<f64>,
    pub p95: Option<f64>,
    pub max: Option<f64>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Report {
    pub kind: &'static str,
    pub scenario: String,
    pub strategy: String,
    pub nodes: usize,
    pub seeds: usize,
    pub regions: usize,
    pub origin_mbps: f64,
    pub objects: usize,
    pub artifact_bytes: u64,
    pub missing_bytes_per_node: f64,
    pub completion_s: Completion,
    pub origin_bytes: u64,
    pub peer_bytes: u64,
    pub total_bytes: u64,
    pub wasted_bytes: u64,
    pub cross_region_bytes: u64,
    pub reassigned: u64,
    pub rerouted: u64,
    pub failed_nodes: usize,
    pub events: u64,
    pub simulated_s: f64,
    pub wall_s: f64,
    pub rng_seed: u64,
}

// ---------------------------------------------------------------------------
// Engine

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Ev {
    Done(u32, u32),
    Verified(u32, u32),
    Tick,
    KillSeed,
    Leave(u32),
    Return(u32),
    OutageStart,
    OutageEnd,
    PartitionStart,
    PartitionEnd,
}

#[derive(Clone, Copy, PartialEq)]
struct Time(f64);
impl Eq for Time {}
impl PartialOrd for Time {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Time {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&o.0)
    }
}

struct Req {
    src: u32,
    dst: u32,
    obj: u32,
    state: u8,
    size: f64,
    remaining: f64,
    rate: f64,
    /// Time up to which `remaining` is accounted; in the future while the
    /// request overhead is being paid.
    last: f64,
    ver: u32,
    pos_up: u32,
    pos_down: u32,
    pos_pair: u32,
    pair: u32,
}

struct Node {
    region: usize,
    up_bps: f64,
    down_bps: f64,
    up_slots: usize,
    max_down: usize,
    seed: bool,
    dead: bool,
    away: bool,
    parent: u32,
    children: Vec<u32>,
    /// Requests holding an upload slot here (overhead or transferring).
    up: Vec<u32>,
    /// Requests holding a download here.
    down: Vec<u32>,
    queue: VecDeque<u32>,
    /// Queue grouped by object, used when serving rarest object first.
    groups: Vec<(u32, VecDeque<u32>)>,
    queued_bytes: f64,
    busy_bytes: f64,
    /// Outstanding requests of this node as destination (queued or busy).
    inflight: usize,
    /// Wanted objects not yet requested.
    pending: Vec<u32>,
    /// Requests served by / sent from this node; pruned lazily.
    out: Vec<u32>,
    inn: Vec<u32>,
    need_left: usize,
    done_at: Option<f64>,
}

struct Sim<'a> {
    cfg: &'a Config,
    strat: Strategy,
    now: f64,
    seq: u64,
    heap: BinaryHeap<Reverse<(Time, u64, Ev)>>,
    rng: Rng,
    nodes: Vec<Node>,
    reqs: Vec<Req>,
    sizes: Vec<u64>,
    k: usize,
    regions: usize,
    st: Vec<u8>,
    own: Vec<bool>,
    /// Holder lists per (object, region) and live holder counts.
    holders: Vec<Vec<u32>>,
    hcount: Vec<u32>,
    htotal: Vec<u32>,
    needers: Vec<u32>,
    rank: Vec<u64>,
    inflight_obj: Vec<u32>,
    /// Transfers of each object holding an upload slot.
    busy_obj: Vec<u32>,
    last_act: Vec<f64>,
    queued_by_obj: Vec<VecDeque<u32>>,
    queued_objs: BTreeSet<u32>,
    needed: Vec<u32>,
    pair_flows: Vec<Vec<u32>>,
    starved: BTreeSet<u32>,
    tick_armed: bool,
    dirty: Vec<u32>,
    dirty_flag: Vec<bool>,
    dirty_pairs: Vec<u32>,
    wakes: Vec<u32>,
    pumps: Vec<u32>,
    origin_up: bool,
    partitioned: bool,
    open: usize,
    last_progress: f64,
    seeds: Vec<u32>,
    // counters
    events: u64,
    origin_bytes: f64,
    peer_bytes: f64,
    wasted: f64,
    cross: f64,
    reassigned: u64,
    rerouted: u64,
    scratch: Vec<u32>,
}

fn object_sizes(cfg: &Config) -> Vec<u64> {
    let ob = cfg.object_bytes.max(1);
    let mut v = vec![ob; (cfg.artifact_bytes / ob) as usize];
    if !cfg.artifact_bytes.is_multiple_of(ob) {
        v.push(cfg.artifact_bytes % ob);
    }
    v
}

impl<'a> Sim<'a> {
    fn new(cfg: &'a Config, strat: Strategy) -> Sim<'a> {
        let n = cfg.nodes;
        let regions = cfg.regions.max(1);
        let sizes = object_sizes(cfg);
        let k = sizes.len();
        let mut rng = Rng(cfg.seed);

        // Objects changed by each of the last G releases; cohort c is c+1
        // releases behind and misses the union of changes 0..=c.
        let g = cfg.cohorts.max(1);
        let target = ((1.0 - cfg.reuse).clamp(0.0, 1.0) * cfg.artifact_bytes as f64).ceil() as u64;
        let mut missing = vec![vec![false; k]; g];
        for c in 0..g {
            let mut perm: Vec<usize> = (0..k).collect();
            rng.shuffle(&mut perm);
            let mut bytes = 0;
            for &o in &perm {
                if bytes >= target {
                    break;
                }
                bytes += sizes[o];
                for m in missing.iter_mut().skip(c) {
                    m[o] = true;
                }
            }
        }

        let mut rank: Vec<u64> = (0..k as u64).collect();
        rng.shuffle(&mut rank);

        let mut nodes = Vec::with_capacity(n + 1);
        for i in 0..=n {
            let (region, mut up, mut down, slots) = if i == 0 {
                (cfg.origin_region.min(regions - 1), cfg.origin_bps, f64::INFINITY, cfg.origin_slots)
            } else {
                ((i - 1) % regions, cfg.up_bps, cfg.down_bps, cfg.peer_upload_slots)
            };
            if i > 0 && cfg.slow_fraction > 0.0 {
                let u = (hash3(cfg.seed, 0x51, i as u64) >> 11) as f64 / (1u64 << 53) as f64;
                if u < cfg.slow_fraction {
                    up /= cfg.slow_factor.max(1.0);
                    down /= cfg.slow_factor.max(1.0);
                }
            }
            nodes.push(Node {
                region,
                up_bps: up,
                down_bps: down,
                up_slots: slots.max(1),
                max_down: cfg.max_downloads.max(1),
                seed: false,
                dead: false,
                away: false,
                parent: 0,
                children: Vec::new(),
                up: Vec::new(),
                down: Vec::new(),
                queue: VecDeque::new(),
                groups: Vec::new(),
                queued_bytes: 0.0,
                busy_bytes: 0.0,
                inflight: 0,
                pending: Vec::new(),
                out: Vec::new(),
                inn: Vec::new(),
                need_left: 0,
                done_at: None,
            });
        }

        // Seeds: one per region, round robin.
        let mut seeds = Vec::new();
        for s in 0..cfg.seeds.min(n) {
            let r = s % regions;
            let mut idx = 1 + r + (s / regions) * regions;
            if idx > n {
                idx = (1..=n).find(|i| !nodes[*i].seed).unwrap();
            }
            nodes[idx].seed = true;
            seeds.push(idx as u32);
        }

        // Initial object states.
        let mut st = vec![HAVE; (n + 1) * k];
        let mut own = vec![false; (n + 1) * k];
        let mut cached = vec![true; (n + 1) * k];
        for d in 1..=n {
            let m = &missing[(d - 1) % g];
            for o in 0..k {
                let need = matches!(strat, Strategy::Full) || m[o];
                own[d * k + o] = need;
                cached[d * k + o] = !need;
            }
        }
        match strat {
            Strategy::Tree => {
                let fan = cfg.fanout.max(1);
                let mut order: Vec<u32> = seeds.clone();
                if order.is_empty() && n > 0 {
                    order.push(1);
                    nodes[1].seed = true;
                    seeds.push(1);
                }
                order.extend((1..=n as u32).filter(|i| !nodes[*i as usize].seed));
                let roots = seeds.len();
                for j in roots..order.len() {
                    let p = order[(j - roots) / fan];
                    nodes[order[j] as usize].parent = p;
                    nodes[p as usize].children.push(order[j]);
                }
                for &d in order.iter().rev() {
                    let d = d as usize;
                    for o in 0..k {
                        let i = d * k + o;
                        let wanted = !cached[i]
                            && (own[i] || nodes[d].children.iter().any(|&c| st[c as usize * k + o] == PENDING));
                        st[i] = if cached[i] {
                            HAVE
                        } else if wanted {
                            PENDING
                        } else {
                            ABSENT
                        };
                    }
                }
            }
            _ => {
                for d in 1..=n {
                    for o in 0..k {
                        if own[d * k + o] {
                            st[d * k + o] = PENDING;
                        }
                    }
                }
            }
        }

        let mut needed_flag = vec![false; k];
        let mut needers = vec![0u32; k];
        for d in 1..=n {
            for o in 0..k {
                if st[d * k + o] == PENDING {
                    needed_flag[o] = true;
                    nodes[d].pending.push(o as u32);
                }
                if own[d * k + o] {
                    needers[o] += 1;
                    nodes[d].need_left += 1;
                }
            }
        }
        let needed: Vec<u32> = (0..k as u32).filter(|o| needed_flag[*o as usize]).collect();
        let mut holders = vec![Vec::new(); k * regions];
        let mut hcount = vec![0u32; k * regions];
        let mut htotal = vec![0u32; k];
        for &o in &needed {
            let o = o as usize;
            for (d, node) in nodes.iter().enumerate().skip(1) {
                if st[d * k + o] == HAVE {
                    holders[o * regions + node.region].push(d as u32);
                    hcount[o * regions + node.region] += 1;
                    htotal[o] += 1;
                }
            }
        }
        let mut open = 0;
        for node in nodes.iter_mut().skip(1) {
            if node.need_left == 0 {
                node.done_at = Some(0.0);
            } else {
                open += 1;
            }
        }
        let pairs = regions * regions;
        Sim {
            cfg,
            strat,
            now: 0.0,
            seq: 0,
            heap: BinaryHeap::new(),
            rng,
            reqs: Vec::new(),
            sizes,
            k,
            regions,
            st,
            own,
            holders,
            hcount,
            htotal,
            needers,
            rank,
            inflight_obj: vec![0; k],
            busy_obj: vec![0; k],
            last_act: vec![0.0; k],
            queued_by_obj: vec![VecDeque::new(); k],
            queued_objs: BTreeSet::new(),
            needed,
            pair_flows: vec![Vec::new(); pairs],
            starved: BTreeSet::new(),
            tick_armed: false,
            dirty: Vec::new(),
            dirty_flag: vec![false; n + 1],
            dirty_pairs: Vec::new(),
            wakes: Vec::new(),
            pumps: Vec::new(),
            origin_up: true,
            partitioned: false,
            open,
            last_progress: 0.0,
            seeds,
            events: 0,
            origin_bytes: 0.0,
            peer_bytes: 0.0,
            wasted: 0.0,
            cross: 0.0,
            reassigned: 0,
            rerouted: 0,
            scratch: Vec::new(),
            nodes,
        }
    }

    fn mesh(&self) -> bool {
        matches!(self.strat, Strategy::Mesh(..))
    }

    fn push(&mut self, t: f64, ev: Ev) {
        self.seq += 1;
        self.heap.push(Reverse((Time(t), self.seq, ev)));
    }

    // -- topology ----------------------------------------------------------

    fn region_reach(&self, a: usize, b: usize) -> bool {
        match self.cfg.partition {
            Some((p, _, _)) if self.partitioned => (a == p) == (b == p),
            _ => true,
        }
    }

    fn reach(&self, a: u32, b: u32) -> bool {
        self.region_reach(self.nodes[a as usize].region, self.nodes[b as usize].region)
    }

    fn rtt(&self, a: u32, b: u32) -> f64 {
        if self.nodes[a as usize].region == self.nodes[b as usize].region {
            self.cfg.rtt_local
        } else {
            self.cfg.rtt_cross
        }
    }

    fn pair_of(&self, s: u32, d: u32) -> u32 {
        let (rs, rd) = (self.nodes[s as usize].region, self.nodes[d as usize].region);
        if rs != rd && self.cfg.interregion_bps.is_some() { (rs * self.regions + rd) as u32 } else { NONE }
    }

    fn loss_cap(&self, rtt: f64) -> f64 {
        if self.cfg.loss > 0.0 { 1.22 * MSS / (rtt * self.cfg.loss.sqrt()) } else { f64::INFINITY }
    }

    fn live(&self, x: u32) -> bool {
        let n = &self.nodes[x as usize];
        !n.dead && !n.away
    }

    fn origin_ok(&self, d: u32) -> bool {
        self.origin_up && self.reach(0, d)
    }

    // -- flows ---------------------------------------------------------------

    fn rate_of(&self, id: u32) -> f64 {
        let q = &self.reqs[id as usize];
        let s = &self.nodes[q.src as usize];
        let d = &self.nodes[q.dst as usize];
        let mut x = (s.up_bps / s.up.len() as f64).min(d.down_bps / d.down.len() as f64);
        if q.pair != NONE {
            x = x.min(self.cfg.interregion_bps.unwrap() / self.pair_flows[q.pair as usize].len() as f64);
        }
        x.min(self.loss_cap(self.rtt(q.src, q.dst)))
    }

    fn retime(&mut self, id: u32) {
        let new = self.rate_of(id);
        let now = self.now;
        let q = &mut self.reqs[id as usize];
        if q.rate > 0.0 && (new - q.rate).abs() <= q.rate * 1e-12 {
            return;
        }
        if now > q.last {
            q.remaining = (q.remaining - q.rate * (now - q.last)).max(0.0);
            q.last = now;
        }
        q.rate = new;
        q.ver += 1;
        let (t, ver) = (q.last + q.remaining / new, q.ver);
        self.push(t, Ev::Done(id, ver));
    }

    fn mark(&mut self, x: u32) {
        if !self.dirty_flag[x as usize] {
            self.dirty_flag[x as usize] = true;
            self.dirty.push(x);
        }
    }

    fn mark_req(&mut self, id: u32) {
        let (s, d, p) = {
            let q = &self.reqs[id as usize];
            (q.src, q.dst, q.pair)
        };
        self.mark(s);
        self.mark(d);
        if p != NONE {
            self.dirty_pairs.push(p);
        }
    }

    fn start(&mut self, id: u32) {
        let (s, d, p) = (self.reqs[id as usize].src, self.reqs[id as usize].dst, self.pair_of_req(id));
        let rtt = self.rtt(s, d);
        let size = self.reqs[id as usize].size;
        let pos_up = self.nodes[s as usize].up.len() as u32;
        self.nodes[s as usize].up.push(id);
        let pos_down = self.nodes[d as usize].down.len() as u32;
        self.nodes[d as usize].down.push(id);
        let mut pos_pair = NONE;
        if p != NONE {
            pos_pair = self.pair_flows[p as usize].len() as u32;
            self.pair_flows[p as usize].push(id);
        }
        self.nodes[s as usize].busy_bytes += size;
        self.busy_obj[self.reqs[id as usize].obj as usize] += 1;
        let now = self.now;
        let q = &mut self.reqs[id as usize];
        q.state = BUSY;
        q.pair = p;
        q.pos_up = pos_up;
        q.pos_down = pos_down;
        q.pos_pair = pos_pair;
        q.remaining = size;
        q.rate = 0.0;
        q.last = now + rtt;
        self.mark_req(id);
        self.last_progress = now;
    }

    fn pair_of_req(&self, id: u32) -> u32 {
        let q = &self.reqs[id as usize];
        self.pair_of(q.src, q.dst)
    }

    /// Takes a busy request off its source, destination and pair lists.
    fn unlink(&mut self, id: u32) {
        let (s, d, p, pu, pd, pp, size) = {
            let q = &self.reqs[id as usize];
            (q.src, q.dst, q.pair, q.pos_up, q.pos_down, q.pos_pair, q.size)
        };
        if let Some(m) = swap_out(&mut self.nodes[s as usize].up, pu) {
            self.reqs[m as usize].pos_up = pu;
        }
        if let Some(m) = swap_out(&mut self.nodes[d as usize].down, pd) {
            self.reqs[m as usize].pos_down = pd;
        }
        if p != NONE
            && let Some(m) = swap_out(&mut self.pair_flows[p as usize], pp)
        {
            self.reqs[m as usize].pos_pair = pp;
        }
        self.nodes[s as usize].busy_bytes -= size;
        self.busy_obj[self.reqs[id as usize].obj as usize] -= 1;
        self.mark_req(id);
    }

    fn new_req(&mut self, s: u32, d: u32, o: u32) -> u32 {
        let id = self.reqs.len() as u32;
        let size = self.sizes[o as usize] as f64;
        self.reqs.push(Req {
            src: s,
            dst: d,
            obj: o,
            state: QUEUED,
            size,
            remaining: size,
            rate: 0.0,
            last: 0.0,
            ver: 0,
            pos_up: NONE,
            pos_down: NONE,
            pos_pair: NONE,
            pair: NONE,
        });
        let n = &self.nodes[s as usize];
        let live_out = n.up.len() + n.queue.len() + n.groups.iter().map(|g| g.1.len()).sum::<usize>();
        let out = &mut self.nodes[s as usize].out;
        out.push(id);
        if out.len() > 2 * live_out + 64 {
            let reqs = &self.reqs;
            out.retain(|r| reqs[*r as usize].state <= BUSY);
        }
        let inn = &mut self.nodes[d as usize].inn;
        inn.push(id);
        if inn.len() > 64 {
            let reqs = &self.reqs;
            inn.retain(|r| reqs[*r as usize].state <= BUSY);
        }
        id
    }

    /// Starts a request at its source or queues it there.
    fn submit(&mut self, id: u32) {
        let s = self.reqs[id as usize].src as usize;
        if self.nodes[s].up.len() < self.nodes[s].up_slots && !self.backlog(s as u32) {
            self.start(id);
            return;
        }
        if self.rarest_queue() {
            let o = self.reqs[id as usize].obj;
            let n = &mut self.nodes[s];
            match n.groups.iter_mut().find(|g| g.0 == o) {
                Some(g) => g.1.push_back(id),
                None => n.groups.push((o, VecDeque::from([id]))),
            }
        } else {
            self.nodes[s].queue.push_back(id);
        }
        self.nodes[s].queued_bytes += self.reqs[id as usize].size;
        if self.mesh() {
            let o = self.reqs[id as usize].obj;
            self.queued_by_obj[o as usize].push_back(id);
            self.queued_objs.insert(o);
        }
        if self.nodes[s].up.len() < self.nodes[s].up_slots {
            self.pump(s as u32);
        }
    }

    fn dispatch(&mut self, d: u32, idx: usize, s: u32) {
        let o = self.nodes[d as usize].pending.swap_remove(idx);
        self.st[d as usize * self.k + o as usize] = REQUESTED;
        self.nodes[d as usize].inflight += 1;
        self.inflight_obj[o as usize] += 1;
        let id = self.new_req(s, d, o);
        self.submit(id);
    }

    /// Starts queued requests at `s` while it has free upload slots, then
    /// offers any slots still free to requests queued elsewhere.
    fn pump(&mut self, s: u32) {
        if !self.live(s) {
            return;
        }
        loop {
            let n = &self.nodes[s as usize];
            if n.up.len() >= n.up_slots {
                return;
            }
            let Some(id) = self.dequeue(s) else { break };
            self.nodes[s as usize].queued_bytes -= self.reqs[id as usize].size;
            if self.mesh() && self.backlog(s) && self.redirect(id) {
                continue;
            }
            self.start(id);
        }
        if s != 0 && self.mesh() {
            self.steal(s, None);
        }
    }

    fn rarest_queue(&self) -> bool {
        matches!(self.strat, Strategy::Mesh(_, _, true))
    }

    /// Whether `s` has queued entries (possibly cancelled ones).
    fn backlog(&self, s: u32) -> bool {
        let n = &self.nodes[s as usize];
        !n.queue.is_empty() || !n.groups.is_empty()
    }

    /// Takes the next live queued request off `s`: the oldest one, or with
    /// rarest-first service the oldest one for the object with the fewest
    /// holders.
    fn dequeue(&mut self, s: u32) -> Option<u32> {
        let reqs = &self.reqs;
        let n = &mut self.nodes[s as usize];
        if !matches!(self.strat, Strategy::Mesh(_, _, true)) {
            while let Some(id) = n.queue.pop_front() {
                if reqs[id as usize].state == QUEUED {
                    return Some(id);
                }
            }
            return None;
        }
        n.groups.retain_mut(|g| {
            while g.1.front().is_some_and(|id| reqs[*id as usize].state != QUEUED) {
                g.1.pop_front();
            }
            !g.1.is_empty()
        });
        let (htotal, busy) = (&self.htotal, &self.busy_obj);
        let best =
            n.groups.iter().enumerate().min_by_key(|(_, g)| (htotal[g.0 as usize] + busy[g.0 as usize], g.1[0]))?.0;
        let id = n.groups[best].1.pop_front().unwrap();
        if n.groups[best].1.is_empty() {
            n.groups.swap_remove(best);
        }
        Some(id)
    }

    /// When a request reaches the head of a source that still has a backlog,
    /// its destination moves it to another holder with a free upload slot if
    /// that is no slower, leaving the backlogged source for rarer objects.
    /// The caller has already taken the request off the source's queue.
    fn redirect(&mut self, id: u32) -> bool {
        let (s, d, o) = {
            let q = &self.reqs[id as usize];
            (q.src, q.dst, q.obj)
        };
        let Strategy::Mesh(_, policy, _) = self.strat else { return false };
        if !self.peers_avail(d, o) {
            return false;
        }
        self.candidates(d, o);
        let free: Vec<u32> = self
            .scratch
            .iter()
            .copied()
            .filter(|&h| h != s && h != d && self.nodes[h as usize].up.len() < self.nodes[h as usize].up_slots)
            .collect();
        if free.is_empty() {
            return false;
        }
        let topo = policy == Source::LoadTopo;
        let h = match policy {
            Source::Random => free[self.rng.below(free.len())],
            Source::Fastest => *free
                .iter()
                .max_by(|a, b| self.nodes[**a as usize].up_bps.total_cmp(&self.nodes[**b as usize].up_bps))
                .unwrap(),
            Source::Load | Source::LoadTopo => {
                *free.iter().min_by(|a, b| self.cost(**a, d, o, topo).total_cmp(&self.cost(**b, d, o, topo))).unwrap()
            }
        };
        if self.cost(h, d, o, topo) > self.cost(s, d, o, topo) {
            return false;
        }
        self.reqs[id as usize].state = CANCELLED;
        let nid = self.new_req(h, d, o);
        self.start(nid);
        self.rerouted += 1;
        true
    }

    /// A holder with free upload slots takes over requests queued at busier
    /// sources when that is expected to finish sooner.
    fn steal(&mut self, h: u32, only: Option<u32>) {
        if !self.live(h) {
            return;
        }
        let mut budget = self.nodes[h as usize].up_slots.saturating_sub(self.nodes[h as usize].up.len());
        if budget == 0 {
            return;
        }
        let objs: Vec<u32> = match only {
            Some(o) => vec![o],
            None => {
                let k = self.k;
                let mut v: Vec<u32> = self
                    .queued_objs
                    .iter()
                    .copied()
                    .filter(|o| self.st[h as usize * k + *o as usize] == HAVE)
                    .collect();
                // Rarest first, so the copies a holder hands out go where they
                // widen availability most.
                v.sort_by_key(|o| (self.htotal[*o as usize] + self.busy_obj[*o as usize], *o));
                v
            }
        };
        let topo = matches!(self.strat, Strategy::Mesh(_, Source::LoadTopo, _));
        for o in objs {
            if budget == 0 {
                break;
            }
            let scan = self.queued_by_obj[o as usize].len().min(4 * budget + 16);
            for _ in 0..scan {
                if budget == 0 {
                    break;
                }
                let Some(id) = self.queued_by_obj[o as usize].pop_front() else { break };
                let (state, s, d) = {
                    let q = &self.reqs[id as usize];
                    (q.state, q.src, q.dst)
                };
                if state != QUEUED {
                    continue;
                }
                if d == h || s == h || !self.reach(h, d) || self.topo_blocks(h, d, o) {
                    self.queued_by_obj[o as usize].push_back(id);
                    continue;
                }
                let old = self.cost(s, d, o, topo);
                let new = self.cost(h, d, o, topo);
                if new >= old {
                    self.queued_by_obj[o as usize].push_back(id);
                    continue;
                }
                self.reqs[id as usize].state = CANCELLED;
                self.nodes[s as usize].queued_bytes -= self.reqs[id as usize].size;
                let nid = self.new_req(h, d, o);
                self.start(nid);
                self.rerouted += 1;
                budget -= 1;
            }
            if self.queued_by_obj[o as usize].is_empty() {
                self.queued_objs.remove(&o);
            }
        }
    }

    /// Under load-topo, a cross-region holder is not used while the
    /// destination's own region has a live holder.
    fn topo_blocks(&self, h: u32, d: u32, o: u32) -> bool {
        let rd = self.nodes[d as usize].region;
        matches!(self.strat, Strategy::Mesh(_, Source::LoadTopo, _))
            && self.nodes[h as usize].region != rd
            && self.hcount[o as usize * self.regions + rd] > 0
    }

    /// Estimated seconds until `d` would hold `o` if it asked `s` now.
    fn cost(&self, s: u32, d: u32, o: u32, topo: bool) -> f64 {
        let sn = &self.nodes[s as usize];
        let dn = &self.nodes[d as usize];
        let size = self.sizes[o as usize] as f64;
        let wait = if sn.up.len() < sn.up_slots { 0.0 } else { (sn.queued_bytes + sn.busy_bytes) / sn.up_bps };
        let rtt = self.rtt(s, d);
        let mut rate = (sn.up_bps / (sn.up.len() + 1) as f64)
            .min(dn.down_bps / (dn.down.len() + 1) as f64)
            .min(self.loss_cap(rtt));
        let p = self.pair_of(s, d);
        if p != NONE {
            rate = rate.min(self.cfg.interregion_bps.unwrap() / (self.pair_flows[p as usize].len() + 1) as f64);
        }
        let c = wait + rtt + size / rate;
        if topo && sn.region != dn.region { c * self.cfg.topo_penalty } else { c }
    }

    fn abort(&mut self, id: u32, count: bool) {
        let (state, s, d, o, size) = {
            let q = &self.reqs[id as usize];
            (q.state, q.src, q.dst, q.obj, q.size)
        };
        match state {
            QUEUED => {
                self.nodes[s as usize].queued_bytes -= size;
            }
            BUSY => {
                let q = &self.reqs[id as usize];
                let rem = if self.now > q.last { q.remaining - q.rate * (self.now - q.last) } else { q.remaining };
                self.wasted += size - rem.max(0.0);
                self.unlink(id);
                self.pumps.push(s);
            }
            _ => return,
        }
        self.reqs[id as usize].state = CANCELLED;
        self.nodes[d as usize].inflight -= 1;
        self.inflight_obj[o as usize] -= 1;
        self.last_act[o as usize] = self.now;
        let i = d as usize * self.k + o as usize;
        if self.st[i] == REQUESTED {
            self.st[i] = PENDING;
            self.nodes[d as usize].pending.push(o);
        }
        if count {
            self.reassigned += 1;
        }
        self.wakes.push(d);
    }

    // -- scheduling ----------------------------------------------------------

    fn peers_avail(&self, d: u32, o: u32) -> bool {
        let rd = self.nodes[d as usize].region;
        (0..self.regions).any(|r| self.hcount[o as usize * self.regions + r] > 0 && self.region_reach(rd, r))
    }

    fn order_key(&self, d: u32, o: u32, order: Order) -> (u64, u64) {
        let o = o as usize;
        match order {
            Order::Sequential => (o as u64, 0),
            Order::Random => (hash3(self.cfg.seed, d as u64, o as u64), 0),
            Order::Rarest => (self.htotal[o] as u64, self.rank[o]),
            Order::Demand => (u64::MAX - self.needers[o] as u64, self.rank[o]),
        }
    }

    /// Picks the next (pending index, source) for `d`, if any.
    fn pick(&mut self, d: u32) -> Option<(usize, u32)> {
        let k = self.k;
        let pending = &self.nodes[d as usize].pending;
        match self.strat {
            Strategy::Full | Strategy::Direct => {
                if !self.origin_ok(d) {
                    return None;
                }
                let (i, _) = pending.iter().enumerate().min_by_key(|(_, o)| **o)?;
                Some((i, 0))
            }
            Strategy::Tree => {
                let p = self.nodes[d as usize].parent;
                if p == 0 {
                    if !self.origin_ok(d) {
                        return None;
                    }
                } else if !self.live(p) || !self.reach(p, d) {
                    return None;
                }
                let (i, _) = pending
                    .iter()
                    .enumerate()
                    .filter(|(_, o)| self.st[p as usize * k + **o as usize] == HAVE)
                    .min_by_key(|(_, o)| **o)?;
                Some((i, p))
            }
            Strategy::Mesh(order, _, _) => {
                let seed = self.nodes[d as usize].seed;
                let origin_ok = self.origin_ok(d);
                let mut best: Option<((u64, u64), usize, bool)> = None;
                for (i, &o) in pending.iter().enumerate() {
                    let peers = self.peers_avail(d, o);
                    if !peers {
                        let fallback = seed
                            || (self.inflight_obj[o as usize] == 0
                                && self.now - self.last_act[o as usize] >= self.cfg.stall);
                        if !(origin_ok && fallback) {
                            continue;
                        }
                    }
                    let key = self.order_key(d, o, order);
                    if best.is_none_or(|b| key < b.0) {
                        best = Some((key, i, peers));
                    }
                }
                let (_, i, peers) = best?;
                if !peers {
                    return Some((i, 0));
                }
                let o = pending[i];
                Some((i, self.choose_source(d, o)))
            }
        }
    }

    fn candidates(&mut self, d: u32, o: u32) {
        let c = self.cfg.candidates.max(1);
        let rd = self.nodes[d as usize].region;
        let topo = matches!(self.strat, Strategy::Mesh(_, Source::LoadTopo, _));
        self.scratch.clear();
        let lists: Vec<usize> = (0..self.regions).filter(|r| self.region_reach(rd, *r)).collect();
        if topo {
            // Same-region holders only, unless there are none.
            self.sample(o, &[rd], c);
            if self.scratch.is_empty() {
                let others: Vec<usize> = lists.iter().copied().filter(|r| *r != rd).collect();
                self.sample(o, &others, c);
            }
        } else {
            self.sample(o, &lists, c);
        }
        if self.scratch.is_empty() {
            // Sampling missed; take the first live holder.
            for &r in &lists {
                if let Some(&x) =
                    self.holders[o as usize * self.regions + r].iter().find(|x| self.live(**x) && **x != d)
                {
                    self.scratch.push(x);
                    return;
                }
            }
        }
    }

    fn sample(&mut self, o: u32, regions: &[usize], want: usize) {
        let base = o as usize * self.regions;
        let total: usize = regions.iter().map(|r| self.holders[base + r].len()).sum();
        if total == 0 {
            return;
        }
        let start = self.scratch.len();
        if total <= want * 2 {
            for &r in regions {
                for i in 0..self.holders[base + r].len() {
                    let x = self.holders[base + r][i];
                    if self.live(x) {
                        self.scratch.push(x);
                    }
                }
            }
            return;
        }
        for _ in 0..want * 4 {
            if self.scratch.len() - start >= want {
                break;
            }
            let mut i = self.rng.below(total);
            for &r in regions {
                let l = &self.holders[base + r];
                if i < l.len() {
                    let x = l[i];
                    if self.live(x) && !self.scratch[start..].contains(&x) {
                        self.scratch.push(x);
                    }
                    break;
                }
                i -= l.len();
            }
        }
    }

    fn choose_source(&mut self, d: u32, o: u32) -> u32 {
        self.candidates(d, o);
        let Strategy::Mesh(_, policy, _) = self.strat else { unreachable!() };
        let c = &self.scratch;
        match policy {
            Source::Random => c[self.rng.below(c.len())],
            Source::Fastest => {
                let mut best = c[0];
                for &x in c {
                    if self.nodes[x as usize].up_bps > self.nodes[best as usize].up_bps {
                        best = x;
                    }
                }
                best
            }
            Source::Load | Source::LoadTopo => {
                let topo = policy == Source::LoadTopo;
                let mut best = c[0];
                let mut bc = f64::INFINITY;
                for &x in c {
                    let v = self.cost(x, d, o, topo);
                    if v < bc {
                        bc = v;
                        best = x;
                    }
                }
                best
            }
        }
    }

    fn schedule(&mut self, d: u32) {
        if !self.live(d) {
            self.starved.remove(&d);
            return;
        }
        while self.nodes[d as usize].inflight < self.nodes[d as usize].max_down {
            match self.pick(d) {
                Some((i, s)) => self.dispatch(d, i, s),
                None => break,
            }
        }
        let n = &self.nodes[d as usize];
        if n.inflight < n.max_down && !n.pending.is_empty() {
            self.starved.insert(d);
            if self.mesh() && !self.tick_armed {
                self.tick_armed = true;
                self.push(self.now + TICK, Ev::Tick);
            }
        } else {
            self.starved.remove(&d);
        }
    }

    fn wake_starved(&mut self) {
        let list: Vec<u32> = self.starved.iter().copied().collect();
        self.wakes.extend(list);
    }

    // -- churn and faults ----------------------------------------------------

    fn set_counted(&mut self, x: u32, add: bool) {
        let k = self.k;
        let r = self.nodes[x as usize].region;
        for i in 0..self.needed.len() {
            let o = self.needed[i] as usize;
            if self.st[x as usize * k + o] == HAVE {
                if add {
                    self.hcount[o * self.regions + r] += 1;
                    self.htotal[o] += 1;
                } else {
                    self.hcount[o * self.regions + r] -= 1;
                    self.htotal[o] -= 1;
                }
            }
        }
    }

    fn take_offline(&mut self, x: u32, dead: bool) {
        let was_live = self.live(x);
        if dead {
            self.nodes[x as usize].dead = true;
        } else {
            self.nodes[x as usize].away = true;
        }
        // Requests this node was serving are reassigned by their
        // destinations; its own downloads are simply dropped.
        let out = std::mem::take(&mut self.nodes[x as usize].out);
        for id in out {
            self.abort(id, true);
        }
        let inn = std::mem::take(&mut self.nodes[x as usize].inn);
        for id in inn {
            self.abort(id, false);
        }
        self.nodes[x as usize].queue.clear();
        self.nodes[x as usize].groups.clear();
        if was_live {
            self.set_counted(x, false);
        }
        self.starved.remove(&x);
    }

    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Done(id, ver) => {
                let q = &self.reqs[id as usize];
                if q.state != BUSY || q.ver != ver {
                    return;
                }
                let (s, d, o, size) = (q.src, q.dst, q.obj, q.size);
                self.unlink(id);
                self.reqs[id as usize].state = DONE;
                self.reqs[id as usize].remaining = 0.0;
                if s == 0 {
                    self.origin_bytes += size;
                } else {
                    self.peer_bytes += size;
                }
                if self.nodes[s as usize].region != self.nodes[d as usize].region {
                    self.cross += size;
                }
                self.nodes[d as usize].inflight -= 1;
                self.inflight_obj[o as usize] -= 1;
                self.last_act[o as usize] = self.now;
                self.last_progress = self.now;
                self.st[d as usize * self.k + o as usize] = VERIFYING;
                self.push(self.now + size / self.cfg.verify_bps, Ev::Verified(d, o));
                self.pumps.push(s);
                self.wakes.push(d);
            }
            Ev::Verified(d, o) => self.verified(d, o),
            Ev::Tick => {
                self.tick_armed = false;
                self.wake_starved();
            }
            Ev::KillSeed => {
                if let Some(&x) = self.seeds.first()
                    && !self.nodes[x as usize].dead
                {
                    self.take_offline(x, true);
                    if self.nodes[x as usize].done_at.is_none() {
                        self.open -= 1;
                    }
                }
            }
            Ev::Leave(x) => {
                if self.nodes[x as usize].dead {
                    return;
                }
                self.take_offline(x, false);
                let t = self.now + self.rng.exp(self.cfg.churn_down);
                self.push(t, Ev::Return(x));
            }
            Ev::Return(x) => {
                if self.nodes[x as usize].dead {
                    return;
                }
                self.nodes[x as usize].away = false;
                self.set_counted(x, true);
                self.wakes.push(x);
                self.wake_starved();
                let t = self.now + self.rng.exp(1.0 / self.cfg.churn);
                self.push(t, Ev::Leave(x));
            }
            Ev::OutageStart => {
                self.origin_up = false;
                let ids: Vec<u32> = std::mem::take(&mut self.nodes[0].out);
                for id in ids {
                    self.abort(id, true);
                }
                self.nodes[0].queue.clear();
                self.nodes[0].groups.clear();
            }
            Ev::OutageEnd => {
                self.origin_up = true;
                self.wake_starved();
            }
            Ev::PartitionStart => {
                self.partitioned = true;
                for d in 1..self.nodes.len() {
                    let ids: Vec<u32> = self.nodes[d].inn.clone();
                    for id in ids {
                        let s = self.reqs[id as usize].src;
                        if self.reqs[id as usize].state <= BUSY && !self.reach(s, d as u32) {
                            self.abort(id, true);
                        }
                    }
                }
            }
            Ev::PartitionEnd => {
                self.partitioned = false;
                self.wake_starved();
            }
        }
    }

    fn verified(&mut self, d: u32, o: u32) {
        if self.nodes[d as usize].dead {
            return;
        }
        let (k, r) = (self.k, self.nodes[d as usize].region);
        self.st[d as usize * k + o as usize] = HAVE;
        self.last_progress = self.now;
        self.last_act[o as usize] = self.now;
        let hi = o as usize * self.regions + r;
        let first_here = self.hcount[hi] == 0;
        self.holders[hi].push(d);
        if !self.nodes[d as usize].away {
            self.hcount[hi] += 1;
            self.htotal[o as usize] += 1;
        }
        if self.own[d as usize * k + o as usize] {
            self.needers[o as usize] -= 1;
            let n = &mut self.nodes[d as usize];
            n.need_left -= 1;
            if n.need_left == 0 {
                n.done_at = Some(self.now);
                self.open -= 1;
            }
        }
        match self.strat {
            Strategy::Tree => {
                let ch = self.nodes[d as usize].children.clone();
                self.wakes.extend(ch.into_iter().filter(|c| self.starved.contains(c)));
            }
            Strategy::Mesh(..) => {
                if first_here {
                    self.wake_starved();
                }
                self.steal(d, Some(o));
            }
            _ => {}
        }
    }

    /// Runs the follow-up work an event caused, then reprices changed flows.
    fn flush(&mut self) {
        loop {
            if !self.pumps.is_empty() {
                let p = std::mem::take(&mut self.pumps);
                for s in p {
                    self.pump(s);
                }
                continue;
            }
            if !self.wakes.is_empty() {
                let w = std::mem::take(&mut self.wakes);
                for d in w {
                    self.schedule(d);
                }
                continue;
            }
            break;
        }
        let dirty = std::mem::take(&mut self.dirty);
        for &x in &dirty {
            self.dirty_flag[x as usize] = false;
            for i in 0..self.nodes[x as usize].up.len() {
                let id = self.nodes[x as usize].up[i];
                self.retime(id);
            }
            for i in 0..self.nodes[x as usize].down.len() {
                let id = self.nodes[x as usize].down[i];
                self.retime(id);
            }
        }
        self.dirty = dirty;
        self.dirty.clear();
        let mut pairs = std::mem::take(&mut self.dirty_pairs);
        pairs.sort_unstable();
        pairs.dedup();
        for &p in &pairs {
            for i in 0..self.pair_flows[p as usize].len() {
                let id = self.pair_flows[p as usize][i];
                self.retime(id);
            }
        }
    }

    fn run(&mut self) {
        let cfg = self.cfg;
        if let Some(t) = cfg.kill_seed_at {
            self.push(t, Ev::KillSeed);
        }
        if cfg.churn > 0.0 {
            for x in 1..self.nodes.len() as u32 {
                let t = self.rng.exp(1.0 / cfg.churn);
                self.push(t, Ev::Leave(x));
            }
        }
        if let Some((a, b)) = cfg.origin_outage {
            self.push(a, Ev::OutageStart);
            self.push(b, Ev::OutageEnd);
        }
        if let Some((_, a, b)) = cfg.partition {
            self.push(a, Ev::PartitionStart);
            self.push(b, Ev::PartitionEnd);
        }
        self.wakes.extend(1..self.nodes.len() as u32);
        self.flush();
        while self.open > 0 {
            let Some(Reverse((Time(t), _, ev))) = self.heap.pop() else { break };
            if t > cfg.max_time || t - self.last_progress > cfg.idle_limit {
                break;
            }
            self.now = t;
            self.events += 1;
            self.handle(ev);
            self.flush();
        }
    }
}

fn swap_out(list: &mut Vec<u32>, pos: u32) -> Option<u32> {
    let p = pos as usize;
    list.swap_remove(p);
    list.get(p).copied()
}

fn percentile(sorted: &[f64], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let i = ((p * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len()) - 1;
    Some(sorted[i])
}

/// Runs one simulation.
pub fn simulate(scenario: &str, cfg: &Config, strat: Strategy) -> Report {
    let wall = Instant::now();
    let mut sim = Sim::new(cfg, strat);
    sim.run();
    let k = sim.k;
    let mut times: Vec<f64> = Vec::new();
    let mut missing = 0u64;
    for d in 1..sim.nodes.len() {
        missing += (0..k).filter(|o| sim.own[d * k + o]).map(|o| sim.sizes[o]).sum::<u64>();
        if let Some(t) = sim.nodes[d].done_at {
            times.push(t);
        }
    }
    times.sort_by(f64::total_cmp);
    let failed = cfg.nodes - times.len();
    let (ob, pb, wb) = (sim.origin_bytes.round() as u64, sim.peer_bytes.round() as u64, sim.wasted.round() as u64);
    Report {
        kind: "simulation",
        scenario: scenario.into(),
        strategy: strat.name(),
        nodes: cfg.nodes,
        seeds: sim.seeds.len(),
        regions: sim.regions,
        origin_mbps: cfg.origin_bps * 8.0 / 1e6,
        objects: k,
        artifact_bytes: cfg.artifact_bytes,
        missing_bytes_per_node: if cfg.nodes > 0 { missing as f64 / cfg.nodes as f64 } else { 0.0 },
        completion_s: Completion {
            p50: percentile(&times, 0.5),
            p95: percentile(&times, 0.95),
            max: times.last().copied(),
        },
        origin_bytes: ob,
        peer_bytes: pb,
        total_bytes: ob + pb + wb,
        wasted_bytes: wb,
        cross_region_bytes: sim.cross.round() as u64,
        reassigned: sim.reassigned,
        rerouted: sim.rerouted,
        failed_nodes: failed,
        events: sim.events,
        simulated_s: sim.now,
        wall_s: wall.elapsed().as_secs_f64(),
        rng_seed: cfg.seed,
    }
}

// ---------------------------------------------------------------------------
// Command line

#[derive(clap::Args, Debug)]
pub struct SimArgs {
    /// Built-in scenario: challenge-a, challenge-b, challenge-c, challenge-d,
    /// challenge-e, scale, or custom (flags only)
    #[arg(long, default_value = "custom")]
    scenario: String,
    /// Comma-separated strategies: full, direct, tree, mesh:ORDER:SOURCE[:rq]
    /// with ORDER in sequential|random|rarest|demand, SOURCE in
    /// random|fastest|load|load-topo, and :rq for rarest-first service at
    /// sources (default first come, first served)
    #[arg(long)]
    strategies: Option<String>,
    /// Destinations (the origin is extra)
    #[arg(long)]
    nodes: Option<usize>,
    /// Seeds, assigned one per region round robin
    #[arg(long)]
    seeds: Option<usize>,
    /// Regions; destinations are assigned round robin, the origin is in region 0
    #[arg(long)]
    regions: Option<usize>,
    #[arg(long)]
    artifact_bytes: Option<u64>,
    /// Object size; the last object holds the remainder
    #[arg(long)]
    object_bytes: Option<u64>,
    /// Fraction of artifact bytes a node one release behind still holds
    #[arg(long)]
    reuse: Option<f64>,
    /// Split nodes into this many cohorts, 1..=G releases behind
    #[arg(long)]
    cohorts: Option<usize>,
    /// Destination download capacity, Mbit/s (default 1000)
    #[arg(long)]
    down_mbps: Option<f64>,
    /// Destination upload capacity, Mbit/s (default 1000)
    #[arg(long)]
    up_mbps: Option<f64>,
    /// Origin upload capacity, Mbit/s (default 1000; scale sweeps 1000 and 10000)
    #[arg(long)]
    origin_mbps: Option<f64>,
    /// Concurrent uploads the origin serves (default 64)
    #[arg(long)]
    origin_slots: Option<usize>,
    /// Concurrent downloads per destination
    #[arg(long)]
    max_downloads: Option<usize>,
    /// Concurrent uploads a peer serves; more requests queue
    #[arg(long)]
    peer_upload_slots: Option<usize>,
    /// RTT within a region, ms (default 1)
    #[arg(long)]
    rtt_local_ms: Option<f64>,
    /// RTT between regions, ms (default 70)
    #[arg(long)]
    rtt_cross_ms: Option<f64>,
    /// Capacity of each directed region pair, shared by its flows
    #[arg(long)]
    interregion_mbps: Option<f64>,
    /// Packet loss probability (caps each flow with the Mathis formula)
    #[arg(long)]
    loss: Option<f64>,
    /// Verification rate in MB/s
    #[arg(long)]
    verify_mbytes: Option<f64>,
    /// Tree fan-out
    #[arg(long)]
    fanout: Option<usize>,
    /// Seconds without progress on an object before non-seeds fall back to the origin
    #[arg(long)]
    stall: Option<f64>,
    /// Holders sampled per source choice
    #[arg(long)]
    candidates: Option<usize>,
    /// Cost multiplier for cross-region sources under load-topo
    #[arg(long)]
    topo_penalty: Option<f64>,
    /// Kill the first seed at this time (seconds)
    #[arg(long)]
    kill_seed_at: Option<f64>,
    /// Departures per node per second
    #[arg(long)]
    churn: Option<f64>,
    /// Mean seconds away after a departure
    #[arg(long)]
    churn_down: Option<f64>,
    /// Fraction of destinations whose capacities are divided by --slow-factor
    #[arg(long)]
    slow_fraction: Option<f64>,
    #[arg(long)]
    slow_factor: Option<f64>,
    /// START,END in seconds
    #[arg(long)]
    origin_outage: Option<String>,
    /// REGION,START,END
    #[arg(long)]
    partition: Option<String>,
    /// Random seed of the simulation
    #[arg(long)]
    seed: Option<u64>,
    /// Largest fleet in the scale sweep (adds 10000 when at least 10000)
    #[arg(long, default_value = "1000")]
    max_nodes: usize,
    /// Print one JSON object per run instead of tables
    #[arg(long)]
    json: bool,
    /// Also write results here as JSON lines
    #[arg(long)]
    out: Option<PathBuf>,
}

struct Group {
    title: String,
    cfg: Config,
    strategies: Vec<Strategy>,
}

fn strategies(list: &str) -> Vec<Strategy> {
    list.split(',').map(|s| Strategy::parse(s).unwrap_or_else(|e| panic!("{e}"))).collect()
}

fn parse_floats(s: &str, n: usize, what: &str) -> Vec<f64> {
    let v: Vec<f64> = s.split(',').map(|x| x.trim().parse().unwrap_or_else(|_| panic!("bad {what}: {s}"))).collect();
    assert_eq!(v.len(), n, "{what} expects {n} comma-separated values");
    v
}

fn apply(a: &SimArgs, c: &mut Config) {
    macro_rules! set {
        ($f:ident) => {
            if let Some(v) = a.$f {
                c.$f = v;
            }
        };
    }
    set!(nodes);
    set!(seeds);
    set!(regions);
    set!(artifact_bytes);
    set!(object_bytes);
    set!(reuse);
    set!(cohorts);
    set!(origin_slots);
    set!(max_downloads);
    set!(peer_upload_slots);
    set!(loss);
    set!(fanout);
    set!(stall);
    set!(candidates);
    set!(topo_penalty);
    set!(churn);
    set!(churn_down);
    set!(slow_fraction);
    set!(slow_factor);
    set!(seed);
    if let Some(v) = a.down_mbps {
        c.down_bps = mbit(v);
    }
    if let Some(v) = a.up_mbps {
        c.up_bps = mbit(v);
    }
    if let Some(v) = a.origin_mbps {
        c.origin_bps = mbit(v);
    }
    if let Some(v) = a.rtt_local_ms {
        c.rtt_local = v / 1000.0;
    }
    if let Some(v) = a.rtt_cross_ms {
        c.rtt_cross = v / 1000.0;
    }
    if let Some(v) = a.interregion_mbps {
        c.interregion_bps = Some(mbit(v));
    }
    if let Some(v) = a.verify_mbytes {
        c.verify_bps = v * 1e6;
    }
    if a.kill_seed_at.is_some() {
        c.kill_seed_at = a.kill_seed_at;
    }
    if let Some(s) = &a.origin_outage {
        let v = parse_floats(s, 2, "--origin-outage");
        c.origin_outage = Some((v[0], v[1]));
    }
    if let Some(s) = &a.partition {
        let v = parse_floats(s, 3, "--partition");
        c.partition = Some((v[0] as usize, v[1], v[2]));
    }
}

const MESH_SET: &str = "mesh:sequential:random,mesh:random:random,mesh:rarest:random,mesh:rarest:fastest,\
mesh:rarest:load,mesh:demand:load,mesh:rarest:load:rq,mesh:demand:load:rq";

fn groups(a: &SimArgs) -> Vec<Group> {
    let mut base = Config::default();
    let (title, list): (&str, String) = match a.scenario.as_str() {
        "challenge-a" => {
            base.nodes = 1000;
            base.object_bytes = MIB;
            base.reuse = 0.99;
            (
                "challenge-a: 1 GB artifact, ~10 MB missing per node, 1,000 destinations",
                format!("full,direct,tree,{MESH_SET}"),
            )
        }
        "challenge-b" => {
            ("challenge-b: 1 GB artifact, cold caches, 100 destinations", format!("full,direct,tree,{MESH_SET}"))
        }
        "challenge-c" => {
            base.kill_seed_at = Some(5.0);
            (
                "challenge-c: as challenge-b, first seed killed at t=5 s",
                "direct,tree,mesh:sequential:random,mesh:rarest:random,mesh:rarest:load,mesh:demand:load,mesh:rarest:load:rq"
                    .into(),
            )
        }
        "challenge-d" => {
            base.nodes = 300;
            base.regions = 3;
            base.seeds = 3;
            base.reuse = 0.9;
            base.rtt_cross = 0.070;
            base.interregion_bps = Some(mbit(200.0));
            base.loss = 1e-4;
            (
                "challenge-d: 3 regions, 70 ms cross-region RTT, 200 Mbit/s per region pair, 0.01% loss, ~100 MB missing, 300 destinations",
                "direct,tree,mesh:rarest:random,mesh:rarest:load,mesh:rarest:load-topo,mesh:rarest:load:rq,mesh:rarest:load-topo:rq"
                    .into(),
            )
        }
        "challenge-e" => {
            base.nodes = 400;
            base.cohorts = 4;
            base.reuse = 0.97;
            (
                "challenge-e: 4 cohorts 1..4 releases behind (~30 MB changed per release), 400 destinations",
                "direct,tree,mesh:sequential:load,mesh:random:load,mesh:rarest:load,mesh:demand:load,mesh:rarest:load:rq".into(),
            )
        }
        "scale" => {
            base.reuse = 0.9;
            ("scale", "direct,mesh:rarest:load,mesh:rarest:load:rq".into())
        }
        "custom" => ("custom", "direct,mesh:rarest:load".into()),
        other => panic!("unknown scenario {other:?}"),
    };
    let list = a.strategies.clone().unwrap_or(list);
    let strategies = strategies(&list);
    if a.scenario == "scale" {
        let mut sizes = vec![1, 2, 5, 10, 25, 50, 100, 250, 500, 1000];
        sizes.retain(|n| *n <= a.max_nodes);
        if a.max_nodes >= 10000 {
            sizes.push(10000);
        }
        // Without an explicit origin rate, sweep a modest and a fast origin:
        // a fast origin is where direct downloads can beat a mesh.
        let origins = match a.origin_mbps {
            Some(m) => vec![m],
            None => vec![1000.0, 10000.0],
        };
        let mut out = Vec::new();
        for m in origins {
            for &n in &sizes {
                let mut cfg = base.clone();
                apply(a, &mut cfg);
                cfg.origin_bps = mbit(m);
                cfg.nodes = n;
                cfg.seeds = cfg.seeds.min(n);
                out.push(Group {
                    title: format!("scale: {n} destinations, origin {m} Mbit/s, 1 GB artifact, ~100 MB missing"),
                    cfg,
                    strategies: strategies.clone(),
                });
            }
        }
        return out;
    }
    apply(a, &mut base);
    vec![Group { title: title.into(), cfg: base, strategies }]
}

fn mb(b: f64) -> String {
    format!("{:.1}", b / 1e6)
}

fn secs(v: Option<f64>) -> String {
    v.map(|x| format!("{x:.2}")).unwrap_or_else(|| "-".into())
}

fn describe(c: &Config) -> String {
    let mut s = format!(
        "nodes {}, seeds {}, regions {}, artifact {} MB in {} B objects, reuse {}, cohorts {}, down/up {}/{} Mbit/s, \
origin {} Mbit/s x {} slots, peer slots {}, downloads {}, RTT {}/{} ms, verify {} MB/s, stall {} s, rng seed {}",
        c.nodes,
        c.seeds,
        c.regions,
        mb(c.artifact_bytes as f64),
        c.object_bytes,
        c.reuse,
        c.cohorts,
        c.down_bps * 8.0 / 1e6,
        c.up_bps * 8.0 / 1e6,
        c.origin_bps * 8.0 / 1e6,
        c.origin_slots,
        c.peer_upload_slots,
        c.max_downloads,
        c.rtt_local * 1e3,
        c.rtt_cross * 1e3,
        c.verify_bps / 1e6,
        c.stall,
        c.seed,
    );
    if let Some(b) = c.interregion_bps {
        s += &format!(", inter-region {} Mbit/s", b * 8.0 / 1e6);
    }
    if c.loss > 0.0 {
        s += &format!(", loss {}", c.loss);
    }
    if let Some(t) = c.kill_seed_at {
        s += &format!(", seed killed at {t} s");
    }
    if c.churn > 0.0 {
        s += &format!(", churn {}/s (mean {} s away)", c.churn, c.churn_down);
    }
    if c.slow_fraction > 0.0 {
        s += &format!(", {} of nodes slowed {}x", c.slow_fraction, c.slow_factor);
    }
    if let Some((a, b)) = c.origin_outage {
        s += &format!(", origin outage {a}-{b} s");
    }
    if let Some((r, a, b)) = c.partition {
        s += &format!(", region {r} partitioned {a}-{b} s");
    }
    s
}

fn print_table(rows: &[Report]) {
    println!(
        "| strategy | missing/node MB | p50 s | p95 s | max s | origin MB | peer MB | cross-region MB | wasted MB | reassigned | rerouted | failed | events | wall s |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|");
    for r in rows {
        println!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {:.3} |",
            r.strategy,
            mb(r.missing_bytes_per_node),
            secs(r.completion_s.p50),
            secs(r.completion_s.p95),
            secs(r.completion_s.max),
            mb(r.origin_bytes as f64),
            mb(r.peer_bytes as f64),
            mb(r.cross_region_bytes as f64),
            mb(r.wasted_bytes as f64),
            r.reassigned,
            r.rerouted,
            r.failed_nodes,
            r.events,
            r.wall_s
        );
    }
}

pub fn main(a: SimArgs) {
    let groups = groups(&a);
    let mut out = a.out.as_ref().map(|p| std::fs::File::create(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())));
    if !a.json {
        println!(
            "Simulated results: the numbers below come from a discrete-event model of WebSnap distribution, not from measurements."
        );
    }
    let mut scale_rows: Vec<Report> = Vec::new();
    for g in &groups {
        let mut rows = Vec::new();
        for &s in &g.strategies {
            let r = simulate(&a.scenario, &g.cfg, s);
            let line = serde_json::to_string(&r).unwrap();
            if a.json {
                println!("{line}");
            }
            if let Some(f) = out.as_mut() {
                writeln!(f, "{line}").unwrap();
            }
            rows.push(r);
        }
        if !a.json {
            println!("\n## {}\n\n{}\n", g.title, describe(&g.cfg));
            print_table(&rows);
        }
        scale_rows.extend(rows);
    }
    if !a.json && a.scenario == "scale" {
        println!("\n## scale summary (fleet completion = max completion time)\n");
        let names: Vec<String> = groups[0].strategies.iter().map(|s| s.name()).collect();
        let head: Vec<String> = names.iter().map(|n| format!("{n} max s")).collect();
        let head_o: Vec<String> = names.iter().map(|n| format!("{n} origin MB")).collect();
        println!(
            "| origin Mbit/s | nodes | {} | {} | fastest | slowest/fastest |",
            head.join(" | "),
            head_o.join(" | ")
        );
        println!("|---:|---:|{}---|---:|", "---:|".repeat(2 * names.len()));
        for chunk in scale_rows.chunks(names.len()) {
            let t: Vec<f64> = chunk.iter().map(|r| r.completion_s.max.unwrap_or(f64::INFINITY)).collect();
            let best = (0..t.len()).min_by(|a, b| t[*a].total_cmp(&t[*b])).unwrap();
            let worst = t.iter().copied().fold(0.0, f64::max);
            let ties = t.iter().filter(|x| (**x - t[best]).abs() <= 1e-9 * t[best]).count();
            let fastest = if ties == t.len() { "tie".to_string() } else { chunk[best].strategy.clone() };
            println!(
                "| {} | {} | {} | {} | {} | {:.2}x |",
                chunk[0].origin_mbps,
                chunk[0].nodes,
                chunk.iter().map(|r| secs(r.completion_s.max)).collect::<Vec<_>>().join(" | "),
                chunk.iter().map(|r| mb(r.origin_bytes as f64)).collect::<Vec<_>>().join(" | "),
                fastest,
                worst / t[best]
            );
        }
    }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn small() -> Config {
        Config { nodes: 30, artifact_bytes: 200 * MIB, object_bytes: 4 * MIB, reuse: 0.8, ..Config::default() }
    }

    fn mesh() -> Strategy {
        Strategy::Mesh(Order::Rarest, Source::Load, false)
    }

    fn needed_bytes(c: &Config, s: Strategy) -> u64 {
        let sim = Sim::new(c, s);
        let k = sim.k;
        (1..=c.nodes).map(|d| (0..k).filter(|o| sim.own[d * k + o]).map(|o| sim.sizes[o]).sum::<u64>()).sum()
    }

    fn strip(mut r: Report) -> Report {
        r.wall_s = 0.0;
        r
    }

    #[test]
    fn deterministic() {
        let c = Config { churn: 0.01, slow_fraction: 0.2, slow_factor: 4.0, ..small() };
        for s in [
            Strategy::Direct,
            Strategy::Tree,
            mesh(),
            Strategy::Mesh(Order::Random, Source::Random, false),
            Strategy::Mesh(Order::Rarest, Source::Load, true),
        ] {
            assert_eq!(strip(simulate("t", &c, s)), strip(simulate("t", &c, s)));
        }
        let other = simulate("t", &Config { seed: 2, ..c.clone() }, mesh());
        assert_ne!(strip(other), strip(simulate("t", &c, mesh())));
    }

    #[test]
    fn bytes_conserved() {
        let c = Config { cohorts: 3, regions: 2, ..small() };
        for s in [
            Strategy::Direct,
            mesh(),
            Strategy::Mesh(Order::Sequential, Source::Random, false),
            Strategy::Mesh(Order::Demand, Source::LoadTopo, false),
            Strategy::Mesh(Order::Rarest, Source::Fastest, true),
        ] {
            let r = simulate("t", &c, s);
            assert_eq!(r.failed_nodes, 0, "{}", r.strategy);
            assert_eq!(r.wasted_bytes, 0);
            assert_eq!(r.origin_bytes + r.peer_bytes, needed_bytes(&c, s), "{}", r.strategy);
        }
        // A tree relays objects a parent does not need itself.
        let r = simulate("t", &c, Strategy::Tree);
        assert_eq!(r.failed_nodes, 0);
        assert!(r.origin_bytes + r.peer_bytes >= needed_bytes(&c, Strategy::Tree));
    }

    #[test]
    fn direct_and_full_origin_bytes() {
        let c = small();
        let r = simulate("t", &c, Strategy::Direct);
        assert_eq!(r.origin_bytes, needed_bytes(&c, Strategy::Direct));
        assert_eq!(r.peer_bytes, 0);
        let r = simulate("t", &c, Strategy::Full);
        assert_eq!(r.origin_bytes, c.nodes as u64 * c.artifact_bytes);
    }

    #[test]
    fn single_node_direct_equals_mesh() {
        let c = Config { nodes: 1, ..small() };
        let d = simulate("t", &c, Strategy::Direct);
        for src in [Source::Random, Source::Load] {
            let m = simulate("t", &c, Strategy::Mesh(Order::Sequential, src, false));
            assert_eq!(d.completion_s, m.completion_s);
            assert_eq!((d.origin_bytes, d.peer_bytes), (m.origin_bytes, m.peer_bytes));
        }
    }

    #[test]
    fn seed_kill_recovers() {
        let c = Config { reuse: 0.0, kill_seed_at: Some(2.0), ..small() };
        for s in [
            mesh(),
            Strategy::Mesh(Order::Sequential, Source::Random, false),
            Strategy::Mesh(Order::Demand, Source::Load, false),
            Strategy::Mesh(Order::Rarest, Source::Load, true),
        ] {
            let r = simulate("t", &c, s);
            assert_eq!(r.failed_nodes, 1, "{}", r.strategy);
            assert!(r.reassigned > 0, "{}", r.strategy);
        }
    }

    #[test]
    fn faults_complete() {
        let c = Config {
            regions: 2,
            origin_outage: Some((0.2, 2.0)),
            partition: Some((1, 0.5, 3.0)),
            churn: 0.05,
            ..small()
        };
        for s in [Strategy::Direct, mesh(), Strategy::Mesh(Order::Rarest, Source::LoadTopo, false)] {
            let r = simulate("t", &c, s);
            assert_eq!(r.failed_nodes, 0, "{}", r.strategy);
        }
    }

    #[test]
    fn strategy_names_round_trip() {
        for s in ["full", "direct", "tree", "mesh:rarest:load-topo", "mesh:sequential:random", "mesh:demand:fastest:rq"]
        {
            assert_eq!(Strategy::parse(s).unwrap().name(), s);
        }
    }
}
