//! WebSnap benchmark harness. See `benchmarks/README.md`.

mod dataset;
mod netem;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use clap::Parser;
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(about = "Reproducible WebSnap benchmarks")]
enum Cli {
    /// Generate a synthetic web release
    Gen {
        dir: PathBuf,
        #[arg(long, default_value = "1000000000")]
        size: u64,
        #[arg(long, default_value = "1")]
        seed: u64,
    },
    /// Apply source-like edits to a release, as a rebuild would
    Mutate {
        dir: PathBuf,
        #[arg(long, default_value = "1")]
        edits: u32,
        #[arg(long, default_value = "2")]
        seed: u64,
    },
    /// Run a TCP link emulator in the foreground
    Netem {
        #[arg(long)]
        target: String,
        #[arg(long, default_value = "20")]
        rtt_ms: u64,
        #[arg(long, default_value = "100")]
        mbps: f64,
        /// Print the total bytes carried so far every this many milliseconds
        #[arg(long)]
        report_ms: Option<u64>,
    },
    /// Run the benchmark suite
    Suite(SuiteArgs),
}

#[derive(clap::Args)]
struct SuiteArgs {
    /// Scratch directory (must be empty or absent)
    #[arg(long)]
    work: PathBuf,
    /// websnap executable under test
    #[arg(long)]
    websnap: PathBuf,
    #[arg(long, default_value = "1000000000")]
    size: u64,
    #[arg(long, default_value = "5")]
    reps: usize,
    /// Source edits between the two releases
    #[arg(long, default_value = "1")]
    edits: u32,
    /// SSH server (user@host:port) for network scenarios; omit to skip them
    #[arg(long)]
    ssh: Option<String>,
    /// Private key for the SSH server
    #[arg(long)]
    ssh_key: Option<PathBuf>,
    #[arg(long, default_value = "20")]
    rtt_ms: u64,
    #[arg(long, default_value = "100")]
    mbps: f64,
    /// Write results as JSON here
    #[arg(long)]
    out: Option<PathBuf>,
    /// Comma-separated scenario groups: local,network
    #[arg(long, default_value = "local,network")]
    groups: String,
}

fn main() {
    match Cli::parse() {
        Cli::Gen { dir, size, seed } => dataset::generate(&dir, size, seed),
        Cli::Mutate { dir, edits, seed } => dataset::mutate(&dir, edits, seed),
        Cli::Netem { target, rtt_ms, mbps, report_ms } => {
            let p = netem::start(target, link(rtt_ms, mbps));
            println!("listening on 127.0.0.1:{}", p.port);
            let Some(ms) = report_ms else {
                loop {
                    std::thread::sleep(Duration::from_secs(3600));
                }
            };
            let start = Instant::now();
            loop {
                std::thread::sleep(Duration::from_millis(ms.max(1)));
                let bytes = p.bytes.load(std::sync::atomic::Ordering::Relaxed);
                println!("{} {bytes}", start.elapsed().as_millis());
                let _ = std::io::stdout().flush();
            }
        }
        Cli::Suite(a) => suite(a),
    }
}

fn link(rtt_ms: u64, mbps: f64) -> netem::Link {
    netem::Link { one_way: Duration::from_micros(rtt_ms * 500), rate: mbps * 1e6 / 8.0 }
}

#[derive(Serialize, Clone, Default)]
struct Sample {
    seconds: f64,
    cpu_seconds: Option<f64>,
    peak_rss_kb: Option<u64>,
    wire_bytes: Option<u64>,
    detail: Option<Value>,
}

#[derive(Serialize)]
struct Scenario {
    group: String,
    name: String,
    tool: String,
    notes: String,
    samples: Vec<Sample>,
    median_seconds: f64,
    min_seconds: f64,
    max_seconds: f64,
    median_wire_bytes: Option<u64>,
}

