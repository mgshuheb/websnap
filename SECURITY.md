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
- **Rollback, freeze and channel substitution.** A bucket reference published
  with `push --sign` carries a release statement signed over the snapshot,
  the channel name, a growing sequence number, the issue time, an optional
  expiry, platforms and a minimum receiver version. Receivers refuse a
  statement for another channel, an expired one, an incompatible one and,
  per bucket and channel, anything older than the highest trusted sequence
  they accepted, or a reference without a statement once they saw one.
  Desktop update channels require trusted statements from the start. The
  accepted sequence is stored in the receiver's store
  (`state/releases.json`), or in a state directory outside it
  (`--state-dir`, `WEBSNAP_STATE_DIR`) so that deleting the store does not
  reset it. A receiver with no record of a channel accepts the first
  trusted statement it sees; `--max-age` bounds how old that statement may
  be. Publishers keep the last sequence they wrote, so a stale read of the
  reference cannot make them reuse a number. A bundle carries its
  statement too and gets the same checks except the sequence one: it has
  no bucket and channel record to compare against, so `--max-age` is what
  bounds how old a bundle can be, and a pinned root is not followed past
  the version on disk but must not have expired.
- **Thresholds and key rotation.** Receivers can require a threshold of
  distinct trusted keys on each release (`--threshold`), so one stolen key
  cannot publish. A pinned trust root (`--trust-root`) names the release
  keys and threshold and is rotated by publishing the next version in the
  bucket, signed by a threshold of the current root keys and of its own.
  Receivers remember the newest root they verified per bucket and never go
  back to an older one; a root past its expiry is refused, which bounds how
  long withholding a newer root keeps a receiver on revoked keys. Root keys
  should be kept offline. This borrows from The Update Framework but is not
  TUF: there are no delegations and no snapshot or timestamp roles.
- **LAN peers.** `--peer` servers (`websnap share`) are asked only for
  content-addressed objects and manifests; references, descriptors and
  trust roots come from the origin. Everything a peer returns is checked
  against its identity before use, then verified again on import, so a
  hostile peer can withhold content but not substitute it. Plain HTTP is
  accepted only for private, loopback and link-local addresses and `.local`
  names. Peers see which objects are requested and never receive the
  origin's credentials. `share` serves nothing else, accepts at most 64
  connections, and locks the store only while answering a request.
- **No embedded execution.** Snapshots carry no hooks or commands. Runtime
  metadata recorded by integrations is informational and is never executed.
- **Activation hooks.** Commands run around activation come only from a
  hooks file named with `--hooks` on the receiving side (`serve`, `sync`,
  `rollback`). Nothing in a snapshot, store or release root can add or change
  one, and a pusher cannot name a hooks file. The file is refused when it is
  not a regular file, is owned by someone other than the user running
  websnap or root, or its group or other users can write it. Each command
  is an argument vector run without a shell, with an empty standard input, a
  timeout after which its whole process group is stopped, and only
  identities and paths as variables. Its output goes to standard error, which
  for `serve` is the pushing client's terminal, so hooks should not print
  secrets.
- **Transports.** SSH uses the system `ssh` client in batch mode with host key
  checking as configured; remote arguments are restricted to a conservative
  character set. HTTP retrieval requires `https://` unless `--allow-http` is
  given, and credentials supplied through `WEBSNAP_HTTP_AUTHORIZATION` are
  never logged or included in error messages. Redirects may not leave
  `https://`, at most five are followed, and every phase of a request has a
  timeout. TLS failures are reported as authentication errors and are not
  retried.
