import json
import os
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path

import pytest

import websnap

WINDOWS = sys.platform == "win32"


def app(d, extra=""):
    (d / "assets").mkdir(parents=True, exist_ok=True)
    (d / "index.html").write_text('<!doctype html><script src="assets/app.js"></script>')
    (d / "assets" / "app.js").write_text('console.log("app")' + extra)
    (d / "assets" / "big.bin").write_bytes(b"\x07" * 300_000)


@pytest.fixture
def store(tmp_path):
    return tmp_path / "store"


def test_round_trip(tmp_path, store):
    app(tmp_path / "src")
    p = websnap.pack(tmp_path / "src", store=store, name="v1", runtime={"python": ">=3.11"})
    assert p["snapshot"].startswith("b3:") and len(p["snapshot"]) == 67
    assert p["files"] == 3
    assert websnap.pack(tmp_path / "src", store=store)["new_blobs"] == 0, "packing is deterministic"

    info = websnap.inspect("v1", store=store)
    assert info["descriptor"]["snapshot"] == p["snapshot"]
    assert info["descriptor"]["runtime"] == {"python": ">=3.11"}
    v = websnap.verify("v1", store=store)
    assert v["integrity"] == "passed" and v["authenticity"] == "unsigned"

    r = websnap.restore(p["snapshot"], tmp_path / "out", store=store)
    assert r["files"] == 3
    assert (tmp_path / "out" / "assets" / "app.js").read_text() == 'console.log("app")'
    assert websnap.history(store=store)["refs"] == [{"name": "v1", "snapshot": p["snapshot"]}]


def test_errors_have_kinds(tmp_path, store):
    with pytest.raises(websnap.NotFoundError) as e:
        websnap.inspect("missing", store=store)
    assert e.value.kind == "not_found" and isinstance(e.value, LookupError)
    with pytest.raises(websnap.InvalidInputError):
        websnap.pull("s3://releases/shop", store=store)
    with pytest.raises(TypeError):
        websnap.pack(tmp_path, exclude="*.map")  # a list is required
    with pytest.raises(TypeError):
        websnap.pack(tmp_path, unknown=True)


def test_signatures(tmp_path, store):
    app(tmp_path / "src")
    key = tmp_path / "release.key"
    k = websnap.generate_key(key)
    assert k["public_key"].startswith("ed25519:")
    assert websnap.public_key(key)["public_key"] == k["public_key"]
    with pytest.raises(websnap.IoError):
        websnap.generate_key(key)  # never overwritten
    if not WINDOWS:
        assert oct(key.stat().st_mode & 0o777) == "0o600"

    p = websnap.pack(tmp_path / "src", store=store, signing_key=key)
    v = websnap.verify(p["snapshot"], store=store, trusted_keys=[k["public_key"]], require_signature=True)
    assert v["authenticity"] == {"trusted": {"key": k["public_key"]}}
    other = websnap.generate_key(tmp_path / "other.key")
    with pytest.raises(websnap.AuthenticationError):
        websnap.restore(
            p["snapshot"], tmp_path / "out", store=store, trusted_keys=[other["public_key"]], require_signature=True
        )
    assert not (tmp_path / "out").exists()


def test_bundles(tmp_path, store):
    app(tmp_path / "src")
    a = websnap.pack(tmp_path / "src", store=store)
    app(tmp_path / "src", "\n// v2")
    b = websnap.pack(tmp_path / "src", store=store)
    assert len(websnap.diff(a["snapshot"], b["snapshot"], store=store)["changes"]) == 1
    full = websnap.export_bundle(a["snapshot"], tmp_path / "a.snap", store=store)
    delta = websnap.export_bundle(b["snapshot"], tmp_path / "b.snap.delta", store=store, bases=[a["snapshot"]])
    assert delta["bytes"] < full["bytes"] and not delta["complete"]

    other = tmp_path / "other"
    websnap.import_bundle(tmp_path / "a.snap", store=other)
    assert websnap.import_bundle(tmp_path / "b.snap.delta", store=other)["snapshot"] == b["snapshot"]
    websnap.verify(b["snapshot"], store=other)


