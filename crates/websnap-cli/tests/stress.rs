//! Concurrent deploys to one release root, as separate processes: pushes
//! that activate, rollbacks, syncs from a bucket and garbage collection all
//! race for a time while a checker keeps reading `current`.
//!
//! Throughout, `current` must name a known release whose directory holds
//! exactly that release. Afterwards no staging directory may be left, every
//! release directory must hold the release it is named after, the store must
//! verify, and the root must still take a deploy.
//!
//! Runs for 15 s by default; WEBSNAP_STRESS_SECS sets the duration and
//! WEBSNAP_STRESS_SEED replays a run's choices. Unix only: on Windows a
//! directory being read cannot be renamed, so the checker itself would make
//! activations fail.
#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use websnap_core::ObjectId;
use websnap_core::deploy::ReleaseRoot;
use websnap_core::pack::{PackOptions, scan};

const VERSIONS: usize = 6;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!("kept {}", self.0.display());
        } else {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn websnap(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_websnap")).args(args).output().expect("run websnap")
}

fn ok(args: &[&str]) -> String {
    let out = websnap(args);
    assert!(out.status.success(), "websnap {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn snapshot_of(json: &str) -> ObjectId {
    let line = json.lines().rev().find(|l| l.starts_with('{')).expect("json output");
    let v: serde_json::Value = serde_json::from_str(line).unwrap();
    v["snapshot"].as_str().and_then(|s| s.parse().ok()).expect("snapshot identity")
}

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// A release: 150 files shared by every version, 40 that change with it
/// and a 512 KiB file that differs per version.
fn app(dir: &Path, version: usize) {
    for i in 0..150 {
        let p = dir.join(format!("vendor/lib{}/file{i}.rb", i % 10));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, format!("# shared {i}\n").repeat(40)).unwrap();
    }
    for i in 0..40 {
        let p = dir.join(format!("app/part{}/view{i}.erb", i % 4));
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, format!("<p>{version} {i}</p>\n").repeat(20)).unwrap();
    }
    let mut x = 0x9E37_79B9_7F4A_7C15u64.wrapping_mul(version as u64 + 1) | 1;
    let blob: Vec<u8> = (0..512 << 10)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect();
    fs::write(dir.join("public.bin"), blob).unwrap();
}

fn dir_id(dir: &Path) -> Option<ObjectId> {
    let opts = PackOptions { default_excludes: false, ..Default::default() };
    scan(dir, &opts).ok().map(|(m, _)| m.snapshot_id())
}

