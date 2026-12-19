"""WebSnap for Python: package, verify and distribute application snapshots,
transferring only the content a destination lacks.

Every operation blocks until it finishes, without holding the GIL, and
returns a plain dict (see :mod:`websnap._types`). Run them with
``asyncio.to_thread`` from async code. Ctrl-C, or a :class:`CancelToken`,
stops an operation at its next checkpoint; stores and outputs keep their
previous state.

    >>> import websnap
    >>> r = websnap.pack("dist", name="production", signing_key="release.key")
    >>> websnap.push("production", "s3://releases/shop")
    >>> websnap.sync("s3://releases/shop", "production", "/srv/shop",
    ...              trusted_keys=["ed25519:..."], require_signature=True)
"""

from __future__ import annotations

import json
import os
from collections.abc import Iterable, Mapping
from typing import Any, Callable, Union, cast

from . import _native
from ._native import CancelToken
from ._types import (
    ActivateResult,
    Authenticity,
    CurrentRelease,
    DeploymentResult,
    DiffResult,
    DistributeNodeResult,
    DistributeResult,
    ExportResult,
    GcResult,
    HistoryResult,
    Id,
    ImportResult,
    InspectResult,
    KeyResult,
    PackResult,
    RestoreResult,
    SyncResult,
    TagResult,
    TransferResult,
    VerifyResult,
)

__all__ = [
    "pack", "inspect", "verify", "restore", "diff", "export_bundle", "import_bundle",
    "push", "deploy", "pull", "sync", "distribute", "rollback", "current", "tag", "history", "gc",
    "generate_key", "public_key", "version", "__version__",
    "CancelToken", "Progress",
    "WebSnapError", "IoError", "InvalidInputError", "NotFoundError", "IntegrityError", "LimitError",
    "UnsupportedError", "AuthenticationError", "ProtocolError", "TransportError", "ConflictError",
    "CancelledError", "HookError",
    "ActivateResult", "Authenticity", "CurrentRelease", "DeploymentResult", "DiffResult", "DistributeNodeResult",
    "DistributeResult", "ExportResult", "GcResult",
    "HistoryResult", "Id", "ImportResult", "InspectResult", "KeyResult", "PackResult", "RestoreResult", "SyncResult",
    "TagResult", "TransferResult", "VerifyResult",
]  # fmt: skip

Path = Union[str, "os.PathLike[str]"]
Progress = Callable[[str, int, int], None]
"""Called as ``progress(phase, done, total)`` at most every 100 ms, from a worker
thread. ``phase`` is ``pack``, ``restore``, ``send``, ``receive``, ``import`` or
``distribute``; ``done`` and ``total`` count logical content bytes, except in
``distribute``, where they count the fleet's nodes (a node counts once it is
updated or has failed its last attempt)."""


class WebSnapError(Exception):
    """Raised by every operation. ``kind`` is stable across releases."""

    kind: str = "unknown"

    def __init__(self, message: str, kind: str | None = None, transient: bool = False) -> None:
        super().__init__(message)
        if kind is not None:
            self.kind = kind
        self.message = message
        #: Retrying may succeed (network failures). Transfers already retry.
        self.transient = transient


class IoError(WebSnapError):
    kind = "io"


class InvalidInputError(WebSnapError, ValueError):
    kind = "invalid_input"


class NotFoundError(WebSnapError, LookupError):
    kind = "not_found"


class IntegrityError(WebSnapError):
    """Content did not match its identity. Nothing unverified was used."""

    kind = "integrity"


class LimitError(WebSnapError):
    kind = "limit"


class UnsupportedError(WebSnapError):
    kind = "unsupported"


class AuthenticationError(WebSnapError):
    """A required signature is missing or untrusted, or a TLS/credential check failed."""

    kind = "authentication"


class ProtocolError(WebSnapError):
    kind = "protocol"


class TransportError(WebSnapError):
    kind = "transport"


class ConflictError(WebSnapError):
    kind = "conflict"


class CancelledError(WebSnapError):
    kind = "cancelled"