def test_push_and_rollback(tmp_path, store):
    app(tmp_path / "src")
    site = tmp_path / "site"
    assert websnap.current(site) is None
    a = websnap.pack(tmp_path / "src", store=store)
    first = websnap.push(a["snapshot"], str(site), store=store, activate=True)
    assert first["activated"] and first["previous"] is None
    app(tmp_path / "src", "\n// v2")
    b = websnap.pack(tmp_path / "src", store=store)
    second = websnap.push(b["snapshot"], str(site), store=store, activate=True)
    assert second["payload_bytes"] < 1000 and second["previous"] == a["snapshot"]
    again = websnap.push(b["snapshot"], str(site), store=store, activate=True)
    assert again["up_to_date"] and again["previous"] == b["snapshot"]

    rb = websnap.rollback(site)
    assert rb["snapshot"] == a["snapshot"] and not rb["materialized"]
    # `current` is a symlink on POSIX systems and a pointer file on Windows.
    cur = websnap.current(site)
    assert cur is not None and cur["snapshot"] == a["snapshot"] and cur["previous"] == b["snapshot"]
    assert (Path(cur["dir"]) / "assets" / "app.js").read_text() == 'console.log("app")'
    if WINDOWS:
        return

    # Server-side hooks: the after hook sees the activation, a failing before
    # hook keeps the current release.
    log = tmp_path / "hooks.log"
    hooks = tmp_path / "hooks.toml"
    hooks.write_text(
        '[[after_activate]]\ncommand = ["sh", "-c", \'echo "$WEBSNAP_SNAPSHOT $WEBSNAP_PREVIOUS" > "$1"\', "sh", '
        + json.dumps(str(log))
        + "]\n"
    )
    hooks.chmod(0o600)
    websnap.rollback(site, b["snapshot"], hooks=hooks)
    assert log.read_text().split() == [b["snapshot"], a["snapshot"]]
    hooks.write_text('[[before_activate]]\ncommand = ["false"]\n')
    with pytest.raises(websnap.HookError, match="before_activate hook `false` failed"):
        websnap.rollback(site, hooks=hooks)
    assert websnap.rollback(site, b["snapshot"])["snapshot"] == b["snapshot"]


@pytest.mark.filterwarnings("ignore::pytest.PytestUnraisableExceptionWarning")
def test_progress_and_cancel(tmp_path, store):
    app(tmp_path / "src")
    seen = []
    websnap.pack(tmp_path / "src", store=store, progress=lambda phase, done, total: seen.append((phase, done, total)))
    assert seen and seen[-1][0] == "pack" and seen[-1][1] == seen[-1][2]

    token = websnap.CancelToken()
    token.cancel()
    assert token.cancelled
    with pytest.raises(websnap.CancelledError):
        websnap.pack(tmp_path / "src", store=tmp_path / "other", cancel=token)

    # A failing progress callback does not fail the operation.
    def boom(*_):
        raise RuntimeError("callback failed")

    websnap.pack(tmp_path / "src", store=store, progress=boom)