#[test]
fn concurrent_deploys_keep_the_release_root_consistent() {
    let secs: u64 = std::env::var("WEBSNAP_STRESS_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(15);
    let seed: u64 = std::env::var("WEBSNAP_STRESS_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1
    });
    eprintln!("stress: {secs} s, WEBSNAP_STRESS_SEED={seed}");
    let t = TempDir(std::env::temp_dir().join(format!("websnap-stress-{}-{seed}", std::process::id())));
    let _ = fs::remove_dir_all(&t.0);
    let (src, bucket, root) = (t.0.join("src"), t.0.join("bucket"), t.0.join("root"));
    let (srcs, bucket, root) = (src.to_str().unwrap(), format!("file://{}", bucket.display()), root.to_str().unwrap());

    let mut ids = Vec::new();
    for v in 0..VERSIONS {
        let d = t.0.join(format!("v{v}"));
        app(&d, v);
        let out = ok(&["--store", srcs, "--json", "pack", d.to_str().unwrap(), "--name", &format!("v{v}")]);
        ids.push(snapshot_of(&out));
        ok(&["--store", srcs, "-q", "push", &format!("v{v}"), &bucket, "--name", &format!("r{v}")]);
    }
    let known: HashMap<ObjectId, usize> = ids.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    let ids = Arc::new(ids);

    let stop = Arc::new(AtomicBool::new(false));
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let deadline = Instant::now() + Duration::from_secs(secs);

    // What each worker runs, and which failures are part of the contract:
    // gc without --wait gives way to running operations (conflict), and a
    // rollback finds no snapshot to go back to when the release is not
    // retained or there is no previous one (not found).
    type Pick = Box<dyn Fn(&mut Rng) -> (String, Vec<String>, &'static [i32]) + Send>;
    let workers: Vec<(&str, Pick)> = vec![
        ("push", {
            let (srcs, root) = (srcs.to_string(), root.to_string());
            Box::new(move |r: &mut Rng| {
                let v = format!("v{}", r.below(VERSIONS));
                let args = ["--store", &srcs, "-q", "push", &v, &root, "--activate"];
                ("push".into(), args.map(String::from).to_vec(), &[])
            })
        }),
        ("push", {
            let (srcs, root) = (srcs.to_string(), root.to_string());
            Box::new(move |r: &mut Rng| {
                let v = format!("v{}", r.below(VERSIONS));
                let args = ["--store", &srcs, "-q", "push", &v, &root, "--activate"];
                ("push".into(), args.map(String::from).to_vec(), &[])
            })
        }),
        ("sync", {
            let (bucket, root) = (bucket.clone(), root.to_string());
            Box::new(move |r: &mut Rng| {
                let reference = format!("r{}", r.below(VERSIONS));
                let args = ["-q", "sync", &bucket, &reference, "--root", &root];
                ("sync".into(), args.map(String::from).to_vec(), &[])
            })
        }),
        ("rollback", {
            let (root, ids) = (root.to_string(), ids.clone());
            Box::new(move |r: &mut Rng| {
                let mut args = vec!["-q".to_string(), "rollback".into(), "--root".into(), root.clone()];
                if r.below(2) == 0 {
                    args.push(ids[r.below(VERSIONS)].to_string());
                }
                ("rollback".into(), args, &[4])
            })
        }),
        ("gc", {
            let store = format!("{root}/store");
            Box::new(move |r: &mut Rng| {
                let mut args = vec!["--store".to_string(), store.clone(), "-q".into(), "gc".into()];
                if r.below(2) == 0 {
                    args.push("--wait".into());
                }
                ("gc".into(), args, &[5])
            })
        }),
    ];

    let mut handles = Vec::new();
    for (i, (_, pick)) in workers.into_iter().enumerate() {
        let (stop, failures, counts) = (stop.clone(), failures.clone(), counts.clone());
        handles.push(std::thread::spawn(move || {
            let mut rng = Rng(seed.wrapping_add(i as u64 * 0x9E37_79B9) | 1);
            while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                let (name, args, allowed) = pick(&mut rng);
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let out = websnap(&args);
                let code = out.status.code().unwrap_or(-1);
                let key = if code == 0 { name.clone() } else { format!("{name} exit {code}") };
                *counts.lock().unwrap().entry(key).or_default() += 1;
                // Not found is allowed only as "no such snapshot": a missing
                // object would mean collection took content still in use.
                let stderr = String::from_utf8_lossy(&out.stderr);
                let expected = allowed.contains(&code) && (code != 4 || stderr.contains("snapshot not found"));
                if code != 0 && !expected {
                    failures.lock().unwrap().push(format!(
                        "websnap {} exited {code}: {}",
                        args.join(" "),
                        stderr.trim()
                    ));
                    stop.store(true, Ordering::Relaxed);
                }
            }
        }));
    }

    // The checker: `current` names a known release whose directory holds
    // that release. A release directory can be recycled once it is neither
    // current nor previous, so a scan that disagrees counts only if
    // `current` named the same release before and after it, twice running.
    let checker = {
        let (stop, failures, root, known) = (stop.clone(), failures.clone(), PathBuf::from(root), known.clone());
        std::thread::spawn(move || {
            let rr = ReleaseRoot::new(&root);
            let mut checks = 0usize;
            let mut suspect = None;
            while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                let before = match rr.current() {
                    Ok(Some(id)) => id,
                    Ok(None) => continue,
                    Err(e) => {
                        failures.lock().unwrap().push(format!("reading current: {e}"));
                        break;
                    }
                };
                if !known.contains_key(&before) {
                    failures.lock().unwrap().push(format!("current names an unknown release {before}"));
                    break;
                }
                let seen = dir_id(&rr.release_dir(&before));
                let after = rr.current().ok().flatten();
                checks += 1;
                if seen == Some(before) || after != Some(before) {
                    suspect = None;
                    continue;
                }
                if suspect == Some(before) {
                    failures.lock().unwrap().push(format!("current {before} has a directory that scans as {seen:?}"));
                    break;
                }
                suspect = Some(before);
            }
            stop.store(true, Ordering::Relaxed);
            checks
        })
    };

    for h in handles {
        h.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let checks = checker.join().unwrap();
    let counts = counts.lock().unwrap().clone();
    let mut summary: Vec<_> = counts.iter().collect();
    summary.sort();
    eprintln!("stress: {checks} checks of current; {summary:?}");
    let failures = failures.lock().unwrap().clone();
    assert!(failures.is_empty(), "WEBSNAP_STRESS_SEED={seed}:\n{}", failures.join("\n"));
    for op in ["push", "sync", "rollback", "gc"] {
        assert!(counts.get(op).copied().unwrap_or(0) > 0, "no {op} succeeded: {summary:?}");
    }
    assert!(checks > 0);

    // At rest: every release directory holds the release it is named after,
    // nothing is left in staging, and current and previous are among them.
    let rr = ReleaseRoot::new(root);
    let mut dirs = Vec::new();
    for e in fs::read_dir(Path::new(root).join("releases")).unwrap() {
        let name = e.unwrap().file_name().into_string().unwrap();
        if name == ".lock" {
            continue;
        }
        assert!(!name.starts_with(".websnap-staging-"), "staging directory left behind: {name}");
        let id: ObjectId = name.parse().unwrap_or_else(|_| panic!("unexpected entry releases/{name}"));
        assert!(known.contains_key(&id), "releases/{name} is no known release");
        assert_eq!(dir_id(&rr.release_dir(&id)), Some(id), "releases/{name} does not hold its release");
        dirs.push(id);
    }
    assert!(dirs.len() <= websnap_core::deploy::DEFAULT_KEEP_RELEASES, "{} release directories kept", dirs.len());
    let current = rr.current().unwrap().expect("a current release");
    assert!(dirs.contains(&current));
    if let Some(p) = rr.previous_release().unwrap() {
        assert!(dirs.contains(&p), "previous {p} has no directory");
    }
    ok(&["--store", &format!("{root}/store"), "-q", "cache", "verify"]);

    // And it still takes a deploy of any release.
    let next = ids[(known[&current] + 1) % VERSIONS];
    ok(&["--store", srcs, "-q", "push", &next.to_string(), root, "--activate"]);
    assert_eq!(rr.current().unwrap(), Some(next));
    assert_eq!(dir_id(&rr.release_dir(&next)), Some(next));
}