- **Object storage.** Bucket credentials come only from the environment
  (`AWS_*`, `GOOGLE_OAUTH_ACCESS_TOKEN`, `AZURE_STORAGE_SAS_TOKEN`); a
  Google access token is sent as a bearer token only for `gs://` locations,
  only to Google's endpoint (or `WEBSNAP_GCS_ENDPOINT`, never the AWS
  endpoint variables), only when no HMAC keys are set, and over `https://` unless `--allow-http`
  is given; S3 requests are presigned for 15
  minutes and neither credentials nor signed URLs appear in output. Endpoints
  must use `https://` unless `--allow-http` is given. Everything read from a
  bucket is verified like any other untrusted input, and the trust policy is
  applied to the descriptor before the manifest or any object is fetched.
  OCI registry credentials (`WEBSNAP_OCI_*`) are sent only to the registry
  and to a token realm that uses `https://` on the registry's host or its
  parent domain, or on a host listed in `WEBSNAP_OCI_TOKEN_HOSTS`; never to
  a host a blob download redirects to. Plain HTTP to a registry is allowed only on
  loopback with `--allow-http`. Each layer is checked against its SHA-256
  digest before use.
- **Kubernetes.** The Helm chart requires releases to be signed by a listed
  key unless told otherwise, and refuses to render without one. Its pods run
  as non-root users with read-only root filesystems, no capabilities, the
  runtime's default seccomp profile and no service account token; the app
  container mounts releases read-only. Bucket credentials come from a Secret
  you name and need only read access. A refused release leaves the current
  one serving.
- **Ansible.** The modules run websnap with argument lists, never through a
  shell. The `install` role checks release archives against the release's
  `SHA256SUMS` before installing them. The `follow` role requires signatures
  by default, writes credentials to a root-only file without logging them,
  and runs the service as an unprivileged user that can write only the
  release root, with systemd's filesystem, kernel, namespace and system-call
  restrictions.
- **Enforcing signatures on the receiving host.** `websnap push` over SSH runs
  `websnap serve` on the server, and the pushing side cannot be trusted to ask
  for signature checks. Pin the policy on the server with a forced command in
  the deploy key's `authorized_keys` entry, for example:

  ```
  command="websnap serve --root /srv/app --trusted-key /etc/websnap/release.pub --require-signature",restrict ssh-ed25519 AAAA... deploy
  ```

  With this entry the key can only receive into `/srv/app` (the path in the
  push destination is ignored), and only
  snapshots signed by the trusted key are activated. Add
  `--hooks /etc/websnap/app.hooks.toml` to the same command to run server
  hooks; the client cannot change or skip them.
- **Release roots.** Activation re-checks the manifest against its descriptor
  and refuses a release directory that is not a real directory. Files from an
  earlier release are reused only when they are regular, singly linked, owned
  by the deploying user, not group- or world-writable and still match their
  hash; everything else is rewritten. Restored directories get mode 755 and
  files 644 (or 755 when executable) whatever the umask.
- **Hosting platforms.** Netlify, Vercel and Cloudflare Pages tokens are
  read from environment variables only, so they never appear in process
  arguments, and are sent only to the platform's API, over HTTPS unless
  plain HTTP is explicitly allowed for local testing. Error messages do not
  include them. A deployment publishes the verified snapshot's files;
  Pages Functions are refused rather than published as static files.
- **Update channels.** Desktop update channels (`websnap_core::channel`,
  `@websnap/electron`) refuse to open without trusted keys and required
  signatures, since whoever can write the bucket could otherwise change the
  application, and they fetch over HTTPS only unless plain HTTP is enabled
  for local development. Their asset resolvers serve only regular files
  inside the active release: encoded `..`, backslashes, drive letters and
  NUL bytes are refused.
- **Storage.** Store objects are never hard-linked into outputs, so modifying
  a restored file cannot alter stored history. Garbage collection takes an
  exclusive lock and preserves pinned snapshots, references and objects of
  in-progress transfers.
- **Secrets.** Packing excludes common secret files (`.env*`, private keys,
  `.git`) by default and warns about files that contain private key material.
  Review warnings before distributing an artifact. Secret signing keys are
  wiped from memory once they are no longer needed.
- **Terminal output.** Paths and messages from snapshots and peers are printed
  with control characters escaped, so a crafted file name cannot rewrite the
  terminal.

WebSnap does not collect or transmit telemetry.