def test_other_threads_run_meanwhile(tmp_path, store):
    (tmp_path / "src").mkdir()
    for i in range(2000):
        (tmp_path / "src" / f"f{i}.bin").write_bytes(os.urandom(50_000))
    ticks = []
    stop = threading.Event()

    def tick():
        while not stop.is_set():
            ticks.append(time.monotonic())
            time.sleep(0.0005)

    t = threading.Thread(target=tick)
    t.start()
    try:
        time.sleep(0.01)
        start = time.monotonic()
        websnap.pack(tmp_path / "src", store=store, fsync=False)
        end = time.monotonic()
    finally:
        stop.set()
        t.join()
    during = [x for x in ticks if start < x < end]
    assert during, f"no other thread ran during the {end - start:.3f} s operation; the GIL was held"


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@pytest.fixture
def s3(monkeypatch):
    pytest.importorskip("moto")
    boto3 = pytest.importorskip("boto3")
    port = free_port()
    proc = subprocess.Popen(
        [sys.executable, "-m", "moto.server", "-H", "127.0.0.1", "-p", str(port)],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", port), timeout=0.1).close()
                break
            except OSError:
                time.sleep(0.1)
        endpoint = f"http://127.0.0.1:{port}"
        for k, v in {
            "AWS_ACCESS_KEY_ID": "test",
            "AWS_SECRET_ACCESS_KEY": "test",
            "AWS_REGION": "us-east-1",
            "AWS_ENDPOINT_URL": endpoint,
        }.items():
            monkeypatch.setenv(k, v)
        boto3.client("s3", endpoint_url=endpoint).create_bucket(Bucket="releases")
        yield "s3://releases/shop"
    finally:
        proc.terminate()
        proc.wait()


def release_file(root: Path, *parts: str) -> Path:
    cur = websnap.current(root)
    assert cur is not None
    return Path(cur["dir"]).joinpath(*parts)


def test_bucket_publish_and_sync(tmp_path, store, s3):
    app(tmp_path / "src")
    key = tmp_path / "release.key"
    pub = websnap.generate_key(key)["public_key"]
    trust = {"trusted_keys": [pub], "require_signature": True, "allow_http": True}
    a = websnap.pack(tmp_path / "src", store=store, name="production", signing_key=key)
    assert websnap.push("production", s3, store=store, allow_http=True)["objects_sent"] >= 2
    with pytest.raises(websnap.InvalidInputError):
        websnap.push("production", s3, store=store, allow_http=True, activate=True)
    with pytest.raises(websnap.InvalidInputError):
        websnap.push("production", s3, store=store)  # plain http needs allow_http

    root = tmp_path / "srv"
    plan = websnap.sync(s3, "production", root, dry_run=True, **trust)
    assert plan == {"snapshot": a["snapshot"], "changed": True, "dry_run": True}
    assert not root.exists()
    first = websnap.sync(s3, "production", root, **trust)
    assert first["changed"] and first["fetched"]["artifact_bytes"] > 300_000
    assert not websnap.sync(s3, "production", root, **trust)["changed"]

    app(tmp_path / "src", "\n// v2")
    b = websnap.pack(tmp_path / "src", store=store, name="production", signing_key=key)
    websnap.push("production", s3, store=store, allow_http=True)
    second = websnap.sync(s3, "production", root, **trust)
    assert second["snapshot"] == b["snapshot"] and second["fetched"]["payload_bytes"] < 1000
    assert second["fetched"]["reused_bytes"] >= 300_000
    assert second["activated"]["previous"] == a["snapshot"]
    assert release_file(root, "assets", "app.js").read_text().endswith("// v2")

    pulled = websnap.pull(s3, "production", store=tmp_path / "reader", **trust)
    assert pulled["snapshot"] == b["snapshot"]

    # A release signed by another key is refused; the current one keeps serving.
    other = tmp_path / "other.key"
    websnap.generate_key(other)
    app(tmp_path / "src", "\n// v3")
    websnap.pack(tmp_path / "src", store=store, name="production", signing_key=other)
    websnap.push("production", s3, store=store, allow_http=True)
    with pytest.raises(websnap.AuthenticationError):
        websnap.sync(s3, "production", root, **trust)
    assert release_file(root, "assets", "app.js").read_text().endswith("// v2")


@pytest.mark.skipif(WINDOWS, reason="POSIX signals")
def test_ctrl_c_cancels_cleanly(tmp_path):
    src = tmp_path / "src"
    src.mkdir()
    for i in range(64):
        (src / f"f{i}.bin").write_bytes(os.urandom(1 << 20))
    script = """
import os, signal, sys, time, websnap
sent = []
def progress(phase, done, total):
    if not sent:
        sent.append(1)
        os.kill(os.getpid(), signal.SIGINT)
        # Give the waiting thread time to notice before packing goes on.
        time.sleep(0.5)
try:
    websnap.pack(sys.argv[1], store=sys.argv[2], name="v1", fsync=False, progress=progress)
except KeyboardInterrupt:
    sys.exit(42)
"""
    store = tmp_path / "store"
    r = subprocess.run([sys.executable, "-c", script, str(src), str(store)], timeout=60)
    assert r.returncode == 42
    assert websnap.history(store=store)["refs"] == [], "the cancelled pack published nothing"