/// Runs a shell-free command, measuring wall time and, when GNU time is
/// available, CPU time and peak RSS.
fn measure(cmd: &[String], cwd: &Path) -> (Sample, String) {
    let gnu_time = Path::new("/usr/bin/time").exists();
    let stats = cwd.join(".bench-time");
    let mut c = if gnu_time {
        let mut c = Command::new("/usr/bin/time");
        c.args(["-q", "-f", "%U %S %M", "-o"]).arg(&stats).args(cmd);
        c
    } else {
        let mut c = Command::new(&cmd[0]);
        c.args(&cmd[1..]);
        c
    };
    c.current_dir(cwd);
    let start = Instant::now();
    let out = c.output().unwrap_or_else(|e| panic!("running {cmd:?}: {e}"));
    let seconds = start.elapsed().as_secs_f64();
    if !out.status.success() {
        panic!("{cmd:?} failed: {}\n{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    }
    let mut s = Sample { seconds, ..Default::default() };
    if gnu_time {
        if let Ok(t) = std::fs::read_to_string(&stats) {
            let f: Vec<&str> = t.split_whitespace().collect();
            if f.len() == 3 {
                s.cpu_seconds = Some(f[0].parse::<f64>().unwrap_or(0.0) + f[1].parse::<f64>().unwrap_or(0.0));
                s.peak_rss_kb = f[2].parse().ok();
            }
        }
        let _ = std::fs::remove_file(&stats);
    }
    (s, String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sh(script: &str, cwd: &Path) -> (Sample, String) {
    measure(&["sh".into(), "-c".into(), script.into()], cwd)
}

fn run(cmd: &str, cwd: &Path) {
    let st = Command::new("sh").arg("-c").arg(cmd).current_dir(cwd).status().unwrap();
    assert!(st.success(), "{cmd} failed");
}

fn summarize(group: &str, name: &str, tool: &str, notes: &str, samples: Vec<Sample>) -> Scenario {
    let mut t: Vec<f64> = samples.iter().map(|s| s.seconds).collect();
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut w: Vec<u64> = samples.iter().filter_map(|s| s.wire_bytes).collect();
    w.sort();
    let sc = Scenario {
        group: group.into(),
        name: name.into(),
        tool: tool.into(),
        notes: notes.into(),
        median_seconds: median(&t),
        min_seconds: t[0],
        max_seconds: *t.last().unwrap(),
        median_wire_bytes: (!w.is_empty()).then(|| w[w.len() / 2]),
        samples,
    };
    eprintln!(
        "{:<9} {:<34} {:<16} median {:>8.3} s  [{:.3}, {:.3}]{}",
        sc.group,
        sc.name,
        sc.tool,
        sc.median_seconds,
        sc.min_seconds,
        sc.max_seconds,
        sc.median_wire_bytes.map(|b| format!("  wire {}", human(b))).unwrap_or_default()
    );
    sc
}

fn median(v: &[f64]) -> f64 {
    let n = v.len();
    if n % 2 == 1 { v[n / 2] } else { (v[n / 2 - 1] + v[n / 2]) / 2.0 }
}

fn human(b: u64) -> String {
    if b < 10 * 1024 {
        format!("{b} B")
    } else if b < 10 << 20 {
        format!("{:.1} KiB", b as f64 / 1024.0)
    } else {
        format!("{:.1} MiB", b as f64 / 1048576.0)
    }
}

fn first_line(cmd: &str, arg: &str) -> String {
    Command::new(cmd)
        .arg(arg)
        .output()
        .map(|o| {
            let s = if o.stdout.is_empty() { o.stderr } else { o.stdout };
            String::from_utf8_lossy(&s).lines().next().unwrap_or("").to_string()
        })
        .unwrap_or_else(|_| "unavailable".into())
}

fn environment(a: &SuiteArgs) -> Value {
    let cpu = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|c| {
            c.lines()
                .find(|l| l.starts_with("model name"))
                .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
        })
        .unwrap_or_default();
    let fs = Command::new("stat")
        .args(["-f", "-c", "%T"])
        .arg(&a.work)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    json!({
        "cpu": cpu,
        "cores": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        "kernel": first_line("uname", "-sr"),
        "filesystem": fs,
        "websnap": first_line(a.websnap.to_str().unwrap(), "--version"),
        "rsync": first_line("rsync", "--version"),
        "zstd": first_line("zstd", "-V"),
        "ssh": first_line("ssh", "-V"),
        "tar": first_line("tar", "--version"),
        "size": a.size,
        "edits": a.edits,
        "reps": a.reps,
        "link": {"rtt_ms": a.rtt_ms, "mbps": a.mbps, "emulation": "userspace TCP proxy (benchmarks/src/netem.rs)"},
    })
}

fn suite(a: SuiteArgs) {
    let w = std::fs::canonicalize(a.websnap.clone()).expect("websnap executable");
    std::fs::create_dir_all(&a.work).unwrap();
    let work = std::fs::canonicalize(&a.work).unwrap();
    let ws = w.to_str().unwrap().to_string();
    let groups: Vec<&str> = a.groups.split(',').collect();
    let mut results = Vec::new();

    eprintln!("generating {} byte release and a {}-edit successor", a.size, a.edits);
    if !work.join("v1").exists() {
        dataset::generate(&work.join("v1"), a.size, 1);
    }
    run("rm -rf v2 && cp -a v1 v2", &work);
    dataset::mutate(&work.join("v2"), a.edits, 2);
    let (_, du) = sh("du -sb v1 | cut -f1; find v1 -type f | wc -l", &work);
    eprintln!("v1: {}", du.split_whitespace().collect::<Vec<_>>().join(" bytes, ") + " files");

    let ws_json = |store: &str, args: &str| format!("{ws} --store {store} --json {args}");
    let parse =
        |out: &str| -> Value { out.lines().last().and_then(|l| serde_json::from_str(l).ok()).unwrap_or(Value::Null) };

    if groups.contains(&"local") {
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -rf st && sync", &work);
            let (mut x, out) = sh(&ws_json("st", "pack v1 --name v1"), &work);
            x.detail = Some(parse(&out));
            s.push(x);
        }
        results.push(summarize("local", "pack, cold store", "websnap", "durable", s));
        let mut s = Vec::new();
        for _ in 0..a.reps {
            let (x, _) = sh(&ws_json("st", "pack v1"), &work);
            s.push(x);
        }
        results.push(summarize("local", "pack, unchanged (rescan)", "websnap", "reads and hashes all content", s));
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run(&format!("{ws} --store st2 -q pack v1"), &work);
            let (mut x, out) = sh(&ws_json("st2", "pack v2"), &work);
            x.detail = Some(parse(&out));
            s.push(x);
            run("rm -rf st2", &work);
        }
        results.push(summarize("local", "pack, next release", "websnap", "store holds previous release", s));
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -rf out && sync", &work);
            let (x, _) = sh(&ws_json("st", "restore v1 -o out"), &work);
            s.push(x);
        }
        results.push(summarize("local", "restore", "websnap", "verified, durable, atomic", s));
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -rf r && sync", &work);
            s.push(sh("rsync -a v1/ r/", &work).0);
        }
        results.push(summarize("local", "copy tree", "rsync -a", "no verification", s));
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -f x.tzst && sync", &work);
            s.push(sh("tar -cf - v1 | zstd -q -3 -T0 -o x.tzst", &work).0);
        }
        results.push(summarize("local", "archive", "tar | zstd -3 -T0", "", s));
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -rf x && mkdir x && sync", &work);
            s.push(sh("zstd -dc x.tzst | tar -xf - -C x", &work).0);
        }
        results.push(summarize("local", "extract", "tar | zstd -d", "no verification", s));
        run("rm -rf out r x x.tzst", &work);
    }

    if groups.contains(&"network") {
        if let Some(ssh) = &a.ssh {
            network(&a, &work, &ws, ssh, &mut results);
        } else {
            eprintln!("skipping network scenarios: --ssh not given");
        }
    }

    let doc = json!({"environment": environment(&a), "results": results});
    if let Some(out) = &a.out {
        std::fs::write(out, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
    }
    print_markdown(&results);
}

