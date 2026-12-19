"""Result types. Every operation returns plain dicts shaped as described here."""

from __future__ import annotations

import sys
from typing import Dict, List, Optional, Union

if sys.version_info >= (3, 11):
    from typing import Literal, NotRequired, TypedDict
else:  # pragma: no cover
    from typing import Literal

    from typing_extensions import NotRequired, TypedDict

Id = str
"""Content identity: ``b3:`` followed by 64 hex digits."""


class Trusted(TypedDict):
    key: str


class TrustedAuthenticity(TypedDict):
    trusted: Trusted


Authenticity = Union[Literal["unsigned", "signed_untrusted"], TrustedAuthenticity]


class PackResult(TypedDict):
    snapshot: Id
    manifest: Id
    files: int
    dirs: int
    symlinks: int
    bytes: int
    blobs: int
    new_blobs: int
    stored_bytes: int
    reused_bytes: int
    excluded: List[str]
    suspicious: List[str]
    """Paths that look like they contain private keys. Review these before distributing."""
    elapsed_ms: int


class Signature(TypedDict):
    key: str
    sig: str


class Descriptor(TypedDict):
    format: str
    snapshot: Id
    manifest: Id
    size: int
    files: int
    requires: NotRequired[List[str]]
    runtime: NotRequired[Dict[str, str]]
    signatures: NotRequired[List[Signature]]


class Stats(TypedDict):
    files: int
    dirs: int
    symlinks: int
    bytes: int


class InspectResult(TypedDict):
    descriptor: Descriptor
    stats: Stats
    profile: str


class VerifyResult(TypedDict):
    snapshot: Id
    objects_checked: int
    integrity: Literal["passed"]
    authenticity: Authenticity


class RestoreResult(TypedDict):
    snapshot: Id
    files: int
    bytes: int
    elapsed_ms: int
    authenticity: Authenticity


class PathChange(TypedDict):
    path: str
    change: Literal["added", "removed", "modified", "metadata"]


class DiffResult(TypedDict):
    changes: List[PathChange]
    new_bytes: int
    new_blobs: int
    shared_bytes: int


class ExportResult(TypedDict):
    snapshot: Id
    bytes: int
    objects: int
    omitted_objects: int
    #: Bytes of the manifest as written: a delta against a base when ``manifest_delta``.
    manifest_bytes: int
    manifest_delta: bool
    complete: bool


class ImportResult(TypedDict):
    snapshot: Id
    objects: int
    stored_bytes: int
    fetched_bytes: int
    imported_bytes: int


class TransferResult(TypedDict):
    snapshot: Id
    artifact_bytes: int
    reused_bytes: int
    missing_bytes: int
    objects_sent: int
    payload_bytes: int
    manifest_bytes: int
    protocol_bytes: int
    up_to_date: bool
    activated: bool
    previous: Optional[Id]
    """With activation, the release that was current before (equal to ``snapshot`` when nothing changed)."""
    elapsed_ms: int


class CurrentRelease(TypedDict):
    snapshot: Id
    dir: str
    """The release directory: load the application or site from here."""
    previous: Optional[Id]


class DeploymentResult(TypedDict):
    snapshot: Id
    platform: Literal["netlify", "vercel", "cloudflare-pages"]
    deployment: str
    """The platform's deployment identifier."""
    url: Optional[str]
    """Where the deployment is served, when the platform reports it."""
    preview: bool
    files: int
    uploaded_files: int
    """Files the platform lacked and that were uploaded."""
    uploaded_bytes: int
    reused_bytes: int
    """Bytes of files the platform already held."""
    elapsed_ms: int


class ActivateResult(TypedDict):
    snapshot: Id
    previous: Optional[Id]
    materialized: bool
    recycled: Optional[Id]
    written_bytes: int
    removed: List[Id]
    elapsed_ms: int


class SyncResult(TypedDict):
    snapshot: Id
    """The snapshot the reference names."""
    changed: bool
    """Whether the release root changed (or, with ``dry_run``, would change)."""
    fetched: NotRequired[Optional[TransferResult]]
    activated: NotRequired[Optional[ActivateResult]]
    dry_run: NotRequired[bool]


class DistributeNodeResult(TypedDict):
    name: str
    region: NotRequired[Optional[str]]
    role: str
    """``seed``, ``peer`` or ``direct``."""
    ok: bool
    error: NotRequired[Optional[str]]
    attempts: int
    elapsed_ms: int
    """The last attempt's time."""
    changed: bool
    origin_bytes: int
    """Bytes the node received from the source (bucket or origin node). Byte
    counts are the last attempt's: what a failed attempt received counts as
    reused by the next."""
    peer_bytes: int
    """Bytes the node received from other nodes."""
    cross_region_bytes: int
    """Of ``peer_bytes``, those from nodes in another region."""
    reused_bytes: int
    reassigned: int
    verification_failures: int


class DistributeResult(TypedDict):
    snapshot: Id
    fleet: str
    mesh: bool
    nodes: int
    completed: int
    failed: int
    seeds: List[str]
    origin_bytes: int
    peer_bytes: int
    cross_region_bytes: int
    reused_bytes: int
    reassigned: int
    verification_failures: int
    elapsed_ms: int
    node_results: List[DistributeNodeResult]


class TagResult(TypedDict):
    name: str
    snapshot: Id


class HistoryEvent(TypedDict):
    time: int
    """Seconds since the Unix epoch."""
    event: str
    snapshot: Id


class HistoryResult(TypedDict):
    history: List[HistoryEvent]
    refs: List[TagResult]


class GcResult(TypedDict):
    snapshots_removed: int
    objects_removed: int
    bytes_removed: int
    manifests_removed: int
    objects_retained: int
    temp_files_removed: int


class KeyResult(TypedDict):
    public_key: str
    """``ed25519:<hex>``, to pass in ``trusted_keys``."""
    secret_key_file: NotRequired[str]