class HookError(WebSnapError):
    """A server-side activation hook failed, timed out or could not start."""

    kind = "hook"


_ERRORS = {
    c.kind: c
    for c in (
        IoError, InvalidInputError, NotFoundError, IntegrityError, LimitError, UnsupportedError,
        AuthenticationError, ProtocolError, TransportError, ConflictError, CancelledError, HookError,
    )
}  # fmt: skip

__version__: str = _native.version()


def version() -> str:
    """The library version."""
    return __version__


def _path(p: Path | None) -> str | None:
    return None if p is None else os.fspath(p)


def _keys(k: Path | Iterable[Path] | None) -> list[str] | None:
    if k is None:
        return None
    if isinstance(k, (str, os.PathLike)):
        return [os.fspath(k)]
    return [os.fspath(p) for p in k]


def _paths(ps: Iterable[Path] | None) -> list[str] | None:
    if ps is None:
        return None
    if isinstance(ps, (str, bytes, os.PathLike)):
        raise TypeError("expected a list of strings, not a single value")
    return [os.fspath(p) for p in ps]


def _call(
    op: str,
    args: list[str | None],
    options: dict[str, Any],
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> Any:
    if progress is not None and not callable(progress):
        raise TypeError("progress must be callable")
    opts = {k: v for k, v in options.items() if v is not None}
    out = json.loads(_native.call(op, args, json.dumps(opts), progress, cancel))
    if "error" in out:
        e = out["error"]
        cls = _ERRORS.get(e["kind"], WebSnapError)
        raise cls(e["message"], e["kind"], e.get("transient", False))
    return out["ok"]


def _common(store: Path | None, fsync: bool) -> dict[str, Any]:
    return {"store": _path(store), "fsync": fsync}


def _trust(
    trusted_keys: Iterable[str] | None,
    require_signature: bool,
    require_release: bool = False,
    allow_downgrade: bool = False,
    trust_root: Path | None = None,
    threshold: int | None = None,
    max_age: int | None = None,
    state_dir: Path | None = None,
) -> dict[str, Any]:
    return {
        "trusted_keys": _paths(trusted_keys),
        "require_signature": require_signature,
        "require_release": require_release,
        "allow_downgrade": allow_downgrade,
        "trust_root": _path(trust_root),
        "threshold": threshold,
        "max_age": max_age,
        "state_dir": _path(state_dir),
    }


def pack(
    dir: Path,
    *,
    name: str | None = None,
    exclude: Iterable[str] | None = None,
    include: Iterable[str] | None = None,
    default_excludes: bool = True,
    signing_key: Path | None = None,
    runtime: Mapping[str, str] | None = None,
    output: Path | None = None,
    descriptor: Path | None = None,
    store: Path | None = None,
    fsync: bool = True,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> PackResult:
    """Creates a snapshot of ``dir`` in the store.

    ``name`` points a reference at it; ``signing_key`` signs it; ``output``
    also writes a portable ``.snap`` bundle and ``descriptor`` the
    ``.snap.json`` descriptor. ``runtime`` records informational
    requirements such as ``{"python": ">=3.11"}``; they are never executed.
    """
    opts = {
        "name": name,
        "exclude": _paths(exclude),
        "include": _paths(include),
        "default_excludes": default_excludes,
        "signing_key": _path(signing_key),
        "runtime": dict(runtime) if runtime is not None else None,
        "output": _path(output),
        "descriptor": _path(descriptor),
        **_common(store, fsync),
    }
    return cast(PackResult, _call("pack", [_path(dir)], opts, progress, cancel))


def inspect(snapshot: str, *, store: Path | None = None) -> InspectResult:
    """Describes a retained snapshot (reference, identity or identity prefix)."""
    return cast(InspectResult, _call("inspect", [snapshot], _common(store, True)))


def verify(
    snapshot: str,
    *,
    trusted_keys: Iterable[str] | None = None,
    require_signature: bool = False,
    threshold: int | None = None,
    trust_root: Path | None = None,
    store: Path | None = None,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> VerifyResult:
    """Re-hashes every object of a retained snapshot and applies the trust policy.

    ``threshold`` distinct trusted keys must sign; ``trust_root`` takes the
    keys and threshold from a pinned ``root.json`` instead of ``trusted_keys``.
    """
    trust = _trust(trusted_keys, require_signature, trust_root=trust_root, threshold=threshold)
    return cast(VerifyResult, _call("verify", [snapshot], {**trust, **_common(store, True)}, progress, cancel))


def restore(
    snapshot: str,
    output: Path,
    *,
    replace: bool = False,
    trusted_keys: Iterable[str] | None = None,
    require_signature: bool = False,
    threshold: int | None = None,
    trust_root: Path | None = None,
    store: Path | None = None,
    fsync: bool = True,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> RestoreResult:
    """Reconstructs a snapshot into ``output``, atomically. ``replace`` swaps out an existing directory."""
    trust = _trust(trusted_keys, require_signature, trust_root=trust_root, threshold=threshold)
    opts = {"replace": replace, **trust, **_common(store, fsync)}
    return cast(RestoreResult, _call("restore", [snapshot, _path(output)], opts, progress, cancel))


def diff(old: str, new: str, *, store: Path | None = None) -> DiffResult:
    """Compares two retained snapshots."""
    return cast(DiffResult, _call("diff", [old, new], _common(store, True)))


def export_bundle(
    snapshot: str,
    output: Path,
    *,
    bases: Iterable[str] | None = None,
    store: Path | None = None,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> ExportResult:
    """Writes a portable ``.snap`` bundle, or a ``.snap.delta`` without the content of ``bases``."""
    opts = {"bases": _paths(bases), **_common(store, True)}
    return cast(ExportResult, _call("export_bundle", [snapshot, _path(output)], opts, progress, cancel))


def import_bundle(
    file: Path,
    *,
    trusted_keys: Iterable[str] | None = None,
    require_signature: bool = False,
    require_release: bool = False,
    threshold: int | None = None,
    trust_root: Path | None = None,
    max_age: int | None = None,
    store: Path | None = None,
    fsync: bool = True,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> ImportResult:
    """Imports a ``.snap`` or ``.snap.delta`` bundle, verifying every object.

    ``require_release`` refuses a bundle without a trusted release statement
    and ``max_age`` one whose statement is older than that many seconds; a
    bundle has no channel history, so no rollback check is made.
    """
    trust = _trust(
        trusted_keys,
        require_signature,
        require_release=require_release,
        trust_root=trust_root,
        threshold=threshold,
        max_age=max_age,
    )
    opts = {**trust, **_common(store, fsync)}
    return cast(ImportResult, _call("import_bundle", [_path(file)], opts, progress, cancel))


def push(
    snapshot: str,
    destination: str,
    *,
    activate: bool = False,
    name: str | None = None,
    signing_key: Path | Iterable[Path] | None = None,
    expires_in: int | None = None,
    platforms: Iterable[str] | None = None,
    min_receiver: str | None = None,
    retry: bool = True,
    allow_http: bool = False,
    store: Path | None = None,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> TransferResult:
    """Sends a snapshot to a release root (a directory or ``ssh://[user@]host[:port]/path``)
    or a bucket (``s3://``, ``gs://``, ``azure://``), transferring only missing content.

    ``activate`` makes it the release root's current release atomically.
    Bucket credentials come from the environment (``AWS_*``,
    ``AZURE_STORAGE_SAS_TOKEN``, ``GOOGLE_*``).

    For a bucket reference, ``signing_key`` (one key file or several, one
    signature each) signs its release statement;
    ``expires_in`` (seconds), ``platforms`` (``linux-x86_64``, ...) and
    ``min_receiver`` (``MAJOR.MINOR.PATCH``) limit who accepts it.
    """
    opts = {
        "activate": activate,
        "name": name,
        "signing_key": _keys(signing_key),
        "expires_in": expires_in,
        "platforms": list(platforms or []),
        "min_receiver": min_receiver,
        "retry": retry,
        "allow_http": allow_http,
        **_common(store, True),
    }
    return cast(TransferResult, _call("push", [snapshot, os.fspath(destination)], opts, progress, cancel))


def deploy(
    snapshot: str,
    destination: str,
    *,
    preview: bool = False,
    branch: str | None = None,
    retry: bool = True,
    allow_http: bool = False,
    store: Path | None = None,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> DeploymentResult:
    """Publishes a snapshot to Netlify (``netlify://SITE``), Vercel
    (``vercel://PROJECT`` or ``vercel://TEAM/PROJECT``) or Cloudflare Pages
    (``cloudflare-pages://ACCOUNT_ID/PROJECT``), uploading only the files the
    platform lacks, and waits for the deployment to go live.

    ``preview`` creates a preview deployment; ``branch`` names the branch on
    Netlify and Cloudflare Pages. The API token comes from
    ``NETLIFY_AUTH_TOKEN``, ``VERCEL_TOKEN`` or ``CLOUDFLARE_API_TOKEN``.
    """
    opts = {"preview": preview, "branch": branch, "retry": retry, "allow_http": allow_http, **_common(store, True)}
    return cast(DeploymentResult, _call("deploy", [snapshot, destination], opts, progress, cancel))


def pull(
    source: str,
    snapshot: str | None = None,
    *,
    trusted_keys: Iterable[str] | None = None,
    require_signature: bool = False,
    require_release: bool = False,
    allow_downgrade: bool = False,
    trust_root: Path | None = None,
    threshold: int | None = None,
    max_age: int | None = None,
    state_dir: Path | None = None,
    peers: Iterable[str] | None = None,
    retry: bool = True,
    allow_http: bool = False,
    store: Path | None = None,
    fsync: bool = True,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> TransferResult:
    """Fetches a snapshot into the store from a bucket (with a reference name or
    identity), a descriptor URL (``https://.../refs/NAME.snap.json``), a
    published bundle (``https://.../app.snap``) or a release root.

    A release older than one already accepted from the same channel is
    refused unless ``allow_downgrade``; ``require_release`` refuses a
    reference without a trusted release statement. ``trust_root`` pins a
    trust root file (see ``websnap root``) whose release keys and threshold
    decide, following rotations the bucket publishes; ``threshold`` asks
    for that many distinct trusted signers; ``max_age`` (seconds) refuses
    older statements; ``state_dir`` keeps accepted-release state outside
    the store. ``peers`` (``websnap share`` servers, ``http://HOST:PORT``)
    are asked for content-addressed objects before the bucket; what they
    return is verified."""
    opts = {
        "peers": _paths(peers),
        "retry": retry,
        "allow_http": allow_http,
        **_trust(
            trusted_keys,
            require_signature,
            require_release,
            allow_downgrade,
            trust_root,
            threshold,
            max_age,
            state_dir,
        ),
        **_common(store, fsync),
    }
    return cast(TransferResult, _call("pull", [os.fspath(source), snapshot], opts, progress, cancel))


def sync(
    source: str,
    snapshot: str | None,
    root: Path,
    *,
    trusted_keys: Iterable[str] | None = None,
    require_signature: bool = False,
    require_release: bool = False,
    allow_downgrade: bool = False,
    trust_root: Path | None = None,
    threshold: int | None = None,
    max_age: int | None = None,
    state_dir: Path | None = None,
    peers: Iterable[str] | None = None,
    keep_releases: int = 3,
    dry_run: bool = False,
    hooks: Path | None = None,
    retry_quarantined: bool = False,
    retry: bool = True,
    allow_http: bool = False,
    fsync: bool = True,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> SyncResult:
    """Brings the release root ``root`` to the snapshot a bucket reference (or
    descriptor URL) names: fetches only missing objects into
    ``<root>/store``, activates the snapshot atomically and collects content
    no kept release needs. Does nothing if it is already current.

    ``dry_run`` reads only the descriptor and reports whether it would change.
    ``hooks`` names a hooks file of commands to run before and after the
    activation (see the README); a failed hook raises :class:`HookError`
    and quarantines the release: later calls skip it until the reference
    names another release, unless ``retry_quarantined``.
    """
    opts = {
        "keep_releases": keep_releases,
        "dry_run": dry_run,
        "hooks": _path(hooks),
        "retry_quarantined": retry_quarantined,
        "peers": _paths(peers),
        "retry": retry,
        "allow_http": allow_http,
        "fsync": fsync,
        **_trust(
            trusted_keys,
            require_signature,
            require_release,
            allow_downgrade,
            trust_root,
            threshold,
            max_age,
            state_dir,
        ),
    }
    return cast(SyncResult, _call("sync", [source, snapshot, _path(root)], opts, progress, cancel))


def distribute(
    snapshot: str,
    fleet: Path,
    *,
    origin: str | None = None,
    credentials: Path | None = None,
    listen: str | None = None,
    direct: bool = False,
    parallel: int | None = None,
    allow_http: bool = False,
    store: Path | None = None,
    progress: Progress | None = None,
    cancel: CancelToken | None = None,
) -> DistributeResult:
    """Updates every node of the fleet file ``fleet`` to ``snapshot`` from the
    store, running ``websnap sync`` on each node over SSH, through the mesh
    unless ``direct``.

    With ``origin`` (a bucket) the snapshot is published there and nodes
    fetch from it; without it, this machine serves the snapshot as the
    fleet's ``[origin]`` node with the mesh ``credentials`` directory, on
    ``listen`` (default: its address in the fleet file), until every node is
    done. ``parallel`` overrides the fleet file's nodes updated at once.

    ``progress`` is called in the ``distribute`` phase with nodes as the unit.
    Returns the report also when nodes failed: check ``failed``.
    """
    opts = {
        "store": _path(store),
        "origin": origin,
        "credentials": _path(credentials),
        "listen": listen,
        "direct": direct,
        "parallel": parallel,
        "allow_http": allow_http,
    }
    return cast(DistributeResult, _call("distribute", [snapshot, _path(fleet)], opts, progress, cancel))


def current(root: Path) -> CurrentRelease | None:
    """The active release of a local release root, or ``None`` before the first
    activation. Load from its ``dir``: on Windows ``current`` is a pointer file,
    not a link."""
    return cast("CurrentRelease | None", _call("current", [_path(root)], {}))


def rollback(
    root: Path,
    snapshot: str | None = None,
    *,
    keep_releases: int | None = None,
    hooks: Path | None = None,
    fsync: bool = True,
) -> ActivateResult:
    """Makes a retained snapshot (default: the previously active one) the
    current release of a local release root, instantly. ``hooks`` is as for
    :func:`sync`."""
    opts = {"keep_releases": keep_releases, "hooks": _path(hooks), "fsync": fsync}
    return cast(ActivateResult, _call("rollback", [_path(root), snapshot], opts))


def tag(name: str, snapshot: str, *, store: Path | None = None) -> TagResult:
    """Points the reference ``name`` at a retained snapshot."""
    return cast(TagResult, _call("tag", [name, snapshot], _common(store, True)))


def history(*, store: Path | None = None) -> HistoryResult:
    """Lists snapshot history and references."""
    return cast(HistoryResult, _call("history", [], _common(store, True)))


def gc(*, dry_run: bool = False, keep_last: int | None = None, store: Path | None = None) -> GcResult:
    """Removes content no retained snapshot references. ``keep_last`` first
    stops retaining all but the most recent N unpinned snapshots."""
    return cast(GcResult, _call("gc", [], {"dry_run": dry_run, "keep_last": keep_last, **_common(store, True)}))


def generate_key(output: Path) -> KeyResult:
    """Generates an Ed25519 signing key, written to ``output`` readable only by
    its owner. Never overwrites an existing file."""
    return cast(KeyResult, _call("generate_key", [_path(output)], {}))


def public_key(key: Path) -> KeyResult:
    """The public key (``ed25519:<hex>``) of a signing key file."""
    return cast(KeyResult, _call("public_key", [_path(key)], {}))
