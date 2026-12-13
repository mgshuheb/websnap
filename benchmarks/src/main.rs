//! WebSnap benchmark harness. See `benchmarks/README.md`.

mod dataset;
mod http;
mod netem;
mod sim;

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
        /// All connections share the bandwidth, as on one uplink
        #[arg(long)]
        shared: bool,
    },
    /// Run the benchmark suite
    Suite(SuiteArgs),
    /// Simulate fleet-wide distribution with a discrete-event model
    Sim(Box<sim::SimArgs>),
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
    /// Comma-separated scenario groups: local,network,delta,app
    #[arg(long, default_value = "local,network,delta")]
    groups: String,
    /// A built application release as LABEL=DIR, for the app group; give it
    /// once per release, in deployment order
    #[arg(long = "app", value_parser = parse_app)]
    apps: Vec<(String, PathBuf)>,
}

fn parse_app(s: &str) -> Result<(String, PathBuf), String> {
    let (label, dir) = s.split_once('=').ok_or("expected LABEL=DIR")?;
    let dir = std::fs::canonicalize(dir).map_err(|e| format!("{dir}: {e}"))?;
    Ok((label.to_string(), dir))
}

fn main() {
    match Cli::parse() {
        Cli::Gen { dir, size, seed } => dataset::generate(&dir, size, seed),
        Cli::Mutate { dir, edits, seed } => dataset::mutate(&dir, edits, seed),
        Cli::Netem { target, rtt_ms, mbps, report_ms, shared } => {
            let p = netem::start(target, netem::Link { shared, ..link(rtt_ms, mbps) });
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
        Cli::Sim(a) => sim::main(*a),
    }
}

fn link(rtt_ms: u64, mbps: f64) -> netem::Link {
    netem::Link { one_way: Duration::from_micros(rtt_ms * 500), rate: mbps * 1e6 / 8.0, shared: false }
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
        "xdelta3": first_line("xdelta3", "-V"),
        "zsync": first_line("zsync", "-V"),
        "casync": first_line("casync", "--version"),
        "size": a.size,
        "edits": a.edits,
        "apps": a.apps.iter().map(|(l, d)| json!({"label": l, "dir": d})).collect::<Vec<_>>(),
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

    if groups.iter().any(|g| ["local", "network", "delta"].contains(g)) {
        eprintln!("generating {} byte release and a {}-edit successor", a.size, a.edits);
        if !work.join("v1").exists() {
            dataset::generate(&work.join("v1"), a.size, 1);
        }
        run("rm -rf v2 && cp -a v1 v2", &work);
        dataset::mutate(&work.join("v2"), a.edits, 2);
        let (_, du) = sh("du -sb v1 | cut -f1; find v1 -type f | wc -l", &work);
        eprintln!("v1: {}", du.split_whitespace().collect::<Vec<_>>().join(" bytes, ") + " files");
    }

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

    if groups.contains(&"delta") {
        delta(&a, &work, &ws, &mut results);
    }

    if groups.contains(&"network") {
        if let Some(ssh) = &a.ssh {
            network(&a, &work, &ws, ssh, &mut results);
        } else {
            eprintln!("skipping network scenarios: --ssh not given");
        }
    }

    if groups.contains(&"app") {
        match (&a.ssh, a.apps.is_empty()) {
            (_, true) => eprintln!("skipping app scenarios: --app not given"),
            (None, _) => eprintln!("skipping app scenarios: --ssh not given"),
            (Some(ssh), false) => app(&a, &work, &ws, ssh, &mut results),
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

/// Successive releases of a built application (`--app`), deployed over the
/// emulated link: the first to an empty destination, each later one to a
/// destination holding the earlier ones. The trees are used as given, so
/// they should hold exactly what is deployed.
fn app(a: &SuiteArgs, work: &Path, ws: &str, ssh: &str, results: &mut Vec<Scenario>) {
    let (userhost, port) = ssh.rsplit_once(':').expect("--ssh user@host:port");
    let proxy = netem::start(format!("{}:{port}", userhost.rsplit('@').next().unwrap()), link(a.rtt_ms, a.mbps));
    let key = a.ssh_key.as_ref().map(|k| format!("-i {}", k.display())).unwrap_or_default();
    let ssh_cmd = format!(
        "ssh {key} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -p {}",
        proxy.port
    );
    let remote = work.join("app-remote");
    let rp = remote.to_str().unwrap();
    let env = format!("WEBSNAP_SSH='{ssh_cmd}' WEBSNAP_REMOTE_COMMAND={ws}");
    let dest = format!("ssh://{userhost}:{}{rp}/site", proxy.port);
    let label = format!("{} ms RTT, {} Mbit/s", a.rtt_ms, a.mbps);
    let dirs: Vec<String> = a.apps.iter().map(|(_, d)| d.to_str().unwrap().to_string()).collect();
    for (_, d) in &a.apps {
        let (_, out) = sh(&format!("du -sb {0} | cut -f1; find {0} -type f | wc -l", d.display()), work);
        eprintln!("{}: {}", d.display(), out.split_whitespace().collect::<Vec<_>>().join(" bytes, ") + " files");
    }

    let names = |i: usize| format!("app{i}");
    let mut s = Vec::new();
    for _ in 0..a.reps {
        run("rm -rf app-st && sync", work);
        let (mut x, out) = sh(&format!("{ws} --store app-st --json pack {} --name {}", dirs[0], names(0)), work);
        x.detail = out.lines().last().and_then(|l| serde_json::from_str(l).ok());
        s.push(x);
    }
    results.push(summarize("app", &a.apps[0].0, "websnap pack", "cold store", s));
    for (i, dir) in dirs.iter().enumerate().skip(1) {
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -rf app-st2 && cp -a app-st app-st2 && sync", work);
            let (mut x, out) = sh(&format!("{ws} --store app-st2 --json pack {dir} --name {}", names(i)), work);
            x.detail = out.lines().last().and_then(|l| serde_json::from_str(l).ok());
            s.push(x);
        }
        run("rm -rf app-st && mv app-st2 app-st", work);
        results.push(summarize("app", &a.apps[i].0, "websnap pack", "store holds the previous release", s));
    }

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
        results.push(summarize("app", name, tool, &format!("{label}; {notes}"), s));
    };

    let first = &a.apps[0].0;
    measure_net(
        first,
        "websnap push --activate",
        "empty destination; verified and activated",
        &format!("rm -rf {rp}"),
        &format!("{env} {ws} --store app-st --json push {} {dest} --activate", names(0)),
    );
    measure_net(
        first,
        "rsync -az",
        "empty destination; no verification",
        &format!("rm -rf {rp} && mkdir -p {rp}"),
        &format!("rsync -az -e \"{ssh_cmd}\" {}/ {userhost}:{rp}/rsync/", dirs[0]),
    );
    measure_net(
        first,
        "tar | zstd -3 | ssh",
        "empty destination; no verification",
        &format!("rm -rf {rp}"),
        &format!(
            "tar -cf - -C {} . | zstd -q -3 -T0 | {ssh_cmd} {userhost} 'mkdir -p {rp}/tar && zstd -dcq | tar -xf - -C {rp}/tar'",
            dirs[0]
        ),
    );
    for i in 1..dirs.len() {
        let name = &a.apps[i].0;
        let earlier = (0..i).map(names).collect::<Vec<_>>().join(" ");
        measure_net(
            name,
            "websnap push --activate",
            &format!(
                "destination holds the {i} earlier release(s), the last active; verified and activated atomically"
            ),
            &format!(
                "rm -rf {rp} && for v in {earlier}; do {ws} --store app-st -q push $v {rp}/site --activate || exit 1; done"
            ),
            &format!("{env} {ws} --store app-st --json push {} {dest} --activate", names(i)),
        );
        measure_net(
            name,
            "rsync -az --delete --link-dest",
            "new release directory, unchanged files hard-linked from the previous one; no verification",
            &format!("rm -rf {rp} && mkdir -p {rp}/rel && cp -a {} {rp}/rel/prev", dirs[i - 1]),
            &format!("rsync -az --delete --link-dest=../prev -e \"{ssh_cmd}\" {}/ {userhost}:{rp}/rel/next/", dirs[i]),
        );
        measure_net(
            name,
            "rsync -az --delete",
            "in place, not atomic, size and mtime quick check",
            &format!("rm -rf {rp} && mkdir -p {rp} && cp -a {} {rp}/rsync", dirs[i - 1]),
            &format!("rsync -az --delete -e \"{ssh_cmd}\" {}/ {userhost}:{rp}/rsync/", dirs[i]),
        );
    }
    run(&format!("rm -rf {rp} app-st"), work);
}

fn have(tool: &str) -> bool {
    Command::new("sh").arg("-c").arg(format!("command -v {tool} >/dev/null")).status().is_ok_and(|s| s.success())
}

fn dir_bytes(dir: &str, cwd: &Path) -> u64 {
    let (_, out) = sh(&format!("find {dir} -type f -printf '%s\\n' | awk '{{s+=$1}} END {{print s+0}}'"), cwd);
    out.trim().parse().unwrap_or(0)
}

/// The update from v1 to v2 with tools that compute deltas: how many bytes
/// a receiver holding v1 needs, how long the sender takes to produce them
/// and how long the receiver takes to rebuild v2. No network: the byte
/// counts are the update's size. Tools that are not installed are skipped.
fn delta(a: &SuiteArgs, work: &Path, ws: &str, results: &mut Vec<Scenario>) {
    let tar = |v: &str| format!("tar --sort=name --mtime=@0 --owner=0 --group=0 --numeric-owner -cf {v}.tar -C {v} .");
    run(&format!("rm -rf dl && mkdir dl && {} && {}", tar("v1"), tar("v2")), work);
    let size = |f: &str| std::fs::metadata(work.join(f)).map(|m| m.len()).unwrap_or(0);
    let produce = |name: &str, tool: &str, notes: &str, setup: &str, cmd: &str, bytes: &dyn Fn() -> u64| {
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run(setup, work);
            run("sync", work);
            let (mut x, _) = sh(cmd, work);
            x.wire_bytes = Some(bytes());
            s.push(x);
        }
        summarize("delta", name, tool, notes, s)
    };

    // websnap: an incremental bundle against v1, and applying it.
    run(
        &format!(
            "rm -rf dl/st && {ws} --store dl/st -q pack v1 --name v1 && {ws} --store dl/st -q export v1 -o dl/v1.snap"
        ),
        work,
    );
    results.push(produce(
        "produce the update",
        "websnap",
        "pack v2 into a store holding v1, export a .snap.delta against v1",
        "rm -f dl/d.snap.delta",
        &format!(
            "{ws} --store dl/st -q pack v2 --name v2 && {ws} --store dl/st -q export v2 --base v1 -o dl/d.snap.delta"
        ),
        &|| size("dl/d.snap.delta"),
    ));
    // Bundles carry no reference names: restore by identity.
    let (_, out) = sh(&format!("{ws} --store dl/st --json pack v2"), work);
    let v2 = out
        .lines()
        .last()
        .and_then(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v["snapshot"].as_str().map(String::from))
        .expect("snapshot identity of v2");
    results.push(produce(
        "apply the update",
        "websnap",
        "import into a store holding v1, restore v2 verified",
        &format!("rm -rf dl/rs dl/out && {ws} --store dl/rs -q import dl/v1.snap"),
        &format!("{ws} --store dl/rs -q import dl/d.snap.delta && {ws} --store dl/rs -q restore {v2} -o dl/out"),
        &|| size("dl/d.snap.delta"),
    ));

    if have("xdelta3") {
        results.push(produce(
            "produce the update",
            "xdelta3",
            "VCDIFF of v2.tar against v1.tar, 1 GiB source window",
            "rm -f dl/x.vcdiff",
            "xdelta3 -e -f -B 1073741824 -s v1.tar v2.tar dl/x.vcdiff",
            &|| size("dl/x.vcdiff"),
        ));
        results.push(produce(
            "apply the update",
            "xdelta3",
            "decode v2.tar; checks the VCDIFF window checksums, untar not included",
            "rm -f dl/x.tar",
            "xdelta3 -d -f -B 1073741824 -s v1.tar dl/x.vcdiff dl/x.tar",
            &|| size("dl/x.vcdiff"),
        ));
    } else {
        eprintln!("skipping xdelta3: not installed");
    }

    if have("zsyncmake") && have("zsync") {
        results.push(produce(
            "produce the update",
            "zsyncmake",
            "control file for v2.tar (the receiver then fetches ranges of v2.tar)",
            "rm -f v2.tar.zsync",
            "zsyncmake -u v2.tar -o v2.tar.zsync v2.tar",
            &|| size("v2.tar.zsync"),
        ));
        let server = http::start(work.to_path_buf());
        let port = server.port;
        let mut s = Vec::new();
        for _ in 0..a.reps {
            run("rm -f dl/z.tar dl/z.tar.part && sync", work);
            let before = server.sent.load(std::sync::atomic::Ordering::Relaxed);
            let (mut x, _) = sh(
                &format!(
                    "zsync -q -i v1.tar -o dl/z.tar http://127.0.0.1:{port}/v2.tar.zsync && cmp -s dl/z.tar v2.tar"
                ),
                work,
            );
            x.wire_bytes = Some(server.sent.load(std::sync::atomic::Ordering::Relaxed) - before);
            s.push(x);
        }
        results.push(summarize(
            "delta",
            "apply the update",
            "zsync",
            "byte ranges of v2.tar over local HTTP; bytes are everything served, control file included; SHA-1 checked",
            s,
        ));
    } else {
        eprintln!("skipping zsync: zsync or zsyncmake not installed");
    }

    if have("casync") {
        run("rm -rf dl/ca && mkdir dl/ca && casync make --store=dl/ca/store dl/ca/v1.caidx v1 >/dev/null", work);
        let base = dir_bytes("dl/ca/store", work);
        results.push(produce(
            "produce the update",
            "casync",
            "chunk v2 into a store holding v1; bytes are the new compressed chunks",
            "rm -rf dl/ca2 && cp -a dl/ca dl/ca2",
            "casync make --store=dl/ca2/store dl/ca2/v2.caidx v2 >/dev/null",
            &|| dir_bytes("dl/ca2/store", work).saturating_sub(base) + size("dl/ca2/v2.caidx"),
        ));
        results.push(produce(
            "apply the update",
            "casync",
            "extract v2 from the store, seeded with v1",
            "rm -rf dl/cx",
            "casync extract --store=dl/ca2/store --seed=v1 dl/ca2/v2.caidx dl/cx >/dev/null",
            &|| dir_bytes("dl/ca2/store", work).saturating_sub(base) + size("dl/ca2/v2.caidx"),
        ));
    } else {
        eprintln!("skipping casync: not installed");
    }
    run("rm -rf dl v1.tar v2.tar v2.tar.zsync", work);
}

fn print_markdown(results: &[Scenario]) {
    println!("| Group | Scenario | Tool | Median (s) | Min–max (s) | Bytes | Notes |");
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