fn network(a: &SuiteArgs, work: &Path, ws: &str, ssh: &str, results: &mut Vec<Scenario>) {
    let (userhost, port) = ssh.rsplit_once(':').expect("--ssh user@host:port");
    let proxy = netem::start(format!("{}:{port}", userhost.rsplit('@').next().unwrap()), link(a.rtt_ms, a.mbps));
    let key = a.ssh_key.as_ref().map(|k| format!("-i {}", k.display())).unwrap_or_default();
    let ssh_cmd = format!(
        "ssh {key} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -p {}",
        proxy.port
    );
    let remote = work.join("remote");
    let rp = remote.to_str().unwrap();
    let env = format!("WEBSNAP_SSH='{ssh_cmd}' WEBSNAP_REMOTE_COMMAND={ws}");
    let dest = format!("ssh://{userhost}:{}{rp}/site", proxy.port);
    let label = format!("{} ms RTT, {} Mbit/s", a.rtt_ms, a.mbps);
    // Two older releases, so that a destination can hold as many release
    // directories as it keeps by default before v2 arrives.
    for (i, seed) in [(1, 3), (2, 4)] {
        let d = work.join(format!("old{i}"));
        if !d.exists() {
            run(&format!("cp -a v1 old{i}"), work);
            dataset::mutate(&d, a.edits, seed);
        }
    }
    run(
        &format!("rm -rf src && for v in old1 old2 v1 v2; do {ws} --store src -q pack $v --name $v || exit 1; done"),
        work,
    );

    let mut measure_net = |name: &str, tool: &str, notes: &str, setup: &str, cmd: &str| {
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run(setup, work);
            run("sync", work);
            let before = proxy.bytes.load(std::sync::atomic::Ordering::Relaxed);
            let (mut x, out) = sh(cmd, work);
            x.wire_bytes = Some(proxy.bytes.load(std::sync::atomic::Ordering::Relaxed) - before);
            x.detail = out.lines().last().and_then(|l| serde_json::from_str(l).ok());
            s.push(x);
        }
        results.push(summarize("network", name, tool, &format!("{label}; {notes}"), s));
    };

    let tar_cold = format!(
        "tar -cf - -C v1 . | zstd -q -3 -T0 | {ssh_cmd} {userhost} 'mkdir -p {rp}/tar && zstd -dcq | tar -xf - -C {rp}/tar'"
    );
    measure_net(
        "cold distribution",
        "websnap push",
        "fresh SSH connection; verified and activated",
        &format!("rm -rf {rp}"),
        &format!("{env} {ws} --store src --json push v1 {dest} --activate"),
    );
    measure_net(
        "cold distribution",
        "rsync -az over ssh",
        "no end-to-end verification",
        &format!("rm -rf {rp} && mkdir -p {rp}"),
        &format!("rsync -az -e \"{ssh_cmd}\" v1/ {userhost}:{rp}/rsync/"),
    );
    measure_net("cold distribution", "tar | zstd | ssh", "no verification", &format!("rm -rf {rp}"), &tar_cold);

    let ws_setup = format!("rm -rf {rp} && {ws} --store src -q push v1 {rp}/site --activate");
    let ws_steady = format!(
        "rm -rf {rp} && for v in old1 old2 v1; do {ws} --store src -q push $v {rp}/site --activate || exit 1; done"
    );
    measure_net(
        "next release (1 GB challenge)",
        "websnap push",
        "destination has v1 active and two older releases (the default 3 kept); v2 verified and activated",
        &ws_steady,
        &format!("{env} {ws} --store src --json push v2 {dest} --activate"),
    );
    measure_net(
        "next release, no older release directory",
        "websnap push",
        "destination has only v1; v2 written in full, verified and activated",
        &ws_setup,
        &format!("{env} {ws} --store src --json push v2 {dest} --activate"),
    );
    measure_net(
        "next release, content only",
        "websnap push",
        "destination store has v1; v2 verified in store, not materialized",
        &ws_setup,
        &format!("{env} {ws} --store src --json push v2 {dest}"),
    );
    let rs_setup = format!("rm -rf {rp} && mkdir -p {rp} && cp -a v1 {rp}/rsync");
    measure_net(
        "next release (1 GB challenge)",
        "rsync -az --delete",
        "in place, not atomic, size+mtime quick check",
        &rs_setup,
        &format!("rsync -az --delete -e \"{ssh_cmd}\" v2/ {userhost}:{rp}/rsync/"),
    );
    measure_net(
        "next release (1 GB challenge)",
        "rsync -az --delete -c",
        "in place, not atomic, full checksums",
        &rs_setup,
        &format!("rsync -az --delete -c -e \"{ssh_cmd}\" v2/ {userhost}:{rp}/rsync/"),
    );
    let ws_setup2 = format!("rm -rf {rp} && {ws} --store src -q push v2 {rp}/site --activate");
    measure_net(
        "identical release",
        "websnap push",
        "already active",
        &ws_setup2,
        &format!("{env} {ws} --store src --json push v2 {dest} --activate"),
    );
    let rs_setup2 = format!("rm -rf {rp} && mkdir -p {rp} && cp -a v2 {rp}/rsync");
    measure_net(
        "identical release",
        "rsync -az --delete",
        "quick check",
        &rs_setup2,
        &format!("rsync -az --delete -e \"{ssh_cmd}\" v2/ {userhost}:{rp}/rsync/"),
    );
    let (sample, _) = sh(&format!("{ssh_cmd} {userhost} true"), work);
    results.push(summarize("network", "SSH connection setup", "ssh true", &label, vec![sample]));
    run(&format!("rm -rf {rp} src"), work);
}

fn print_markdown(results: &[Scenario]) {
    println!("| Group | Scenario | Tool | Median (s) | Min–max (s) | Wire bytes | Notes |");
    println!("|---|---|---|---:|---:|---:|---|");
    for r in results {
        println!(
            "| {} | {} | {} | {:.3} | {:.3}–{:.3} | {} | {} |",
            r.group,
            r.name,
            r.tool,
            r.median_seconds,
            r.min_seconds,
            r.max_seconds,
            r.median_wire_bytes.map(human).unwrap_or_else(|| "–".into()),
            r.notes
        );
    }
}
