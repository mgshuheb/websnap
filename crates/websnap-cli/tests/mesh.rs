//! `websnap distribute` across separate processes: a deployer serving the
//! snapshot as the fleet's origin node, and nodes each running `websnap
//! mesh serve` and, through an SSH stand-in that runs commands locally,
//! `websnap sync`. Unix only (the stand-in is a shell script).
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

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

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const BIN: &str = env!("CARGO_BIN_EXE_websnap");

fn tempdir(name: &str) -> TempDir {
    let d = std::env::temp_dir().join(format!("websnap-mesh-cli-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    TempDir(d)
}

fn websnap(dir: &Path, args: &[&str]) -> std::process::Output {
    let shim = dir.join("ssh");
    Command::new(BIN)
        .args(args)
        .env("WEBSNAP_SSH", &shim)
        .env("WEBSNAP_REMOTE_COMMAND", BIN)
        .env_remove("WEBSNAP_STORE")
        .output()
        .expect("run websnap")
}

fn ok(dir: &Path, args: &[&str]) -> serde_json::Value {
    let out = websnap(dir, args);
    assert!(
        out.status.success(),
        "websnap {args:?}: {}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let s = String::from_utf8_lossy(&out.stdout);
    let line = s.lines().rev().find(|l| l.starts_with('{')).expect("json output");
    serde_json::from_str(line).unwrap()
}

fn random_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Starts `websnap mesh serve` for a node and returns it with its address.
fn serve(dir: &Path, name: &str) -> (Server, String) {
    let root = dir.join("roots").join(name);
    let creds = dir.join("creds").join(name);
    let mut child = Command::new(BIN)
        .args(["--json", "mesh", "serve", "--group", "web", "--name", name, "--listen", "127.0.0.1:0"])
        .arg("--credentials")
        .arg(&creds)
        .arg("--root")
        .arg(&root)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("{e}: {line:?}"));
    (Server(child), v["listening"].as_str().unwrap().to_string())
}

#[test]
fn distribute_through_the_mesh_and_directly() {
    let t = tempdir("distribute");
    let dir = &t.0;
    let shim = dir.join("ssh");
    // Runs the remote command line (the last argument) locally.
    fs::write(&shim, "#!/bin/sh\nfor a; do last=$a; done\nexec sh -c \"$last\"\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let p = |s: &str| dir.join(s).to_string_lossy().into_owned();
    ok(dir, &["--json", "mesh", "ca", "--group", "web", "--dir", &p("ca")]);
    let names = ["n1", "n2", "n3", "n4"];
    for n in names.iter().chain(&["deployer"]) {
        ok(dir, &["--json", "mesh", "issue", n, "--ca", &p("ca"), "--output", &p(&format!("creds/{n}"))]);
    }

    let app = dir.join("app");
    fs::create_dir_all(app.join("assets")).unwrap();
    for i in 0..24u64 {
        fs::write(app.join(format!("assets/{i}.bin")), random_bytes(200_000, i)).unwrap();
    }
    fs::write(app.join("index.html"), "<h1>v1</h1>").unwrap();
    let store = p("store");
    let v1 = ok(dir, &["--json", "--store", &store, "pack", &p("app")])["snapshot"].as_str().unwrap().to_string();

    let servers: Vec<(Server, String)> = names.iter().map(|n| serve(dir, n)).collect();
    let origin = format!("127.0.0.1:{}", free_port());
    let mut fleet = format!(
        "[fleet]\nname = \"web\"\n\n[distribution]\nseeds = 1\nstall_secs = 3\n\n\
         [origin]\nname = \"deployer\"\naddress = \"{origin}\"\n"
    );
    for (n, (_, addr)) in names.iter().zip(&servers) {
        fleet.push_str(&format!(
            "\n[[nodes]]\nname = \"{n}\"\naddress = \"{addr}\"\nssh = \"{n}\"\nroot = \"{}\"\ncredentials = \"{}\"\n",
            p(&format!("roots/{n}")),
            p(&format!("creds/{n}"))
        ));
    }
    fs::write(dir.join("fleet.toml"), &fleet).unwrap();

    let r = ok(
        dir,
        &[
            "--json",
            "--store",
            &store,
            "distribute",
            &v1,
            "--fleet",
            &p("fleet.toml"),
            "--credentials",
            &p("creds/deployer"),
        ],
    );
    assert_eq!(r["completed"], 4, "{r}");
    assert_eq!(r["failed"], 0, "{r}");
    assert_eq!(r["mesh"], true);
    let size: u64 = 24 * 200_000;
    let origin_bytes = r["origin_bytes"].as_u64().unwrap();
    let peer_bytes = r["peer_bytes"].as_u64().unwrap();
    // Everything arrived, from one place or the other, and nodes other than
    // the seed got content from the mesh.
    assert!(origin_bytes + peer_bytes >= 4 * size / 2, "{r}");
    assert!(peer_bytes > 0, "{r}");
    assert!(origin_bytes < 4 * size, "{r}");
    for n in names {
        let current = dir.join("roots").join(n).join("current");
        assert_eq!(fs::read_to_string(current.join("index.html")).unwrap(), "<h1>v1</h1>", "{n}");
        assert_eq!(fs::read(current.join("assets/7.bin")).unwrap(), random_bytes(200_000, 7), "{n}");
    }

    // Every node serves what it received.
    let s = ok(dir, &["--json", "mesh", "status", "--fleet", &p("fleet.toml"), "--credentials", &p("creds/deployer")]);
    assert_eq!(s["reachable"], 4, "{s}");
    let want = format!("b3:{}", v1.trim_start_matches("b3:"));
    for n in s["nodes"].as_array().unwrap() {
        assert_eq!(n["snapshots"][0]["snapshot"].as_str(), Some(want.as_str()), "{n}");
    }

    // A small change, sent to each node from a bucket without the mesh:
    // only the changed file travels.
    fs::write(app.join("index.html"), "<h1>v2</h1>").unwrap();
    let v2 = ok(dir, &["--json", "--store", &store, "pack", &p("app")])["snapshot"].as_str().unwrap().to_string();
    let bucket = format!("file://{}", p("bucket"));
    let r = ok(
        dir,
        &["--json", "--store", &store, "distribute", &v2, "--fleet", &p("fleet.toml"), "--origin", &bucket, "--direct"],
    );
    assert_eq!(r["completed"], 4, "{r}");
    assert_eq!(r["mesh"], false);
    assert_eq!(r["peer_bytes"], 0);
    for n in names {
        let current = dir.join("roots").join(n).join("current");
        assert_eq!(fs::read_to_string(current.join("index.html")).unwrap(), "<h1>v2</h1>", "{n}");
        let reused = r["node_results"].as_array().unwrap().iter().find(|x| x["name"] == n).unwrap()["reused_bytes"]
            .as_u64()
            .unwrap();
        assert!(reused >= size, "{n} reused only {reused}");
    }
    drop(servers);
}

#[test]
fn a_node_without_the_group_s_certificate_cannot_take_part() {
    let t = tempdir("outsider");
    let dir = &t.0;
    let p = |s: &str| dir.join(s).to_string_lossy().into_owned();
    ok(dir, &["--json", "mesh", "ca", "--group", "web", "--dir", &p("ca")]);
    ok(dir, &["--json", "mesh", "ca", "--group", "web", "--dir", &p("other")]);
    ok(dir, &["--json", "mesh", "issue", "n1", "--ca", &p("ca"), "--output", &p("creds/n1")]);
    ok(dir, &["--json", "mesh", "issue", "n2", "--ca", &p("other"), "--output", &p("creds/n2")]);
    let (_server, addr) = serve(dir, "n1");
    let out =
        websnap(dir, &["--json", "mesh", "status", "--node", &format!("n1@{addr}"), "--credentials", &p("creds/n2")]);
    assert!(!out.status.success());
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(s.contains("\"ok\":false"), "{s}");
    // Revoked, the node is refused even with a certificate from the group.
    ok(dir, &["--json", "mesh", "issue", "n3", "--ca", &p("ca"), "--output", &p("creds/n3")]);
    ok(dir, &["--json", "mesh", "status", "--node", &format!("n1@{addr}"), "--credentials", &p("creds/n3")]);
    let r = ok(dir, &["--json", "mesh", "revoke", "n3", "--ca", &p("ca")]);
    fs::copy(r["crl"].as_str().unwrap(), dir.join("creds/n1/crl.pem")).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let out = websnap(
            dir,
            &["--json", "mesh", "status", "--node", &format!("n1@{addr}"), "--credentials", &p("creds/n3")],
        );
        if !out.status.success() {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "the revocation was not picked up");
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    // Renewing the list keeps the revocations.
    let renewed = ok(dir, &["--json", "mesh", "crl", "--ca", &p("ca"), "--days", "60"]);
    assert_eq!(renewed["crl"], r["crl"]);
    fs::copy(renewed["crl"].as_str().unwrap(), dir.join("creds/n1/crl.pem")).unwrap();
    std::thread::sleep(std::time::Duration::from_secs(6));
    let out =
        websnap(dir, &["--json", "mesh", "status", "--node", &format!("n1@{addr}"), "--credentials", &p("creds/n3")]);
    assert!(!out.status.success());
}

#[test]
fn a_command_run_over_ssh_stops_when_its_input_closes() {
    // SSH without a terminal signals nothing to the remote command when the
    // caller stops; it only closes the command's input.
    let t = tempdir("eof");
    let dir = &t.0;
    let p = |s: &str| dir.join(s).to_string_lossy().into_owned();
    ok(dir, &["--json", "mesh", "ca", "--group", "web", "--dir", &p("ca")]);
    ok(dir, &["--json", "mesh", "issue", "n1", "--ca", &p("ca"), "--output", &p("creds/n1")]);
    let mut child = Command::new(BIN)
        .args(["--json", "--cancel-on-eof", "mesh", "serve", "--group", "web", "--name", "n1"])
        .args(["--listen", "127.0.0.1:0", "--credentials", &p("creds/n1"), "--root", &p("roots/n1")])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    out.read_line(&mut line).unwrap();
    assert!(line.contains("listening"), "{line}");
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "still serving while its input is open");
    drop(child.stdin.take());
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > std::time::Duration::from_secs(20) {
            let _ = child.kill();
            panic!("kept serving after its input closed");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let mut rest = String::new();
    std::io::Read::read_to_string(&mut out, &mut rest).unwrap();
    assert!(status.success() && rest.contains("\"stopped\":true"), "{status:?} {rest}");
}
