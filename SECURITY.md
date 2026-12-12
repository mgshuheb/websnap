# Security policy

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's
[private vulnerability reporting](https://github.com/mgshuheb/websnap/security/advisories/new).
Do not open a public issue for a suspected vulnerability.

Include the affected version, platform, a description of the impact and, if
possible, a minimal reproduction (for example a crafted `.snap` file or
transfer transcript). You should receive an acknowledgement within seven days.
Fixes are released as patch versions and disclosed in a GitHub security
advisory once a release is available.

## Supported versions

Security fixes are made for the latest released minor version.

## Threat model

WebSnap treats every snapshot, bundle, descriptor, store object and transfer
peer as untrusted input. In particular:

- **Integrity.** Every object is identified by its BLAKE3 hash and verified
  before it is stored, served or written to an output. Reconstruction writes
  into a staging directory and publishes it with an atomic rename only after
  all content has been verified; a failed or interrupted restore leaves the
  previous output unchanged.
- **Path safety.** Manifests may only contain normalized relative paths.
  Absolute paths, `..` components, NUL bytes and links that resolve outside
  the artifact are rejected before anything is written. Names that collide on
  case-insensitive or normalizing filesystems are detected.
- **Resource limits.** Manifest size, entry count, path length, object size
  and decoder recursion are bounded; decompression is bounded by the declared
  length.
- **Authenticity.** Snapshots can be signed with Ed25519. Signatures cover the
  snapshot identity, which commits to every path, mode, link target and byte of
  content. Naming a trusted key, or `--require-signature`, makes a valid
  signature from a trusted key mandatory for verify, restore, pull and receive.
  Integrity checks do not establish who produced a snapshot; use signatures
  for that.
- **No embedded execution.** Snapshots carry no hooks or commands. Runtime
  metadata recorded by integrations is informational and is never executed.
- **Transports.** SSH uses the system `ssh` client in batch mode with host key
  checking as configured; remote arguments are restricted to a conservative
  character set. HTTP retrieval requires `https://` unless `--allow-http` is
  given, and credentials supplied through `WEBSNAP_HTTP_AUTHORIZATION` are
  never logged or included in error messages.
- **Storage.** Store objects are never hard-linked into outputs, so modifying
  a restored file cannot alter stored history. Garbage collection takes an
  exclusive lock and preserves pinned snapshots, references and objects of
  in-progress transfers.
- **Secrets.** Packing excludes common secret files (`.env*`, private keys,
  `.git`) by default and warns about files that contain private key material.
  Review warnings before distributing an artifact.

WebSnap does not collect or transmit telemetry.
