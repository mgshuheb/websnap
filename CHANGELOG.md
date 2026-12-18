# Changelog

All notable changes are documented here. The project follows
[Semantic Versioning](https://semver.org/); formats are versioned separately
in `spec/`.

## [0.1.0] - Unreleased

First release.

### Engine

- Deterministic snapshots of directory trees: regular files, directories,
  relative symbolic links and the executable bit. Identities are BLAKE3 hashes
  of a canonical CBOR manifest and do not depend on timestamps, ownership,
  traversal order or the machine that packed them.
- Content-addressed store with whole-file deduplication, FastCDC chunking of
  large files, adaptive zstd compression (skipped for incompressible data),
  batched durability with crash recovery, locking, pins, references, history,
  verification with repair, and garbage collection with retention by count.
- Three representations: `.snap.json` reference descriptors, `.snap`
  portable bundles and `.snap.delta` incremental bundles against any set of
  base snapshots.
- Atomic reconstruction through a verified staging directory; detection of
  path collisions on case-insensitive filesystems.
- Release roots with atomic activation, reuse of unchanged files from the
  active release, and rollback. The three most recently
  activated release directories are kept; activation recycles the oldest,
  rewriting only files that differ after hashing every kept file. Pushes
  with activation build the release while objects arrive. A `previous`
  link names the release `current` replaced, so a web server can still
  serve files that pages from it request during a switch. On Windows,
  `current` and `previous` are small pointer files replaced by an atomic
  rename instead of symbolic links.
- Ed25519 signing and trust policies.
- Signed release statements on bucket references (`push --sign`, `--expires`,
  `--platform`, `--min-receiver`): receivers refuse rollbacks, expired
  (frozen) references, references copied between channels and releases for
  another platform or a newer receiver, before fetching anything.
  `--allow-downgrade` and `--require-release` on `pull` and `sync`.
- Signature thresholds (`--threshold`, repeatable `--sign`, `websnap
  cosign`) and trust roots (`websnap root init|rotate|sign|verify|publish`,
  `--trust-root`): a pinned root names the release keys and threshold, and
  receivers follow rotations published under `roots/` in the bucket.
- `--max-age` bounds how old a release statement may be, including on first
  contact; `--state-dir` / `WEBSNAP_STATE_DIR` keeps receiver state outside
  the store; publishers never reuse a sequence number they wrote.
- `sync` quarantines a release whose activation hooks failed and skips it
  until the reference moves (`--retry-quarantined` to try again); `--every`
  reports a repeated failure once.
- `.snap.delta` bundles carry the manifest as a delta against a base
  manifest when that is smaller (57,878 bytes instead of 1,531,093 for a
  one-file change to a 24,782-file release).
- OCI registries as buckets (`oci://registry/repository`), with anonymous,
  basic and bearer-token authentication; tested against the distribution
  registry 2.8.
- `websnap share` serves a store's content to other machines, and `--peer`
  on `pull` and `sync` fetches content-addressed objects from them before
  the bucket, verifying everything they return.
- `WEBSNAP_BUCKET_CONCURRENCY` sets the number of parallel bucket requests.
- Cooperative cancellation and progress reporting.

### Distribution

- Receiver-driven transfer protocol over SSH or local pipes: the receiver
  requests exactly the objects it lacks, from any combination of earlier
  releases. Manifests are sent as deltas against releases the receiver holds.
  Interrupted transfers resume, and in-progress content is protected from
  garbage collection. On slow links the sender compresses whole object
  batches so that compression spans small files. References travel with
  pushed and pulled snapshots.
- Retrieval of published bundles over HTTPS with coalesced, parallel range
  requests, fetching only missing objects.
- `file:///absolute/path` names a bucket in a local or mounted directory, for
  publishing update channels to a file share or for tests.
- Mesh (experimental): `websnap distribute` updates a fleet over SSH, with
  seeds fetching from the source and other nodes from each other while
  objects arrive. Nodes authenticate with mutual TLS and a group CA (`mesh
  ca`, `issue`, `revoke` with revocation lists reloaded live), serve only
  snapshots admitted to their group (`mesh serve`, `admit`, `withdraw`,
  `status`), and verify everything they receive. Sources are chosen per
  object by estimated cost (rarest first, regions, balanced, fastest,
  lowest-origin and lowest-bandwidth strategies); failed or corrupt sources
  are dropped and their objects reassigned. Store leases keep content
  being served from garbage collection. `sync --mesh-group` and
  `mesh://NAME@HOST:PORT` sources use it directly.

### Interfaces

- `websnap` CLI with JSON output, stable exit codes, retries with backoff for
  transient transport failures, and `--progress` JSON events.
- Rust library `websnap-core`.
- Node.js SDK `@websnap/core` (NAPI-RS, prebuilt binaries for Linux x64/arm64,
  macOS x64/arm64 and Windows x64) with TypeScript definitions, structured
  error codes, progress callbacks, `AbortSignal` cancellation and a framework
  adapter contract.
- `@websnap/vite` plugin, `@websnap/nextjs` standalone integration and a
  generic Node.js adapter.
- `@websnap/webpack` plugin for webpack 5 and Rspack, which snapshots
  production builds after they succeed and optionally pushes them.
- `@websnap/frameworks` presets and the `websnap-framework` command for
  Astro, SvelteKit, Nuxt, React Router and Angular build output, static or
  with a Node.js server. Server builds that import packages from
  `node_modules` carry `package.json` and the lockfile, and the descriptor
  records the install command to run on the server (and, for React Router,
  the `react-router-serve` start command); presets never run either. CI
  builds real example projects for five output modes and serves each from
  its activated release.
- GitHub Action that installs a checksum-verified release.
- Object storage: `push` publishes to `s3://`, `gs://` (HMAC keys or an
  OAuth access token in `GOOGLE_OAUTH_ACCESS_TOKEN`) and `azure://`
  buckets, and `pull` fetches from them or from any HTTPS server in front of
  one (`.../refs/<name>.snap.json`), moving only missing objects in either
  direction (`spec/bucket.md`).
- `websnap sync` keeps a release root at the snapshot a bucket reference
  names, fetching only missing objects, activating atomically and collecting
  content no kept release needs; `--every` keeps following the reference and
  stops cleanly on SIGTERM.
- Helm chart (`charts/websnap`) for Kubernetes: an init container fetches and
  verifies the release before the server starts and a sidecar switches pods
  to new releases without restarts. Signatures are required by default; pods
  run unprivileged with read-only root filesystems.
- Ansible collection `mgshuheb.websnap` (`ansible/`): `websnap_sync`,
  `websnap_push` and `websnap_rollback` modules, an `install` role that
  verifies release archives against `SHA256SUMS`, and a `follow` role that
  runs `websnap sync --every` as a hardened systemd service.
- Go package `github.com/mgshuheb/websnap/go`: typed methods over the CLI,
  with no cgo. Errors match `ErrIntegrity`, `ErrNotFound` and the other
  kinds with `errors.Is`. Context cancellation stops commands cleanly, and
  `Follow` keeps a release root at a bucket reference.
- Ruby gem `websnap` (`ruby/`, Ruby 3.1+): pure Ruby over the CLI, with no
  dependencies beyond the standard library. Results are Hashes, failures
  raise `Websnap::Error` subclasses per kind, and every method takes a
  cancellation token and a timeout. CI tests it on Linux, macOS and Windows.
  It is not published to RubyGems; Bundler installs it from the repository.
- Rails preset and Capistrano plugin in the Ruby gem. `Websnap::Rails` and
  the `websnap-rails` command pack a built Rails application (vendored gems
  and precompiled assets in; logs, tmp, storage, development databases and
  keys out), record its versions and start command, and write the server's
  hooks file: shared paths, `db:migrate` before the switch, and an optional
  restart and health check that switch back on failure. They run none of
  the application's code. `Websnap::Capistrano` replaces
  `capistrano/deploy`: one pack on the deploying machine, incremental pushes
  to every server, and an atomic switch in `deploy:publishing`;
  `deploy:rollback` uses websnap's rollback. CI deploys a Rails 8.1
  application with Capistrano over SSH and serves it with puma.
- `websnap pack --runtime KEY=VALUE` records informational runtime
  requirements in the descriptor.
- Every command stops cleanly on SIGINT or SIGTERM, exiting with status 130
  and leaving stores, outputs and release roots as they were; a second signal
  exits at once.
- Python package `websnap` (`python/`): the engine in-process through PyO3,
  with typed results, `WebSnapError` subclasses per error kind, progress
  callbacks, and cancellation by Ctrl-C or `CancelToken`. Operations release
  the GIL. Releases attach abi3 wheels for every supported platform and an
  sdist.
- The Node.js SDK gains `sync`, `generateKey` and `publicKey`, and `push` and
  `pull` accept buckets and descriptor URLs, matching the CLI. The SDKs share
  one operations layer (`crates/websnap-ops`).
- `websnap sync --dry-run` reports whether the release root would change,
  reading only the descriptor.
- Server-side activation hooks: `serve`, `sync` and `rollback` take
  `--hooks FILE`, a TOML file of `before_activate` and `after_activate`
  commands. They are run without a shell, with a timeout and activation
  variables. A failed before hook keeps the current release; an after hook
  can fail the command, roll back or be ignored. Hook failures have their own
  error kind, `hook` (exit status 9). The SDKs, the Ansible modules and the
  `follow` role (`websnap_follow_hooks`) accept hooks too. Snapshots still
  carry no commands.
- Shared paths: a hooks file's `shared_dirs` and `shared_files` are linked
  into every release from `<root>/shared/`, before the before hooks run, so
  logs, uploads and databases outlive releases. Verification of existing
  releases leaves them out. Not available on Windows.
- Update channels for desktop applications: `websnap_core::channel::Channel`
  (for Tauri and other Rust applications) and `@websnap/electron` follow a
  signed reference, install only missing content into a release root in the
  application's data directory, activate it for the next start and roll back.
  Channels refuse unsigned releases. `resolveAsset` and `resolve_asset` map
  request paths to files inside a release for custom protocols, refusing
  traversal; `createAssetHandler` serves a release through
  `protocol.handle`. CI runs example Electron and Tauri apps inside
  their runtimes on Linux against signed releases.
- Publishing to Netlify (`netlify://SITE`), Vercel (`vercel://[TEAM/]PROJECT`)
  and Cloudflare Pages (`cloudflare-pages://ACCOUNT_ID/PROJECT`) with
  `websnap push`, `deploy` (Node.js, Python, Ruby) and `Client.Deploy` (Go). Each
  platform's content digests are computed from the verified snapshot and
  only the files it lacks are uploaded; the command waits until the
  deployment is live. `--preview` and `--branch` create preview deployments.
  API tokens come from `NETLIFY_AUTH_TOKEN`, `VERCEL_TOKEN` and
  `CLOUDFLARE_API_TOKEN`. The GitHub Action gains a `preview` input.
- `websnap current --root DIR` and the SDK functions `current` (Node.js,
  Python, Ruby) and `Client.Current` (Go) report the active release of a release
  root and its directory.
- After a push with `--activate`, results report the release that was
  current before (`previous`, protocol `Result` key 3).
- Container image (`linux/amd64`, `linux/arm64`) with the `websnap-ci`
  helper, and recipes for GitLab CI, Bitbucket Pipelines, CircleCI, Jenkins,
  Azure Pipelines and Buildkite.

### Security hardening

- Symbolic link targets may only pass through directories of the same
  snapshot, compared byte for byte, closing chains through another symlink
  (including one named in a different case) that could point outside the
  artifact.
- Manifest and protocol decoding is bounded relative to input size, and a
  bundle's trust policy is checked before its manifest is imported.
- Received zstd objects are stored only in canonical single-frame form.
- Release roots: activation re-checks the manifest, refuses non-directory
  release paths, and reuses earlier files only if they are regular, singly
  linked, owned by the deploying user and not group- or world-writable.
  Restored modes no longer depend on the umask.
- HTTPS retrieval refuses redirects to plain HTTP, follows at most five
  redirects and applies timeouts to every phase of a request.
- SSH destinations accept bracketed IPv6 addresses; local paths containing a
  colon are no longer mistaken for SSH destinations.
- Terminal output escapes control characters from snapshot paths and peers.
- Secret signing key material is wiped from memory after use.
- GitHub Action arguments are passed after `--`; workflows pin actions by
  commit and the release job that installs build tools has no write access.

### Performance

- Files over 64 MiB are hashed and compressed in parallel while streaming,
  and restored with parallel chunk reads.
- zstd contexts are reused per thread; small blobs are compressed once.
- Fewer system calls per stored object.

### Testing

- A seeded fault-injection simulation: a publisher and three receivers share
  a bucket that fails reads and writes, corrupts, truncates and drops
  objects, serves stale references and interrupts transfers. After every
  step a receiver is on a verified release or unchanged and never goes back;
  once faults stop, all converge. Failures print the seed to replay.
- Benchmarks of update size and time against xdelta3, zsync and casync on
  the 1 GB release pair (benchmarks/README.md).
- Rails benchmarks: `benchmarks/rails.sh` builds three releases of
  `examples/rails` (first deploy, a view and migration change, a gem update)
  and the harness's `app` group (`--app LABEL=DIR`) deploys them over the
  emulated link with websnap and with rsync, in place and into a new release
  directory.
- Fleet deploy benchmark: `benchmarks/fleet.sh` rolls two releases out to
  a list of SSH hosts with websnap push, rsync `--link-dest`, sync from a
  bucket and sync with one host sharing to the others, checks every host and
  reports time until all are live and bytes by source.
  `benchmarks/fleet-local.sh` runs it on one machine as a dry run. `sync
  --json` reports `peer_bytes` and `origin_bytes`. A `mesh` strategy runs
  `websnap distribute`.
- Mesh tests: transfers from seeds while objects arrive, refusal of other
  CAs, plain TCP, impostor names, expired and revoked certificates,
  content not admitted to the group, a node sending corrupt data, a dead
  seed, and `distribute` across separate `mesh serve` processes.
- `websnap-bench sim`: a deterministic discrete-event simulator of fleet
  distribution (full, direct, a static tree and mesh variants) up to
  10,000 nodes, with seed loss, churn, slow nodes, outages and partitions.
  Its output is labelled as simulation.
- A concurrent-deploy stress test (Unix): separate `websnap` processes push
  and activate, roll back, sync from a bucket and collect garbage on one
  release root for 15 s (`WEBSNAP_STRESS_SECS`), while a checker confirms
  that `current` always names a known release whose directory holds it. At
  rest, no staging directory is left, every release directory holds its
  release and the store verifies. It found activation of an existing release
  directory failing when another activation removed that directory between
  two lock acquisitions; activation now checks again under the lock and
  rebuilds the release.
- A load test of the peer server: 64 kept-alive connections fill it and the
  next are answered 503; slots come back when connections close; three
  rounds of 96 receivers pulling at once all end with the verified release,
  the peer sends at least a fifth of the bytes, and open file descriptors
  stay flat. It found three problems, now fixed: a receiver turned away
  once (503) used the bucket for the rest of its transfer, so under load the
  peer sent 1–20% of the bytes (now about half, with a short wait and retry
  before falling back); the 503 could be lost to a connection reset because
  the request was never read; and many transfers in one process could
  overflow the 2 MiB stacks of rayon's global pool, as parallel work
  nests on waiting workers. websnap's parallel work now runs on its own
  pool with 16 MiB stacks.

### Compatibility

- On Windows, release roots use pointer files rather than symbolic links, so
  a web server pointed at `current` must read the pointer (or use
  `websnap current`) to find the release directory. An old release
  directory that a running program still uses is left in place and removed
  by a later activation.
- Ownership, timestamps, extended attributes, ACLs, hard links, device files
  and sockets are not represented in snapshots.
